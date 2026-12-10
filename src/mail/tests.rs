use super::*;
use crate::tests::{
    TestRoot,
    fixture::{FILE, LEAF, Server, State, send},
};
use std::{collections::BTreeMap, fs, net::TcpStream};

const EMAIL: &str = "fixture@mail.ru";
const PASSWORD: &str = "test-app-password";

#[test]
#[ignore = "reads a sample track from the configured Mail.ru account"]
fn configured_mail_account_reads_a_track_header() -> Result<()> {
    let directory = std::env::var("YADCLIENT_TEST_MAIL_DIRECTORY")?;
    let (email, password) = credentials::read_mail()?;
    let disk = MailDisk::new(&email, &password)?;
    let entry = disk
        .list(&directory)?
        .into_iter()
        .find(|r| r.name.to_ascii_lowercase().ends_with(".mp3") && r.size.unwrap_or(0) >= 4096)
        .ok_or("Missing sample track")?;
    let size = entry.length()?;
    let id = entry.identity();
    let mut buffer = [0; 4096];
    disk.open_range(&id, size, 0, 4096)?
        .read_exact(&mut buffer)?;
    disk.open_range(&id, size, size - 4096, size)?
        .read_exact(&mut buffer)?;
    Ok(())
}

const PHOTO_PATH: &str = "disk:/photo.png";

fn etag(path: &str, data: &[u8]) -> String {
    if path == PHOTO_PATH {
        return format!(
            "00000000{}",
            journal::copy_digest(data, io::sink()).unwrap()
        );
    }
    format!(
        "\"opaque-{}\"",
        journal::copy_digest(data, io::sink()).unwrap()
    )
}

fn href(path: &str) -> String {
    let mut url = Url::parse("https://example.test/").unwrap();
    if path != ROOT {
        url.path_segments_mut()
            .unwrap()
            .pop_if_empty()
            .extend(path[ROOT.len()..].split('/'));
    }
    url.path().replace('&', "&amp;")
}

fn row(path: &str, data: Option<&Vec<u8>>, include_etag: bool) -> String {
    let properties = match data {
        Some(data) => {
            let mut props = format!("<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength>", data.len());
            if include_etag {
                props.push_str(&format!("<D:getetag>{}</D:getetag>", etag(path, data)));
            }
            props
        }
        None => "<D:resourcetype><D:collection/></D:resourcetype><D:quota-used-bytes>40</D:quota-used-bytes><D:quota-available-bytes>60</D:quota-available-bytes>".into(),
    };
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>{properties}<D:getlastmodified>Wed, 02 Dec 2026 15:00:00 GMT</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat><D:propstat><D:prop><D:creationdate/></D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>",
        href(path)
    )
}

fn respond(
    socket: &mut TcpStream,
    method: &str,
    url: &Url,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
    state: &mut State,
) {
    let auth = format!("Basic {}", STANDARD.encode(format!("{EMAIL}:{PASSWORD}")));
    if headers.get("authorization") != Some(&auth) {
        return send(socket, "401 Unauthorized", "", &[]);
    }
    let path = format!(
        "{ROOT}{}",
        percent_encoding::percent_decode_str(url.path().trim_matches('/'))
            .decode_utf8()
            .unwrap()
    );
    let existing = state.files.get(&path);
    if headers.get("if-none-match").is_some_and(|tag| tag == "*") && existing.is_some()
        || headers.get("if-match").is_some_and(|tag| {
            existing
                .and_then(Option::as_ref)
                .is_none_or(|v| etag(&path, v) != *tag)
        })
    {
        return send(socket, "412 Precondition Failed", "", &[]);
    }
    match method {
        "PROPFIND" => {
            if existing.is_none() && path != ROOT {
                return send(socket, "404 Not Found", "", &[]);
            }
            let mut rows = row(
                &path,
                existing.and_then(Option::as_ref),
                !state.omit_revision,
            );
            if headers["depth"] == "1" {
                for (child, data) in &state.files {
                    if child.rsplit_once('/').unwrap().0 == path.trim_end_matches('/') {
                        rows.push_str(&row(child, data.as_ref(), !state.omit_revision));
                    }
                }
            }
            send(
                socket,
                "207 Multi-Status",
                "Content-Type: application/xml\r\n",
                format!("<D:multistatus xmlns:D=\"DAV:\">{rows}</D:multistatus>").as_bytes(),
            );
        }
        "GET" => {
            state.downloads += 1;
            let data = existing.unwrap().as_ref().unwrap();
            let (start, end) = headers["range"]
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse().unwrap();
            let tag_header = if state.omit_revision {
                String::new()
            } else {
                format!("ETag: {}\r\n", etag(&path, data))
            };
            send(
                socket,
                "206 Partial Content",
                &format!(
                    "Content-Range: bytes={start}-{end}/{}\r\n{tag_header}",
                    data.len()
                ),
                &data[start..=end],
            );
        }
        "PUT" => {
            assert!(headers.contains_key("if-match") || headers.contains_key("if-none-match"));
            state.files.insert(path, Some(body));
            send(socket, "201 Created", "", &[]);
        }
        "MKCOL" => {
            if existing.is_some() {
                return send(socket, "405 Method Not Allowed", "", &[]);
            }
            state.files.insert(path, None);
            send(socket, "201 Created", "", &[]);
        }
        "MOVE" => {
            let dest = Url::parse(&headers["destination"]).unwrap();
            let dest = format!(
                "disk:{}",
                percent_encoding::percent_decode_str(dest.path().trim_end_matches('/'))
                    .decode_utf8()
                    .unwrap()
            );
            if let Some(other) = state.files.get(&dest) {
                if headers["overwrite"] == "F" {
                    return send(socket, "412 Precondition Failed", "", &[]);
                }
                assert!(headers["if"].contains(&etag(&dest, other.as_ref().unwrap())));
            }
            let data = state.files.remove(&path).unwrap();
            state.files.insert(dest, data);
            send(socket, "201 Created", "", &[]);
        }
        "DELETE" => {
            state.files.remove(&path);
            send(socket, "204 No Content", "", &[]);
        }
        _ => send(socket, "405 Method Not Allowed", "", &[]),
    }
}

fn disk(server: &Server) -> Result<MailDisk> {
    MailDisk::connect(&server.origin(), EMAIL, PASSWORD)
}

#[test]
fn webdav_reads_unicode_paths_and_checks_versions_and_credentials() -> Result<()> {
    let server = Server::with_responder(respond);
    let disk = disk(&server)?;
    assert_eq!(disk.user()?.drive_label(), EMAIL);
    assert_eq!(disk.space()?, (100, 60));
    assert!(
        MailDisk::connect(&server.origin(), EMAIL, "wrong")?
            .user()
            .is_err()
    );
    let item = disk.list("disk:/Архив")?.pop().unwrap();
    assert_eq!(item.name, LEAF);
    assert_eq!(item.path, FILE);
    let mut bytes = vec![];
    let size = item.length()?;
    disk.open_range(&item.identity(), size, 3, 7)?
        .read_to_end(&mut bytes)?;
    assert_eq!(bytes, [3, 4, 5, 6]);
    server
        .state
        .lock()
        .unwrap()
        .files
        .get_mut(FILE)
        .unwrap()
        .as_mut()
        .unwrap()[0] ^= 1;
    assert!(disk.open_range(&item.identity(), size, 3, 7).is_err());
    assert!(disk.remove(&item).is_err());
    Ok(())
}

#[test]
fn webdav_upload_retries_and_conflicts_preserve_both_versions() -> Result<()> {
    let server = Server::with_responder(respond);
    let disk = disk(&server)?;
    let temp = TestRoot::new();
    let file = temp.0.join("payload");
    let data = b"edited file";
    fs::write(&file, data)?;
    let mut op = Upload {
        key: "untouched.txt".into(),
        target: "disk:/untouched.txt".into(),
        stage: "disk:/conflict.txt".into(),
        base: None,
        digest: journal::copy_digest(&data[..], io::sink())?,
        file_id: 0,
    };
    let original = disk.resource(&op.target)?.unwrap();
    let updated = disk.publish(&op, &original, &file)?;
    assert_eq!(updated.path, op.target);
    assert_eq!(disk.publish(&op, &original, &file)?, updated);
    fs::write(&file, b"local edit")?;
    op.digest = journal::copy_digest(File::open(&file)?, io::sink())?;
    let conflict = disk.publish(&op, &original, &file)?;
    assert_eq!(conflict.path, op.stage);
    assert_eq!(disk.publish(&op, &original, &file)?, conflict);
    assert_eq!(
        server.state.lock().unwrap().files[&op.target].as_deref(),
        Some(&data[..])
    );
    disk.mkdir("disk:/new")?;
    disk.rename_entry(&conflict, "disk:/new/renamed.txt", None)?;
    let moved = disk.resource("disk:/new/renamed.txt")?.unwrap();
    assert!(disk.rename_entry(&moved, &updated.path, None).is_err());
    disk.rename_entry(&moved, &updated.path, Some(&updated))?;
    disk.remove(&disk.resource(&updated.path)?.unwrap())?;
    assert!(disk.resource(&updated.path)?.is_none());
    disk.rename_entry(&disk.resource("disk:/new")?.unwrap(), "disk:/renamed", None)?;
    let directory = disk.resource("disk:/renamed")?.unwrap();
    assert_eq!(directory.kind, Kind::Dir);
    disk.remove(&directory)?;
    Ok(())
}

#[test]
fn malformed_multistatus_cannot_hide_or_redirect_directory_entries() -> Result<()> {
    let base = Url::parse(ENDPOINT)?;
    let xml = format!(
        "<multistatus xmlns='DAV:' xmlns:D='DAV:'>{}</multistatus>",
        row("disk:/test", Some(&vec![1]), true)
    );
    assert!(properties::parse(&xml.replace("/test", "https://example.org/test"), &base).is_err());
    assert!(properties::parse(&xml.replace("/test", "/a%2Fb"), &base).is_err());
    assert!(properties::parse(&format!("<!DOCTYPE x [<!ENTITY x 'test'>]>{xml}"), &base).is_err());
    Ok(())
}

fn with_drive(
    volume: crate::volume::Volume,
    letter: char,
    check: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    use std::{sync::mpsc, time::Duration};
    let root = crate::drive::Drive::path(letter);
    let (ready, mounted) = mpsc::channel();
    let (quit, stop) = mpsc::channel::<()>();
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(move || {
            volume.serve(
                letter,
                |seconds| {
                    !matches!(
                        stop.recv_timeout(Duration::from_millis(100 * u64::from(seconds))),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    )
                },
                || {
                    ready.send(())?;
                    Ok(())
                },
                |_| {},
            )
        });
        let result = mounted
            .recv_timeout(Duration::from_secs(15))
            .map_err(Into::into)
            .and_then(|()| check(&root));
        drop(quit);
        worker.join().unwrap()?;
        result
    })
}

#[test]
#[ignore = "mounts a temporary WinFsp drive using a local WebDAV server"]
fn small_reads_of_unversioned_photos_are_batched_per_open() -> Result<()> {
    let server = Server::with_responder(respond);
    let storage = TestRoot::new();
    let photo = "disk:/photo.jpg";
    let expected: Vec<u8> = (0..4_308_340).map(|i| (i % 251) as u8).collect();
    {
        let mut state = server.state.lock().unwrap();
        state.omit_revision = true;
        state.files.insert(photo.into(), Some(expected.clone()));
    }
    let volume = crate::volume::Volume::new(disk(&server)?, "fixture", EMAIL, &storage.0)?;
    with_drive(volume, crate::drive::preferred(), |root| {
        let path = root.join("photo.jpg");
        let mut file = fs::File::open(&path)?;
        // Windows может прочитать часть файла при открытии дескриптора.
        let downloads_at_open = server.state.lock().unwrap().downloads;
        let mut buf = [0; 4096];
        for chunk in expected.chunks(buf.len()) {
            file.read_exact(&mut buf[..chunk.len()])?;
            assert_eq!(chunk, &buf[..chunk.len()]);
        }
        assert!(server.state.lock().unwrap().downloads - downloads_at_open <= 3);
        drop(file);
        server
            .state
            .lock()
            .unwrap()
            .files
            .get_mut(photo)
            .unwrap()
            .as_mut()
            .unwrap()[0] ^= 0xff;
        fs::File::open(path)?.read_exact(&mut buf)?;
        assert_eq!(buf[0], expected[0] ^ 0xff);
        Ok(())
    })
}

#[test]
#[ignore = "mounts two temporary WinFsp drives using local test servers"]
fn mail_drive_reads_and_writes_through_windows() -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    let server = Server::with_responder(respond);
    let yandex = Server::new();
    let profile = TestRoot::new();
    let yandex_volume = crate::volume::Volume::new(yandex.disk(), "fixture", "Yandex", &profile.0)?;
    let mail_profile = profile.0.join("Mail");
    fs::create_dir(&mail_profile)?;
    let mail_volume = crate::volume::Volume::new(disk(&server)?, "fixture", EMAIL, &mail_profile)?;
    with_drive(yandex_volume, crate::drive::preferred(), |yandex_root| {
        let letter = if crate::drive::available('O') {
            'O'
        } else {
            crate::drive::preferred()
        };
        with_drive(mail_volume, letter, |root| {
            for drive in [root, yandex_root] {
                let info = fs::metadata(drive.join("untouched.txt"))?;
                assert_ne!(
                    info.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
                    0
                );
            }
            crate::tests::check_copy_of_cloud_only_file(&server, root)?;
            crate::tests::check_new_folder_name(&server, root)?;
            let data = fs::read(root.join("Архив").join(LEAF))?;
            assert_eq!(data.len(), 700_003);
            let dir = root.join("Mail fixture");
            fs::create_dir(&dir)?;
            fs::write(dir.join("новый.txt"), b"Windows write")?;
            fs::rename(dir.join("новый.txt"), dir.join("moved.txt"))?;
            assert_eq!(fs::read(dir.join("moved.txt"))?, b"Windows write");
            assert!(!yandex_root.join("Mail fixture").try_exists()?);
            fs::remove_file(dir.join("moved.txt"))?;
            fs::remove_dir(dir)?;
            Ok(())
        })?;
        assert_eq!(fs::read(yandex_root.join("untouched.txt"))?, b"cloud only");
        Ok(())
    })
}

#[test]
fn mail_content_hash_requires_a_matching_tag_on_each_download() -> Result<()> {
    let server = Server::with_responder(respond);
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert(PHOTO_PATH.into(), Some(b"first".to_vec()));
    let disk = disk(&server)?;
    let photo = disk.resource(PHOTO_PATH)?.unwrap();
    assert!(photo.versioned());
    assert!(photo.etag.is_none());
    let mut bytes = Vec::new();
    disk.open_range(&photo.identity(), 5, 0, 5)?
        .read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"first");
    server.state.lock().unwrap().omit_revision = true;
    assert!(disk.open_range(&photo.identity(), 5, 0, 5).is_err());
    {
        let mut state = server.state.lock().unwrap();
        state.omit_revision = false;
        state
            .files
            .insert(PHOTO_PATH.into(), Some(b"other".to_vec()));
    }
    assert!(disk.open_range(&photo.identity(), 5, 0, 5).is_err());
    let updated = disk.resource(PHOTO_PATH)?.unwrap();
    bytes.clear();
    disk.open_range(&updated.identity(), 5, 0, 5)?
        .read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"other");
    Ok(())
}

#[test]
#[ignore = "mounts a temporary WinFsp drive using a local WebDAV server"]
fn reopening_photo_with_mail_content_hash_reuses_downloaded_bytes() -> Result<()> {
    let server = Server::with_responder(respond);
    let storage = TestRoot::new();
    let expected = vec![73; 2_446_921];
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert(PHOTO_PATH.into(), Some(expected.clone()));
    let volume = crate::volume::Volume::new(disk(&server)?, "fixture", EMAIL, &storage.0)?;
    with_drive(volume, crate::drive::preferred(), |root| {
        let path = root.join("photo.png");
        assert_eq!(fs::read(&path)?, expected);
        let downloads = server.state.lock().unwrap().downloads;
        assert!(downloads > 0);
        assert_eq!(fs::read(&path)?, expected);
        assert_eq!(server.state.lock().unwrap().downloads, downloads);
        Ok(())
    })
}
