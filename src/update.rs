use crate::{Provider, Result, i18n::Language};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

#[cfg(test)]
mod tests;

const LATEST: &str = "https://api.github.com/repos/sheinv78/YadClient/releases/latest";
const DOWNLOADS: &str = "https://github.com/sheinv78/YadClient/releases/download";
const MAX_SETUP: u64 = 64 * 1024 * 1024;
pub(crate) const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

pub(crate) struct Update {
    pub version: String,
    asset: Asset,
}

fn version(value: &str) -> Result<[u32; 3]> {
    let parts: Vec<_> = value.split('.').collect();
    let mut numbers = [0; 3];
    if parts.len() != 3 {
        return Err("Invalid release version".into());
    }
    for (number, part) in numbers.iter_mut().zip(parts) {
        *number = part.parse()?;
        if number.to_string() != part {
            return Err("Invalid release version".into());
        }
    }
    Ok(numbers)
}

impl Release {
    fn select(self, current: &str, language: Language) -> Result<Option<Update>> {
        if self.draft || self.prerelease {
            return Ok(None);
        }
        let next = self
            .tag_name
            .strip_prefix('v')
            .ok_or("Invalid release tag")?;
        if version(next)? <= version(current)? {
            return Ok(None);
        }
        let suffix = if language == Language::En {
            "-en-US"
        } else {
            ""
        };
        let name = format!("YadClient-{next}-x64{suffix}.exe");
        let asset = self
            .assets
            .into_iter()
            .find(|asset| asset.name == name)
            .ok_or("Missing installer for this language")?;
        let digest = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"));
        if !(1..=MAX_SETUP).contains(&asset.size)
            || !digest.is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("Invalid installer size or SHA-256 digest".into());
        }
        Ok(Some(Update {
            version: next.into(),
            asset,
        }))
    }
}

fn client(timeout: Duration) -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .user_agent(concat!("YadClient/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()?)
}

fn directory() -> Result<PathBuf> {
    Ok(Provider::Yandex.directory()?.join("updates"))
}

pub(crate) fn next_check() -> Duration {
    directory()
        .ok()
        .and_then(|dir| fs::metadata(dir.join("checked")).ok())
        .and_then(|info| info.modified().ok())
        .and_then(|date| date.elapsed().ok())
        .map_or(Duration::ZERO, |age| INTERVAL.saturating_sub(age))
}

pub(crate) fn check(current: &str, language: Language) -> Result<Option<Update>> {
    let response = client(Duration::from_secs(30))?
        .get(LATEST)
        .send()?
        .error_for_status()?;
    let release: Release = serde_json::from_reader(response.take(1024 * 1024))?;
    let selected = release.select(current, language)?;
    if let Ok(dir) = directory() {
        let _ = fs::create_dir_all(&dir).and_then(|_| fs::write(dir.join("checked"), []));
    }
    Ok(selected)
}

pub(crate) struct Installer {
    pub(crate) path: PathBuf,
    // Удерживаем файл от записи и замены до запуска проверенного образа.
    _guard: File,
}

impl Update {
    pub fn download(self) -> Result<Installer> {
        let url = format!("{DOWNLOADS}/v{}/{}", self.version, self.asset.name);
        let response = client(Duration::from_secs(180))?
            .get(url)
            .send()?
            .error_for_status()?;
        self.stage(response, &directory()?)
    }

    fn stage(&self, source: impl Read, directory: &Path) -> Result<Installer> {
        let mut bytes = Vec::new();
        source.take(self.asset.size + 1).read_to_end(&mut bytes)?;
        self.verify(&bytes)?;
        fs::create_dir_all(directory)?;
        let path = directory.join("YadClient-setup.exe");
        {
            let mut file = OpenOptions::new()
                .write(true)
                .share_mode(0)
                .create(true)
                .truncate(true)
                .open(&path)?;
            file.write_all(&bytes)?;
        }
        // Сохраняем интернет-зону для штатной проверки файла оболочкой Windows.
        fs::write(
            directory.join("YadClient-setup.exe:Zone.Identifier"),
            b"[ZoneTransfer]\r\nZoneId=3\r\n",
        )?;
        let mut guard = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        bytes.clear();
        (&mut guard)
            .take(self.asset.size + 1)
            .read_to_end(&mut bytes)?;
        self.verify(&bytes)?;
        Ok(Installer {
            path,
            _guard: guard,
        })
    }

    fn verify(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 != self.asset.size {
            return Err("Incomplete installer download".into());
        }
        let hash = crate::sha256(bytes)?;
        let digest: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        if !self
            .asset
            .digest
            .as_deref()
            .is_some_and(|expected| expected.eq_ignore_ascii_case(&format!("sha256:{digest}")))
        {
            return Err("Installer SHA-256 verification failed".into());
        }
        Ok(())
    }
}
