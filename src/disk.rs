use crate::Result;
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_RANGE, HeaderValue, RANGE};
use reqwest::{Method, StatusCode, Url, redirect};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const API: &str = "https://cloud-api.yandex.net/v1/disk";
const PAGE_SIZE: usize = 200;

const RESOURCE_FIELDS: &str = "type,name,path,size,created,modified,revision,md5";
pub const ROOT: &str = "disk:/";

pub struct Disk {
    api: Client,
    downloads: Client,
    base: String,
    authorization: HeaderValue,
    listed_links: Mutex<DownloadLinks>,
}

#[derive(Deserialize)]
struct Account {
    user: User,
}

#[derive(Deserialize)]
pub(crate) struct User {
    pub uid: String,
    login: Option<String>,
    display_name: Option<String>,
}

impl User {
    pub fn drive_label(&self) -> &str {
        [self.login.as_deref(), self.display_name.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .unwrap_or("YadClient")
    }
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

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub name: String,
    pub path: String,
    pub size: Option<i64>,
    pub created: String,
    pub modified: String,
    pub revision: Option<u64>,
    pub md5: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Identity {
    pub path: String,
    pub version: String,
}

impl Resource {
    pub fn identity(&self) -> Identity {
        let version = match self.kind {
            Kind::Dir => String::new(),
            Kind::File => self
                .md5
                .clone()
                .or_else(|| self.revision.map(|n| n.to_string()))
                .unwrap_or_else(|| self.modified.clone()),
        };
        Identity {
            path: self.path.clone(),
            version,
        }
    }

    pub fn length(&self) -> Result<i64> {
        match self.kind {
            Kind::Dir => Ok(0),
            Kind::File => self
                .size
                .filter(|size| *size >= 0)
                .ok_or_else(|| format!("Missing file size for {}", self.path).into()),
        }
    }
}

impl Disk {
    pub fn space(&self) -> Result<(u64, u64)> {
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
        })
    }

    fn request(&self, method: Method, endpoint: &str, query: &[(&str, &str)]) -> Result<Response> {
        Ok(self
            .api
            .request(method, format!("{}{endpoint}", self.base))
            .header(AUTHORIZATION, self.authorization.clone())
            .header(ACCEPT, "application/json")
            .query(query)
            .send()
            .map_err(|e| e.without_url())?)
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

    pub fn user(&self) -> Result<User> {
        let account: Account =
            self.get("", &[("fields", "user.uid,user.login,user.display_name")])?;
        if account.user.uid.is_empty() {
            return Err("Disk API returned an empty account identifier".into());
        }
        Ok(account.user)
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

    pub fn resource(&self, path: &str) -> Result<Option<Resource>> {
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

    fn wait_operation(&self, link: Url) -> Result<()> {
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
        for _ in 0..120 {
            let response = self
                .api
                .get(link.clone())
                .header(AUTHORIZATION, self.authorization.clone())
                .send()
                .and_then(Response::error_for_status)
                .map_err(|e| e.without_url())?;
            match response
                .json::<Operation>()
                .map_err(|e| e.without_url())?
                .status
                .as_str()
            {
                "success" => return Ok(()),
                "in-progress" => std::thread::sleep(Duration::from_secs(1)),
                _ => return Err("Asynchronous Disk operation failed".into()),
            }
        }
        Err("Disk operation is still pending".into())
    }

    fn finish(&self, response: Response) -> Result<()> {
        let response = response.error_for_status().map_err(|e| e.without_url())?;
        if response.status() == StatusCode::ACCEPTED {
            let link: Link = response.json().map_err(|e| e.without_url())?;
            self.wait_operation(Url::parse(&link.href)?)?;
        } else if !response.status().is_success() {
            return Err(format!("Unexpected API status {}", response.status()).into());
        }
        Ok(())
    }

    pub fn mkdir(&self, path: &str) -> Result<()> {
        self.finish(self.request(Method::PUT, "/resources", &[("path", path)])?)
    }

    pub fn move_new(&self, from: &str, to: &str) -> Result<()> {
        self.rename(from, to, false)
    }

    pub fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        self.finish(self.request(
            Method::POST,
            "/resources/move",
            &[
                ("from", from),
                ("path", to),
                ("overwrite", if replace { "true" } else { "false" }),
            ],
        )?)
    }

    pub fn trash(&self, path: &str, digest: Option<&str>) -> Result<()> {
        let mut query = vec![("path", path), ("permanently", "false")];
        if let Some(md5) = digest {
            query.push(("md5", md5));
        }
        let response = self.request(Method::DELETE, "/resources", &query)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.finish(response)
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
            self.wait_operation(url)?;
        } else if response.status() != StatusCode::CREATED {
            return Err(format!("Unexpected upload status {}", response.status()).into());
        }
        Ok(())
    }

    pub fn list(&self, parent: &str) -> Result<Vec<Resource>> {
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

    pub fn open_range(
        &self,
        identity: &Identity,
        size: i64,
        start: i64,
        end: i64,
    ) -> Result<Response> {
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
        Self::validate_range(response, size, start, end)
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

    pub fn open_listed_range(
        &self,
        identity: &Identity,
        size: i64,
        start: i64,
        end: i64,
    ) -> Result<Response> {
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
                return Self::validate_range(response, size, start, end);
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

    fn validate_range(response: Response, size: i64, start: i64, end: i64) -> Result<Response> {
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let expected = format!("bytes {start}-{}/{size}", end - 1);
                if response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    != Some(&expected)
                {
                    return Err("Download server returned a different byte range".into());
                }
                Ok(response)
            }
            StatusCode::OK => {
                let mut response = response;
                if response.content_length().is_some_and(|n| n != size as u64) {
                    return Err("Download size differs from the placeholder".into());
                }
                if start > 0
                    && io::copy(&mut (&mut response).take(start as u64), &mut io::sink())?
                        != start as u64
                {
                    return Err("Download ended before the requested offset".into());
                }
                Ok(response)
            }
            status => Err(format!("Download server returned HTTP {status}").into()),
        }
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
