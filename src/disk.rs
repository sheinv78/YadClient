mod rate_limit;

use crate::Result;
use crate::i18n::Text;
use crate::provider::{CloudStorage, ReadStream, http::validate_range};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, RANGE, RETRY_AFTER};
use reqwest::{Method, StatusCode, Url, redirect};
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

const API: &str = "https://cloud-api.yandex.net/v1/disk";
const PAGE_SIZE: usize = 200;

const RESOURCE_FIELDS: &str = "type,name,path,size,created,modified,revision,md5,sha256";
pub(crate) use crate::provider::{Identity, Kind, ROOT, Resource, User};

pub(crate) static MODULE: crate::provider::CloudModule = crate::provider::CloudModule {
    name: Text::YandexName,
    title: Text::Title,
    sign_in: Text::SignInToConnect,
    connected: Text::ConnectedAccount,
    connecting: Text::Connecting,
    command: None,
    directory: "",
    default_letter: 'Y',
    password: None,
    signed_in: || crate::credentials::read().is_ok_and(|token| !token.is_empty()),
    session: || Ok(Box::new(Disk::new(&crate::credentials::read()?)?)),
};

pub struct Disk {
    api: Client,
    downloads: Client,
    base: String,
    authorization: HeaderValue,
    listed_links: Mutex<DownloadLinks>,
    rate_limiter: Arc<rate_limit::RateLimiter>,
}

#[derive(Deserialize)]
struct Account {
    user: User,
}

#[derive(Deserialize)]
struct Folder {
    #[serde(rename = "_embedded")]
    children: Page,
}

#[derive(Deserialize)]
struct Page {
    offset: usize,
    total: usize,
    items: Vec<ListedResource>,
}

#[derive(Deserialize)]
struct ListedResource {
    #[serde(flatten)]
    resource: Resource,
    file: Option<String>,
}

#[derive(Default)]
struct DownloadLinks {
    entries: HashMap<Identity, Option<Arc<str>>>,
    order: VecDeque<Identity>,
}

impl DownloadLinks {
    fn insert(&mut self, identity: Identity, href: String) {
        if let Some(previous) = self.entries.get_mut(&identity) {
            *previous = Some(href.into());
            return;
        }
        if self.order.len() == 1024 {
            self.entries.remove(&self.order.pop_front().unwrap());
        }
        self.order.push_back(identity.clone());
        self.entries.insert(identity, Some(href.into()));
    }
}

#[derive(Deserialize)]
struct Link {
    href: String,
    operation_id: Option<String>,
}

fn operation_poll_delays() -> impl Iterator<Item = Duration> {
    [0, 100, 250, 500]
        .into_iter()
        .chain(std::iter::repeat_n(1000, 119))
        .map(Duration::from_millis)
}

struct RateLimitRetries {
    retries: u32,
    pause_budget: Duration,
}

impl Default for RateLimitRetries {
    fn default() -> Self {
        Self {
            retries: 0,
            pause_budget: Duration::from_secs(30),
        }
    }
}

fn retry_after_delay(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822).ok()?;
    Some(
        (date - time::OffsetDateTime::now_utc())
            .try_into()
            .unwrap_or(Duration::ZERO),
    )
}

impl RateLimitRetries {
    fn send(
        &mut self,
        disk: &Disk,
        retryable: bool,
        request: impl Fn() -> RequestBuilder,
    ) -> Result<Response> {
        const MAX_RETRIES: u32 = 3;
        loop {
            let pending = request();
            let generation = disk.rate_limiter.acquire(&mut self.pause_budget)?;
            let response = pending.send().map_err(|e| e.without_url())?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                if response.status().is_success() {
                    disk.rate_limiter.succeed(generation);
                }
                return Ok(response);
            }
            let delay = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(retry_after_delay)
                .unwrap_or_else(|| Duration::from_secs(1 << self.retries));
            disk.rate_limiter.throttle(generation, delay);
            if !retryable || self.retries == MAX_RETRIES || delay > self.pause_budget {
                return Ok(response);
            }
            self.retries += 1;
        }
    }
}

impl Disk {
    pub fn new(token: &str) -> Result<Self> {
        Self::connect(API, token)
    }

    pub(crate) fn connect(base: &str, token: &str) -> Result<Self> {
        if token.trim().is_empty() {
            return Err(crate::i18n::Text::EmptyToken.into());
        }
        let mut authorization = HeaderValue::from_str(&format!("OAuth {token}"))?;
        authorization.set_sensitive(true);
        // Локальный HTTP доступен только тестовому серверу в модульных тестах.
        let https_only = !(cfg!(test) && base.starts_with("http://127.0.0.1:"));
        let builder = || {
            Client::builder()
                .user_agent(concat!("YadClient/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .https_only(https_only)
        };
        Ok(Self {
            api: builder()
                .redirect(redirect::Policy::none())
                .timeout(Duration::from_secs(25))
                .build()?,
            downloads: builder().timeout(Duration::from_secs(600)).build()?,
            base: base.to_owned(),
            authorization,
            listed_links: Mutex::default(),
            rate_limiter: rate_limit::for_endpoint(base),
        })
    }

    fn api_request(
        &self,
        method: Method,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> RequestBuilder {
        self.api
            .request(method, format!("{}{endpoint}", self.base))
            .header(AUTHORIZATION, self.authorization.clone())
            .header(ACCEPT, "application/json")
            .query(query)
    }

    fn request(&self, method: Method, endpoint: &str, query: &[(&str, &str)]) -> Result<Response> {
        RateLimitRetries::default().send(self, method == Method::GET, || {
            self.api_request(method.clone(), endpoint, query)
        })
    }

    fn get<T: DeserializeOwned>(&self, endpoint: &str, query: &[(&str, &str)]) -> Result<T> {
        let response = self.request(Method::GET, endpoint, query)?;
        if !response.status().is_success() {
            return Err(format!(
                "Disk API GET {endpoint} returned HTTP {}",
                response.status()
            )
            .into());
        }
        Ok(response.json().map_err(|e| e.without_url())?)
    }

    pub fn revision(&self) -> Result<Option<u64>> {
        #[derive(Deserialize)]
        struct DiskInfo {
            revision: Option<u64>,
        }
        Ok(self
            .get::<DiskInfo>("", &[("fields", "revision")])?
            .revision)
    }

    pub fn check_read_access(&self) -> Result<()> {
        let _: serde_json::Value = self.get(
            "/resources",
            &[("path", ROOT), ("limit", "1"), ("fields", "path")],
        )?;
        Ok(())
    }

    pub fn check_write_access(&self, probe: &str) -> Result<()> {
        let _: Link = self.get(
            "/resources/upload",
            &[("path", probe), ("overwrite", "false")],
        )?;
        Ok(())
    }

    fn wait_operation(&self, link: Url, mut retries: RateLimitRetries) -> Result<()> {
        let base = Url::parse(&self.base)?;
        let path = format!("{}/operations", base.path());
        if link.origin() != base.origin()
            || (link.path() != path && !link.path().starts_with(&format!("{path}/")))
        {
            return Err("Invalid API operation URL".into());
        }
        #[derive(Deserialize)]
        struct Operation {
            status: String,
        }
        for delay in operation_poll_delays() {
            std::thread::sleep(delay);
            let response = retries
                .send(self, true, || {
                    self.api
                        .get(link.clone())
                        .header(AUTHORIZATION, self.authorization.clone())
                })?
                .error_for_status()
                .map_err(|e| e.without_url())?;
            match response
                .json::<Operation>()
                .map_err(|e| e.without_url())?
                .status
                .as_str()
            {
                "success" => return Ok(()),
                "in-progress" => continue,
                _ => return Err("Asynchronous Disk operation failed".into()),
            }
        }
        Err("Disk operation is still pending".into())
    }

    fn finish(&self, response: Response, retries: RateLimitRetries) -> Result<()> {
        let response = response.error_for_status().map_err(|e| e.without_url())?;
        if response.status() == StatusCode::ACCEPTED {
            let link: Link = response.json().map_err(|e| e.without_url())?;
            self.wait_operation(Url::parse(&link.href)?, retries)?;
        } else if !response.status().is_success() {
            return Err(format!("Unexpected API status {}", response.status()).into());
        }
        Ok(())
    }

    pub fn move_new(&self, from: &str, to: &str) -> Result<()> {
        self.rename(from, to, false)
    }

    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        self.finish(
            self.request(
                Method::POST,
                "/resources/move",
                &[
                    ("from", from),
                    ("path", to),
                    ("overwrite", if replace { "true" } else { "false" }),
                ],
            )?,
            RateLimitRetries::default(),
        )
    }

    pub fn trash(&self, path: &str, digest: Option<&str>) -> Result<()> {
        let mut query = vec![("path", path), ("permanently", "false")];
        if let Some(md5) = digest {
            query.push(("md5", md5));
        }
        let mut retries = RateLimitRetries::default();
        let conditional =
            digest.is_some_and(|md5| md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit()));
        let response = retries.send(self, conditional, || {
            self.api_request(Method::DELETE, "/resources", &query)
        })?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.finish(response, retries)
    }

    pub fn upload_new(&self, path: &str, file: std::fs::File) -> Result<()> {
        let link: Link = self.get(
            "/resources/upload",
            &[("path", path), ("overwrite", "false")],
        )?;
        let response = self
            .downloads
            .put(Url::parse(&link.href)?)
            .body(file)
            .send()
            .and_then(Response::error_for_status)
            .map_err(|e| e.without_url())?;
        if response.status() == StatusCode::ACCEPTED {
            let id = link.operation_id.ok_or("Missing upload operation ID")?;
            let mut url = Url::parse(&format!("{}/operations", self.base))?;
            url.path_segments_mut()
                .map_err(|_| "Invalid operation URL")?
                .push(&id);
            self.wait_operation(url, RateLimitRetries::default())?;
        } else if response.status() != StatusCode::CREATED {
            return Err(format!("Unexpected upload status {}", response.status()).into());
        }
        Ok(())
    }

    fn download_range(&self, href: &str, start: i64, end: i64) -> Result<Response> {
        // Ссылка подписана Яндексом. Заголовок OAuth нужен только серверу API.
        let url = Url::parse(href).map_err(|_| "Invalid download URL")?;
        Ok(self
            .downloads
            .get(url)
            .header(RANGE, format!("bytes={start}-{}", end - 1))
            .send()
            .map_err(|e| e.without_url())?)
    }
}

#[cfg(test)]
#[test]
#[ignore = "reads a sample file from YADCLIENT_TEST_PHOTO_FOLDER on the signed-in account"]
fn listed_download_link_reads_the_expected_photo_version() -> Result<()> {
    let disk = Disk::new(&crate::credentials::read()?)?;
    let directory = std::env::var("YADCLIENT_TEST_PHOTO_FOLDER")?;
    let photo = disk
        .list(&directory)?
        .into_iter()
        .find(|r| r.kind == Kind::File && r.length().unwrap_or(0) > 0)
        .ok_or("No downloadable file in the sample directory")?;
    let href = disk
        .listed_links
        .lock()
        .unwrap()
        .entries
        .get(&photo.identity())
        .cloned()
        .flatten()
        .ok_or("No link in directory response")?;
    let response = disk.download_range(&href, 0, 1)?;
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok());
    eprintln!(
        "Listing includes a link; range status {}; ETag matches MD5: {}",
        response.status(),
        etag.is_some_and(|v| Some(v.trim_matches('"')) == photo.md5.as_deref())
    );
    let mut from_listing = [0; 1];
    let mut from_download = [0; 1];
    let size = photo.length()?;
    disk.open_listed_range(&photo.identity(), size, 0, 1)?
        .read_exact(&mut from_listing)?;
    disk.open_range(&photo.identity(), size, 0, 1)?
        .read_exact(&mut from_download)?;
    assert_eq!(from_listing, from_download);
    Ok(())
}

impl CloudStorage for Disk {
    fn provider(&self) -> crate::Provider {
        crate::Provider::Yandex
    }
    fn space(&self) -> Result<(u64, u64)> {
        #[derive(Deserialize)]
        struct Space {
            total_space: u64,
            used_space: u64,
        }
        let space: Space = self.get("", &[("fields", "total_space,used_space")])?;
        Ok((
            space.total_space,
            space.total_space.saturating_sub(space.used_space),
        ))
    }

    fn user(&self) -> Result<User> {
        let account: Account =
            self.get("", &[("fields", "user.uid,user.login,user.display_name")])?;
        if account.user.uid.is_empty() {
            return Err("Disk API returned an empty account identifier".into());
        }
        Ok(account.user)
    }

    fn resource(&self, path: &str) -> Result<Option<Resource>> {
        let response = self.request(
            Method::GET,
            "/resources",
            &[("path", path), ("fields", RESOURCE_FIELDS)],
        )?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(
            response
                .error_for_status()
                .map_err(|e| e.without_url())?
                .json()
                .map_err(|e| e.without_url())?,
        ))
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        self.finish(
            self.request(Method::PUT, "/resources", &[("path", path)])?,
            RateLimitRetries::default(),
        )
    }

    fn list(&self, parent: &str) -> Result<Vec<Resource>> {
        let fields = format!(
            "_embedded.offset,_embedded.total,_embedded.items.file,{}",
            RESOURCE_FIELDS
                .split(',')
                .map(|field| format!("_embedded.items.{field}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut entries = Vec::new();
        let mut names = HashSet::new();
        let mut expected_total = None;
        loop {
            let offset = entries.len();
            let page = self
                .get::<Folder>(
                    "/resources",
                    &[
                        ("path", parent),
                        ("fields", &fields),
                        ("sort", "name"),
                        ("limit", &PAGE_SIZE.to_string()),
                        ("offset", &offset.to_string()),
                    ],
                )?
                .children;
            if page.offset != offset
                || expected_total.is_some_and(|total| total != page.total)
                || (page.items.is_empty() && offset < page.total)
            {
                return Err(
                    format!("Directory listing changed during pagination: {parent}").into(),
                );
            }
            expected_total = Some(page.total);
            let mut links = self.listed_links.lock().unwrap();
            for ListedResource {
                resource: entry,
                file,
            } in page.items
            {
                let expected = format!("{}/{}", parent.trim_end_matches('/'), entry.name);
                if entry.name.is_empty()
                    || entry.name.contains('/')
                    || entry.path != expected
                    || !names.insert(entry.name.clone())
                {
                    return Err(format!("Invalid or duplicate directory entry in {parent}").into());
                }
                entry.length()?;
                if let Some(href) = file
                    && entry.md5.as_ref().is_some_and(|md5| {
                        md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                {
                    links.insert(entry.identity(), href);
                }
                entries.push(entry);
            }
            if entries.len() == page.total {
                return Ok(entries);
            }
            if entries.len() > page.total {
                return Err(format!("Invalid directory entry count in {parent}").into());
            }
        }
    }

    fn directory_is_empty(&self, path: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Directory {
            path: String,
            #[serde(rename = "type")]
            kind: Kind,
            #[serde(rename = "_embedded")]
            children: FirstPage,
        }
        #[derive(Deserialize)]
        struct FirstPage {
            total: usize,
            items: Vec<serde::de::IgnoredAny>,
        }
        let directory: Directory = self.get(
            "/resources",
            &[
                ("path", path),
                ("limit", "1"),
                ("offset", "0"),
                ("fields", "path,type,_embedded.total,_embedded.items.name"),
            ],
        )?;
        if directory.path != path || directory.kind != Kind::Dir {
            return Err("Unexpected directory in emptiness check".into());
        }
        Ok(directory.children.total == 0 && directory.children.items.is_empty())
    }

    fn open_range(
        &self,
        identity: &Identity,
        size: i64,
        start: i64,
        end: i64,
    ) -> Result<ReadStream> {
        if !(0 <= start && start < end && end <= size) {
            return Err("Invalid file range".into());
        }
        let link: Link = self.get("/resources/download", &[("path", &identity.path)])?;
        let current: Resource = self.get(
            "/resources",
            &[("path", &identity.path), ("fields", RESOURCE_FIELDS)],
        )?;
        if current.identity() != *identity || current.length()? != size {
            return Err("The cloud file has changed; waiting for a directory refresh".into());
        }
        let response = self.download_range(&link.href, start, end)?;
        validate_range(response, size, start, end)
    }

    fn open_listed_range(
        &self,
        identity: &Identity,
        size: i64,
        start: i64,
        end: i64,
    ) -> Result<ReadStream> {
        if !(0 <= start && start < end && end <= size) {
            return Err("Invalid file range".into());
        }
        let href = self
            .listed_links
            .lock()
            .unwrap()
            .entries
            .get(identity)
            .cloned()
            .flatten();
        if let Some(ref href) = href
            && let Ok(response) = self.download_range(href, start, end)
            && response.status().is_success()
        {
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.trim_matches('"'));
            if etag.is_some_and(|tag| tag.eq_ignore_ascii_case(&identity.version)) {
                return validate_range(response, size, start, end);
            }
        }
        if let Some(href) = href
            && let Some(entry) = self.listed_links.lock().unwrap().entries.get_mut(identity)
            && entry
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &href))
        {
            *entry = None;
        }
        self.open_range(identity, size, start, end)
    }

    fn rename_entry(&self, from: &Resource, to: &str, replaced: Option<&Resource>) -> Result<()> {
        self.rename(&from.path, to, replaced.is_some())
    }
    fn remove(&self, entry: &Resource) -> Result<()> {
        self.trash(&entry.path, entry.md5.as_deref())
    }
    fn publish(
        &self,
        op: &crate::journal::Upload,
        original: &Resource,
        payload: &std::path::Path,
    ) -> Result<Resource> {
        // A newly created empty file can be uploaded directly with overwrite=false.
        // A queued operation from an earlier release may already have a staging file.
        let fresh_empty = original.kind == Kind::File
            && original.created.is_empty()
            && original.modified.is_empty()
            && !original.versioned()
            && original.size == Some(0)
            && op.base.is_none()
            && op.digest == "d41d8cd98f00b204e9800998ecf8427e";
        if fresh_empty && payload.metadata()?.len() == 0 && self.resource(&op.stage)?.is_none() {
            let upload = self.upload_new(&op.target, std::fs::File::open(payload)?);
            match self.resource(&op.target)? {
                Some(saved)
                    if saved.kind == Kind::File
                        && saved.size == Some(0)
                        && saved.md5.as_deref() == Some(&op.digest) =>
                {
                    return Ok(saved);
                }
                // An existing target won the create race. Preserve both files using
                // the same conflict path recorded in the durable upload manifest.
                Some(_) if upload.is_err() => {}
                _ => {
                    upload?;
                    return Err("Published empty file is not confirmed".into());
                }
            }
        }
        crate::catalog::publish(self, op, payload)
    }
}

#[test]
#[cfg(test)]
fn async_delete_retries_quickly_and_waits_for_confirmation() -> Result<()> {
    let delays: Vec<_> = operation_poll_delays().take(7).collect();
    assert_eq!(
        delays,
        [0, 100, 250, 500, 1000, 1000, 1000].map(Duration::from_millis)
    );

    let server = crate::tests::fixture::Server::new();
    {
        let mut state = server.state.lock().unwrap();
        state.async_writes = true;
        state.pending_operation_polls = 1;
    }
    server
        .disk()
        .trash("disk:/empty.txt", Some("d41d8cd98f00b204e9800998ecf8427e"))?;
    let state = server.state.lock().unwrap();
    assert_eq!(state.requests, 3);
    assert_eq!(state.completed_operations, 1);
    Ok(())
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;
    use crate::tests::fixture::{Server, send};
    use serde_json::json;

    const DIGEST: &str = "d41d8cd98f00b204e9800998ecf8427e";

    #[test]
    fn accepted_delete_retries_the_operation_url_only() -> Result<()> {
        let server = Server::with_responder(|stream, method, url, _, _, state| {
            state.requests += 1;
            match (state.requests, method, url.path()) {
                (1, "DELETE", "/v1/disk/resources") => {
                    send(stream, "429 Too Many Requests", "Retry-After: 1\r\n", b"")
                }
                (3, "GET", "/v1/disk/operations/delete") => {
                    send(stream, "429 Too Many Requests", "Retry-After: 0\r\n", b"")
                }
                (2, "DELETE", "/v1/disk/resources") => {
                    assert!(url.query_pairs().any(|(k, v)| k == "md5" && v == DIGEST));
                    let link =
                        json!({"href":url.join("/v1/disk/operations/delete").unwrap().as_str()});
                    send(
                        stream,
                        "202 Accepted",
                        "",
                        &serde_json::to_vec(&link).unwrap(),
                    );
                }
                (4, "GET", "/v1/disk/operations/delete") => {
                    send(stream, "200 OK", "", br#"{"status":"success"}"#)
                }
                request => panic!("Unexpected request {request:?}"),
            }
        });
        let start = Instant::now();
        server.disk().trash("disk:/empty.txt", Some(DIGEST))?;
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert_eq!(server.state.lock().unwrap().requests, 4);
        Ok(())
    }

    #[test]
    fn list_retries_after_a_temporary_rate_limit() -> Result<()> {
        let server = Server::with_responder(|stream, method, _, _, _, state| {
            assert_eq!(method, "GET");
            state.requests += 1;
            if state.requests == 1 {
                send(stream, "429 Too Many Requests", "Retry-After: 0\r\n", b"");
            } else {
                send(
                    stream,
                    "200 OK",
                    "",
                    br#"{"_embedded":{"offset":0,"total":0,"items":[]}}"#,
                );
            }
        });
        assert!(server.disk().list(ROOT)?.is_empty());
        assert_eq!(server.state.lock().unwrap().requests, 2);
        Ok(())
    }

    #[test]
    fn retries_are_bounded_and_do_not_repeat_unconditional_deletes_or_conflicts() {
        let server = Server::with_responder(|stream, _, url, _, _, state| {
            state.requests += 1;
            if url
                .query_pairs()
                .any(|(k, v)| k == "path" && v == "disk:/conflict")
            {
                send(stream, "412 Precondition Failed", "", b"");
            } else {
                send(stream, "429 Too Many Requests", "Retry-After: 0\r\n", b"");
            }
        });
        let disk = server.disk();
        assert!(disk.trash("disk:/file", Some(DIGEST)).is_err());
        assert_eq!(server.state.lock().unwrap().requests, 4);
        assert!(disk.trash("disk:/folder", None).is_err());
        assert_eq!(server.state.lock().unwrap().requests, 5);
        assert!(disk.trash("disk:/conflict", Some(DIGEST)).is_err());
        assert_eq!(server.state.lock().unwrap().requests, 6);
    }

    #[test]
    fn throttled_delete_pauses_reads_on_other_sessions_at_the_same_endpoint() {
        let server = Server::with_responder(|stream, _, _, _, _, state| {
            state.requests += 1;
            send(
                stream,
                "429 Too Many Requests",
                "Retry-After: 3600\r\n",
                b"",
            );
        });
        let disk = server.disk();
        assert!(disk.trash("disk:/first", Some(DIGEST)).is_err());
        let reader = server.disk();
        assert!(reader.list(ROOT).is_err());
        assert_eq!(server.state.lock().unwrap().requests, 1);
        let other_server = Server::new();
        assert!(other_server.disk().list(ROOT).is_ok());
        assert_eq!(
            retry_after_delay(&HeaderValue::from_static("Fri, 02 Jan 1970 12:00:00 GMT")),
            Some(Duration::ZERO)
        );
    }
}

#[test]
#[cfg(test)]
fn new_empty_upload_is_direct_and_recovers_legacy_staging_and_conflicts() -> Result<()> {
    use crate::{
        journal::Upload,
        tests::{TestRoot, fixture::Server},
    };
    let server = Server::new();
    let disk = server.disk();
    let dir = TestRoot::new();
    let payload = dir.0.join("empty");
    std::fs::write(&payload, [])?;
    let op = Upload {
        key: "New Text Document.txt".into(),
        target: "disk:/New Text Document.txt".into(),
        stage: "disk:/New Text Document (conflict).txt".into(),
        base: None,
        digest: crate::journal::copy_digest(std::io::empty(), std::io::sink())?,
        file_id: 0,
    };
    let original = Resource {
        kind: Kind::File,
        name: "New Text Document.txt".into(),
        path: op.target.clone(),
        size: Some(0),
        created: String::new(),
        modified: String::new(),
        revision: None,
        md5: None,
        etag: None,
        mail_content_hash: None,
        sha256: None,
    };
    server.state.lock().unwrap().fail_move = true;
    let saved = disk.publish(&op, &original, &payload)?;
    assert_eq!(saved.path, op.target);
    assert_eq!(saved.md5.as_deref(), Some(op.digest.as_str()));
    assert_eq!(server.state.lock().unwrap().requests, 4);
    // A previous attempt may have completed before its manifest was retired.
    assert_eq!(disk.publish(&op, &original, &payload)?.path, op.target);
    {
        let mut state = server.state.lock().unwrap();
        assert!(!state.files.contains_key(&op.stage));
        state
            .files
            .insert(op.target.clone(), Some(b"remote content".to_vec()));
    }
    assert_eq!(disk.publish(&op, &original, &payload)?.path, op.stage);
    {
        let mut state = server.state.lock().unwrap();
        assert_eq!(
            state.files[&op.target].as_deref(),
            Some(b"remote content".as_slice())
        );
        assert_eq!(state.files[&op.stage], Some(Vec::new()));
        // Legacy manifest with its matching staging file but an absent target.
        state.files.remove(&op.target);
        state.fail_move = false;
    }
    assert_eq!(disk.publish(&op, &original, &payload)?.path, op.target);
    let state = server.state.lock().unwrap();
    assert!(!state.files.contains_key(&op.stage));
    assert_eq!(state.files[&op.target], Some(Vec::new()));
    Ok(())
}
