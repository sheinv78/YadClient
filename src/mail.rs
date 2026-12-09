use crate::provider::{CloudStorage, ReadStream, http::validate_range};
mod properties;
#[cfg(test)]
mod tests;

use crate::{
    Result, credentials,
    i18n::Text,
    journal::{self, Upload},
    provider::{Identity, Kind, ROOT, Resource, User},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use properties::{Properties, is_mail_content_hash, strong_tag};
use reqwest::{
    Method, StatusCode, Url,
    blocking::{Client, RequestBuilder, Response},
    header::{self, HeaderValue},
    redirect,
};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    path::Path,
    time::Duration,
};
use time::{
    OffsetDateTime,
    format_description::well_known::{Rfc2822, Rfc3339},
};

const ENDPOINT: &str = "https://webdav.cloud.mail.ru/";
const PROPERTIES: &str = r#"<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:creationdate/><d:getlastmodified/><d:getetag/><d:quota-available-bytes/><d:quota-used-bytes/></d:prop></d:propfind>"#;

pub(crate) static MODULE: crate::provider::CloudModule = crate::provider::CloudModule {
    name: Text::MailName,
    title: Text::MailTitle,
    sign_in: Text::MailSignIn,
    connected: Text::MailAccount,
    connecting: Text::MailConnecting,
    command: Some("mail"),
    directory: "Mail",
    default_letter: 'O',
    password: Some(crate::provider::PasswordLogin {
        settings_url: credentials::MAIL_PASSWORD_URL,
        save: credentials::save_mail,
    }),
    signed_in: || credentials::read_mail().is_ok(),
    session: || {
        let (email, password) = credentials::read_mail()?;
        Ok(Box::new(MailDisk::new(&email, &password)?))
    },
};

pub struct MailDisk {
    client: Client,
    base: Url,
    email: String,
    authorization: HeaderValue,
}

impl MailDisk {
    pub fn new(email: &str, password: &str) -> Result<Self> {
        Self::connect(ENDPOINT, email, password)
    }

    fn connect(base: &str, email: &str, password: &str) -> Result<Self> {
        let email = email.trim().to_lowercase();
        if !email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && !domain.is_empty() && !domain.contains('@')
        }) || email
            .chars()
            .any(|c| c == ':' || c.is_control() || c.is_whitespace())
            || password.is_empty()
        {
            return Err(Text::MailCredentials.into());
        }
        let mut authorization = HeaderValue::from_str(&format!(
            "Basic {}",
            STANDARD.encode(format!("{email}:{password}"))
        ))?;
        authorization.set_sensitive(true);
        Ok(Self {
            client: Client::builder()
                .https_only(!(cfg!(test) && base.starts_with("http://127.0.0.1:")))
                .redirect(redirect::Policy::none())
                .user_agent(concat!("YadClient/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(25))
                .build()?,
            base: Url::parse(base)?,
            email,
            authorization,
        })
    }

    fn url(&self, path: &str) -> Result<Url> {
        let relative = path.strip_prefix(ROOT).ok_or("Invalid cloud path")?;
        let mut url = self.base.clone();
        if !relative.is_empty() {
            let mut segments = url.path_segments_mut().map_err(|_| "Invalid WebDAV base")?;
            segments.pop_if_empty();
            for name in relative.split('/') {
                if matches!(name, "" | "." | "..") || name.contains('\0') {
                    return Err("Invalid WebDAV path component".into());
                }
                segments.push(name);
            }
        }
        Ok(url)
    }

    fn resource_url(&self, path: &str, collection: bool) -> Result<Url> {
        let mut url = self.url(path)?;
        if collection && path != ROOT {
            url.path_segments_mut().unwrap().push("");
        }
        Ok(url)
    }

    fn request(&self, method: &str, url: Url) -> Result<RequestBuilder> {
        Ok(self
            .client
            .request(Method::from_bytes(method.as_bytes())?, url)
            .header(header::AUTHORIZATION, self.authorization.clone()))
    }

    fn send(request: RequestBuilder) -> Result<Response> {
        Ok(request.send().map_err(|e| e.without_url())?)
    }

    fn expect(response: Response, allowed: &[StatusCode]) -> Result<Response> {
        if allowed.contains(&response.status()) {
            return Ok(response);
        }
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Text::MailAccess.into()),
            status => Err(format!("Mail.ru WebDAV returned HTTP {status}").into()),
        }
    }

    fn find(&self, path: &str, depth: u8) -> Result<Option<Vec<Properties>>> {
        let mut url = self.resource_url(path, depth == 1)?;
        let propfind = |url: &Url| -> Result<_> {
            Self::send(
                self.request("PROPFIND", url.clone())?
                    .header("Depth", depth.to_string())
                    .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(PROPERTIES),
            )
        };
        let mut response = propfind(&url)?;
        // Некоторые серверы возвращают канонический адрес коллекции с завершающей чертой.
        if response.status().is_redirection() && !url.path().ends_with('/') {
            let mut collection = url.clone();
            collection.path_segments_mut().unwrap().push("");
            if response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .as_ref()
                == Some(&collection)
            {
                url = collection;
                response = propfind(&url)?;
            }
        }
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = Self::expect(response, &[StatusCode::MULTI_STATUS])?;
        let mut xml = String::new();
        const LIMIT: u64 = 64 * 1024 * 1024;
        response.take(LIMIT + 1).read_to_string(&mut xml)?;
        if xml.len() as u64 > LIMIT {
            return Err("WebDAV directory listing exceeds 64 MiB".into());
        }
        Ok(Some(properties::parse(&xml, &url)?))
    }

    fn stat(&self, path: &str) -> Result<Option<Properties>> {
        let Some(mut rows) = self.find(path, 0)? else {
            return Ok(None);
        };
        if rows.len() != 1 || rows[0].resource.path != path {
            return Err("WebDAV returned metadata for a different path".into());
        }
        Ok(rows.pop())
    }

    fn root(&self) -> Result<Properties> {
        self.stat(ROOT)?
            .filter(|p| p.resource.kind == Kind::Dir)
            .ok_or_else(|| "Missing WebDAV root".into())
    }

    fn condition(request: RequestBuilder, version: &str) -> Result<RequestBuilder> {
        if strong_tag(version) {
            return Ok(request.header(header::IF_MATCH, version));
        }
        if !version.is_empty() {
            let date = OffsetDateTime::parse(version, &Rfc3339)?
                .to_offset(time::UtcOffset::UTC)
                .format(&Rfc2822)?;
            return Ok(request.header(header::IF_UNMODIFIED_SINCE, date.replace("+0000", "GMT")));
        }
        Ok(request)
    }

    fn matches(&self, entry: &Resource, length: u64, digest: &str) -> Result<bool> {
        if entry.kind != Kind::File || entry.length()? as u64 != length {
            return Ok(false);
        }
        if length == 0 {
            return Ok(true);
        }
        let size = entry.length()?;
        let response = self.open_range(&entry.identity(), size, 0, size)?;
        Ok(journal::copy_digest(response, io::sink())? == digest)
    }
}

impl CloudStorage for MailDisk {
    fn provider(&self) -> crate::Provider {
        crate::Provider::Mail
    }
    fn user(&self) -> Result<User> {
        self.root()?;
        Ok(User::named(
            credentials::sha256_base64url(&self.email)?,
            self.email.clone(),
        ))
    }

    fn space(&self) -> Result<(u64, u64)> {
        let root = self.root()?;
        if let Some(free) = root.available {
            return Ok((free.saturating_add(root.used.unwrap_or(0)), free));
        }
        // Если облако не публикует квоту, используем место для локальной очереди записи.
        let profile = std::env::var_os("LOCALAPPDATA").ok_or("Missing user profile")?;
        let (mut free, mut total) = (0, 0);
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                crate::wide(profile).as_ptr(),
                &mut free,
                &mut total,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok((total, free))
    }

    fn resource(&self, path: &str) -> Result<Option<Resource>> {
        Ok(self.stat(path)?.map(|row| row.resource))
    }

    fn list(&self, parent: &str) -> Result<Vec<Resource>> {
        let rows = self
            .find(parent, 1)?
            .ok_or("WebDAV directory does not exist")?;
        let mut paths = HashSet::new();
        let mut entries = Vec::new();
        for row in rows {
            let r = row.resource;
            if !paths.insert(r.path.clone()) {
                return Err("Duplicate WebDAV directory entry".into());
            }
            if r.path == parent && r.kind == Kind::Dir {
                continue;
            }
            if r.name.is_empty() || r.path != format!("{}/{}", parent.trim_end_matches('/'), r.name)
            {
                return Err("WebDAV returned an entry outside the requested directory".into());
            }
            entries.push(r);
        }
        if !paths.contains(parent) {
            return Err("Missing WebDAV directory in listing".into());
        }
        Ok(entries)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        Self::expect(
            Self::send(self.request("MKCOL", self.resource_url(path, true)?)?)?,
            &[StatusCode::CREATED],
        )?;
        Ok(())
    }

    fn remove(&self, entry: &Resource) -> Result<()> {
        let request = Self::condition(
            self.request(
                "DELETE",
                self.resource_url(&entry.path, entry.kind == Kind::Dir)?,
            )?,
            entry.etag.as_ref().unwrap_or(&entry.modified),
        )?;
        Self::expect(
            Self::send(request)?,
            &[
                StatusCode::OK,
                StatusCode::NO_CONTENT,
                StatusCode::NOT_FOUND,
            ],
        )?;
        Ok(())
    }

    fn rename_entry(&self, from: &Resource, to: &str, replaced: Option<&Resource>) -> Result<()> {
        let dest = self.resource_url(to, from.kind == Kind::Dir)?;
        let mut request = Self::condition(
            self.request(
                "MOVE",
                self.resource_url(&from.path, from.kind == Kind::Dir)?,
            )?,
            from.etag.as_ref().unwrap_or(&from.modified),
        )?
        .header("Destination", dest.as_str())
        .header("Overwrite", if replaced.is_some() { "T" } else { "F" });
        if let Some(other) = replaced {
            let tag = other
                .etag
                .as_deref()
                .filter(|v| strong_tag(v))
                .ok_or("Cannot safely replace a WebDAV file without a strong ETag")?;
            request = request.header("If", format!("<{dest}> ([{tag}])"));
        }
        Self::expect(
            Self::send(request)?,
            &[StatusCode::CREATED, StatusCode::NO_CONTENT],
        )?;
        Ok(())
    }

    fn open_range(&self, id: &Identity, size: i64, start: i64, end: i64) -> Result<ReadStream> {
        if !(0 <= start && start < end && end <= size) {
            return Err("Invalid file range".into());
        }
        let mut url = self.url(&id.path)?;
        // Mail.ru возвращает хеш без кавычек. Сверяем его с ответом на каждый
        // запрос диапазона, чтобы в кэш попали только байты ожидаемой версии.
        let verify_hash = is_mail_content_hash(&id.version);
        for _ in 0..6 {
            let mut request = self
                .client
                .get(url.clone())
                .timeout(Duration::from_secs(600))
                .header(header::RANGE, format!("bytes={start}-{}", end - 1));
            if url.origin() == self.base.origin() {
                request = request.header(header::AUTHORIZATION, self.authorization.clone());
            }
            if !verify_hash {
                request = Self::condition(request, &id.version)?;
            }
            let response = Self::send(request)?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .ok_or("Missing download redirect")?
                    .to_str()?;
                url = url.join(location)?;
                continue;
            }
            let response = Self::expect(response, &[StatusCode::OK, StatusCode::PARTIAL_CONTENT])?;
            let tag = response
                .headers()
                .get(header::ETAG)
                .map(HeaderValue::as_bytes);
            if (verify_hash && tag != Some(id.version.as_bytes()))
                || (strong_tag(&id.version)
                    && tag.is_some_and(|value| value != id.version.as_bytes()))
            {
                return Err("WebDAV file changed during download".into());
            }
            return validate_range(response, size, start, end);
        }
        Err("Too many WebDAV download redirects".into())
    }

    fn publish(&self, op: &Upload, original: &Resource, payload: &Path) -> Result<Resource> {
        let length = payload.metadata()?.len();
        // Повтор после разрыва связи подтверждаем по содержимому. ETag не обязан быть MD5.
        for path in [&op.target, &op.stage] {
            let current = self.resource(path)?;
            let same_base = path == &op.target
                && current.as_ref().is_some_and(|r| {
                    r.kind == Kind::File && r.etag.is_some() && r.etag == original.etag
                });
            if let Some(current) = &current
                && !same_base
                && self.matches(current, length, &op.digest)?
            {
                return Ok(current.clone());
            }
            let fresh =
                original.modified.is_empty() && original.etag.is_none() && original.size == Some(0);
            let request = self.request("PUT", self.url(path)?)?;
            let request = if same_base {
                request.header(header::IF_MATCH, original.etag.as_ref().unwrap())
            } else if current.is_none() && (fresh || path == &op.stage) {
                request.header(header::IF_NONE_MATCH, "*")
            } else {
                continue;
            };
            let response = Self::send(
                request
                    .timeout(Duration::from_secs(600))
                    .body(File::open(payload)?),
            )?;
            if response.status() == StatusCode::PRECONDITION_FAILED {
                continue;
            }
            Self::expect(
                response,
                &[StatusCode::OK, StatusCode::CREATED, StatusCode::NO_CONTENT],
            )?;
            let saved = self
                .resource(path)?
                .ok_or("Uploaded WebDAV file is not visible yet")?;
            if !self.matches(&saved, length, &op.digest)? {
                return Err("Uploaded WebDAV content is not confirmed".into());
            }
            return Ok(saved);
        }
        Err("WebDAV upload conflict; local changes are queued".into())
    }
}
