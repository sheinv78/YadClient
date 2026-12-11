use crate::disk::Disk;
use reqwest::Url;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const FILE: &str = "disk:/Архив/Ёж & 100%+.bin";
pub const LEAF: &str = "Ёж & 100%+.bin";

type RequestGate = (
    &'static str,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

pub struct State {
    pub account: String,
    pub files: BTreeMap<String, Option<Vec<u8>>>,
    pub revision: u64,
    pub omit_revision: bool,
    pub revision_checks: usize,
    pub downloads: usize,
    pub uploaded_bytes: usize,
    pub bytes_requested: usize,
    pub requests: usize,
    pub pages: Vec<usize>,
    pub wrong_range: bool,
    pub ignore_range: bool,
    pub listing_links: bool,
    pub expired_links: bool,
    pub fail_listing: bool,
    pub listing_gate: Option<RequestGate>,
    pub delete_delay: std::time::Duration,
    pub delete_gate: Option<RequestGate>,
    pub upload_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    pub fail_move: bool,
    pub async_writes: bool,
    pub pending_operation_polls: usize,
    pub completed_operations: usize,
    pub trash: Vec<(String, Option<Vec<u8>>)>,
}

pub struct Server {
    pub state: Arc<Mutex<State>>,
    address: SocketAddr,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    pub fn new() -> Self {
        Self::with_responder(respond)
    }

    pub fn with_responder(
        respond: fn(&mut TcpStream, &str, &Url, &BTreeMap<String, String>, Vec<u8>, &mut State),
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let files = BTreeMap::from([
            ("disk:/Архив".into(), None),
            (
                FILE.into(),
                Some((0..700_003).map(|i| (i % 251) as u8).collect()),
            ),
            ("disk:/empty.txt".into(), Some(Vec::new())),
            ("disk:/untouched.txt".into(), Some(b"cloud only".to_vec())),
        ]);
        let state = Arc::new(Mutex::new(State {
            account: "12345".into(),
            files,
            revision: 1,
            omit_revision: false,
            revision_checks: 0,
            downloads: 0,
            uploaded_bytes: 0,
            bytes_requested: 0,
            requests: 0,
            pages: Vec::new(),
            wrong_range: false,
            ignore_range: false,
            listing_links: false,
            expired_links: false,
            fail_listing: false,
            listing_gate: None,
            delete_gate: None,
            delete_delay: Default::default(),
            upload_gate: None,
            fail_move: false,
            async_writes: false,
            pending_operation_polls: 0,
            completed_operations: 0,
            trash: Vec::new(),
        }));
        let shared = state.clone();
        let worker = thread::spawn(move || {
            for socket in listener.incoming() {
                let mut stream = socket.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let mut first = line.split_whitespace();
                let method = first.next().unwrap();
                let path = first.next().unwrap();
                let url = Url::parse(&format!("http://{address}{path}")).unwrap();
                let headers: BTreeMap<_, _> = (&mut reader)
                    .lines()
                    .map_while(|line| {
                        let line = line.ok()?;
                        let (key, value) = line.split_once(':')?;
                        Some((key.to_lowercase(), value.trim().to_owned()))
                    })
                    .collect();
                let mut body = vec![
                    0;
                    headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                ];
                reader.read_exact(&mut body).unwrap();
                let mut state = shared.lock().unwrap();
                if method == "DELETE" && url.path() == "/v1/disk/resources" {
                    let gate_matches = state.delete_gate.as_ref().is_some_and(|(path, _, _)| {
                        url.query_pairs()
                            .any(|(key, value)| key == "path" && value == *path)
                    });
                    if gate_matches || !state.delete_delay.is_zero() {
                        let gate = gate_matches.then(|| state.delete_gate.take().unwrap());
                        let delay = state.delete_delay;
                        let shared = shared.clone();
                        thread::spawn(move || {
                            if let Some((_, started, release)) = gate {
                                let _ = started.send(());
                                let _ = release.recv_timeout(std::time::Duration::from_secs(8));
                            }
                            std::thread::sleep(delay);
                            respond(
                                &mut stream,
                                "DELETE",
                                &url,
                                &headers,
                                body,
                                &mut shared.lock().unwrap(),
                            );
                        });
                        continue;
                    }
                }
                respond(&mut stream, method, &url, &headers, body, &mut state);
            }
        });
        Self {
            state,
            address,
            worker: Some(worker),
        }
    }

    pub fn disk(&self) -> Disk {
        Disk::connect(&format!("http://{}/v1/disk", self.address), "fixture").unwrap()
    }

    pub fn origin(&self) -> String {
        format!("http://{}/", self.address)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.address));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn resource(path: &str, data: Option<&Vec<u8>>, revision: u64) -> Value {
    json!({"name": path.rsplit('/').next().unwrap(), "path":path, "type": if data.is_some() {"file"} else {"dir"},
        "size":data.map(Vec::len), "md5":data.map(|d| crate::journal::copy_digest(&d[..], io::sink()).unwrap()),
        "sha256":data.map(|d| crate::sha256(d).unwrap().iter().map(|b| format!("{b:02x}")).collect::<String>()),
        "revision":revision, "created":"2025-01-02T03:04:05Z","modified":"2025-01-02T06:04:05+03:00"})
}

pub fn send(socket: &mut TcpStream, status: &str, extra: &str, bytes: &[u8]) {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
        bytes.len()
    )
    .unwrap();
    // Клиент может законно закрыть соединение после чтения части ответа HTTP 200.
    let _ = socket.write_all(bytes);
}

fn delayed_json(
    stream: &TcpStream,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
    value: Value,
) {
    let mut stream = stream.try_clone().unwrap();
    thread::spawn(move || {
        let _ = started.send(());
        let _ = release.recv_timeout(std::time::Duration::from_secs(8));
        send(
            &mut stream,
            "200 OK",
            "Content-Type: application/json\r\n",
            &serde_json::to_vec(&value).unwrap(),
        );
    });
}

fn respond(
    stream: &mut TcpStream,
    method: &str,
    url: &Url,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
    state: &mut State,
) {
    state.requests += 1;
    let pairs: BTreeMap<_, _> = url.query_pairs().collect();
    let path = pairs.get("path").map(|s| s.as_ref()).unwrap_or("");
    if url.path() == "/upload" {
        assert_eq!(method, "PUT");
        assert!(!headers.contains_key("authorization"));
        if state.files.contains_key(path) {
            return send(stream, "409 Conflict", "", b"");
        }
        state.uploaded_bytes += body.len();
        state.files.insert(path.into(), Some(body));
        state.revision += 1;
        if state.async_writes {
            return send(stream, "202 Accepted", "", b"");
        }
        return send(stream, "201 Created", "", b"");
    }
    if url.path() == "/content" {
        assert!(
            !headers.contains_key("authorization"),
            "OAuth was forwarded to the download server"
        );
        if pairs.contains_key("listed") && state.expired_links {
            return send(stream, "403 Forbidden", "", b"");
        }
        let data = state.files.get(path).unwrap().as_ref().unwrap();
        state.downloads += 1;
        if state.ignore_range {
            return send(stream, "200 OK", "", data);
        }
        let range = headers["range"].strip_prefix("bytes=").unwrap();
        let (start, end) = range.split_once('-').unwrap();
        let start = start.parse::<usize>().unwrap();
        let end = end.parse::<usize>().unwrap();
        state.bytes_requested += end + 1 - start;
        let header_start = if state.wrong_range { start + 1 } else { start };
        let digest = crate::journal::copy_digest(&data[..], io::sink()).unwrap();
        let extra = format!(
            "Content-Range: bytes {header_start}-{end}/{}\r\nETag: \"{digest}\"\r\n",
            data.len()
        );
        return send(stream, "206 Partial Content", &extra, &data[start..=end]);
    }
    if headers.get("authorization").map(String::as_str) != Some("OAuth fixture") {
        return send(stream, "401 Unauthorized", "", b"");
    }
    let json = match url.path() {
        "/v1/disk" if pairs.get("fields").is_some_and(|field| field == "revision") => {
            state.revision_checks += 1;
            if state.omit_revision {
                json!({})
            } else {
                json!({"revision": state.revision})
            }
        }
        "/v1/disk" => {
            json!({"user":{"uid":state.account,"login":"drive.test","display_name":"Drive Test"},"total_space":1_000_000_000_u64,"used_space":200_000_u64})
        }
        "/v1/disk/operations/transfer"
        | "/v1/disk/operations/move"
        | "/v1/disk/operations/delete" => {
            if state.pending_operation_polls > 0 {
                state.pending_operation_polls -= 1;
                json!({"status":"in-progress"})
            } else {
                state.completed_operations += 1;
                json!({"status":"success"})
            }
        }
        "/v1/disk/resources/upload" => {
            assert_eq!(pairs["overwrite"], "false");
            let mut link = url.join("/upload").unwrap();
            link.query_pairs_mut().append_pair("path", path);
            let reply = json!({"href":link.as_str(), "operation_id":"transfer"});
            if let Some((started, release)) = state.upload_gate.take() {
                delayed_json(stream, started, release, reply);
                return;
            }
            reply
        }
        "/v1/disk/resources/move" => {
            assert_eq!(method, "POST");
            let replace = pairs["overwrite"] == "true";
            if replace {
                assert!(
                    state.files.contains_key(path),
                    "Unexpected overwrite of a new name"
                );
            }
            if state.fail_move {
                return send(stream, "503 Unavailable", "", b"");
            }
            let from = pairs["from"].as_ref();
            if state.files.contains_key(path) && !replace {
                return send(stream, "409 Conflict", "", b"");
            }
            if !state.files.contains_key(from) {
                return send(stream, "404 Not Found", "", b"");
            }
            let keys: Vec<_> = state
                .files
                .keys()
                .filter(|k| k.as_str() == from || k.starts_with(&format!("{from}/")))
                .cloned()
                .collect();
            for key in keys {
                let data = state.files.remove(&key).unwrap();
                state
                    .files
                    .insert(format!("{path}{}", &key[from.len()..]), data);
            }
            state.revision += 1;
            if state.async_writes {
                let result = json!({"href":url.join("/v1/disk/operations/move").unwrap().as_str()});
                return send(
                    stream,
                    "202 Accepted",
                    "",
                    &serde_json::to_vec(&result).unwrap(),
                );
            }
            return send(stream, "201 Created", "", b"");
        }
        "/v1/disk/resources" if method == "PUT" => {
            if state.files.contains_key(path) {
                return send(stream, "409 Conflict", "", b"");
            }
            state.files.insert(path.into(), None);
            state.revision += 1;
            return send(stream, "201 Created", "", b"");
        }
        "/v1/disk/resources" if method == "DELETE" => {
            assert_eq!(pairs["permanently"], "false");
            let Some(data) = state.files.get(path) else {
                return send(stream, "404 Not Found", "", b"");
            };
            if let Some(data) = data {
                let digest = crate::journal::copy_digest(&data[..], io::sink()).unwrap();
                if pairs.get("md5").map(|v| v.as_ref()) != Some(digest.as_str()) {
                    return send(stream, "412 Precondition Failed", "", b"");
                }
            }
            let data = state.files.remove(path).unwrap();
            state.trash.push((path.into(), data));
            state.revision += 1;
            if state.async_writes {
                let result =
                    json!({"href":url.join("/v1/disk/operations/delete").unwrap().as_str()});
                return send(
                    stream,
                    "202 Accepted",
                    "",
                    &serde_json::to_vec(&result).unwrap(),
                );
            }
            return send(stream, "204 No Content", "", b"");
        }
        "/v1/disk/resources/download" => {
            let mut link = url.join("/content").unwrap();
            link.query_pairs_mut().append_pair("path", path);
            json!({"href":link.as_str()})
        }
        "/v1/disk/resources" if pairs.contains_key("offset") => {
            if state.fail_listing {
                return send(stream, "503 Unavailable", "", b"");
            }
            let offset = pairs["offset"].parse::<usize>().unwrap();
            state.pages.push(offset);
            let parent = path.trim_end_matches('/');
            let items = state
                .files
                .iter()
                .filter(|(p, _)| p.rsplit_once('/').unwrap().0 == parent)
                .map(|(p, data)| {
                    let mut item = resource(p, data.as_ref(), state.revision);
                    if data.is_some()
                        && state.listing_links
                        && pairs["fields"]
                            .split(',')
                            .any(|f| f == "_embedded.items.file")
                    {
                        let mut link = url.join("/content").unwrap();
                        link.query_pairs_mut()
                            .append_pair("path", p)
                            .append_pair("listed", "1");
                        item["file"] = json!(link.as_str());
                    }
                    item
                })
                .collect::<Vec<_>>();
            let limit = pairs["limit"].parse::<usize>().unwrap().min(2);
            let page = json!({"path": path, "type": "dir", "_embedded":{"offset":offset,"total":items.len(),"items":items.iter().skip(offset).take(limit).collect::<Vec<_>>()}});
            if state
                .listing_gate
                .as_ref()
                .is_some_and(|(target, _, _)| *target == path)
                && pairs["fields"]
                    .split(',')
                    .any(|field| field == "_embedded.items.path")
                && let Some((_, started, release)) = state.listing_gate.take()
            {
                delayed_json(stream, started, release, page);
                return;
            }
            page
        }
        "/v1/disk/resources" if path == "disk:/" => json!({"path":"disk:/"}),
        "/v1/disk/resources" => match state.files.get(path) {
            Some(data) => resource(path, data.as_ref(), state.revision),
            None => return send(stream, "404 Not Found", "", b""),
        },
        _ => return send(stream, "404 Not Found", "", b""),
    };
    send(
        stream,
        "200 OK",
        "Content-Type: application/json\r\n",
        &serde_json::to_vec(&json).unwrap(),
    );
}
