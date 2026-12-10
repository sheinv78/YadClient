use crate::{Result, i18n::Text, journal::Upload};
use std::path::{Path, PathBuf};
pub(crate) mod http;
mod model;
pub(crate) use model::{Identity, Kind, Resource, User};
pub(crate) const ROOT: &str = "disk:/";
pub(crate) type ReadStream = Box<dyn std::io::Read + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Yandex,
    Mail,
}

pub(crate) struct PasswordLogin {
    pub settings_url: &'static str,
    pub save: fn(&str, &str) -> Result<()>,
}

pub(crate) struct CloudModule {
    pub name: Text,
    pub title: Text,
    pub sign_in: Text,
    pub connected: Text,
    pub connecting: Text,
    pub command: Option<&'static str>,
    pub directory: &'static str,
    pub default_letter: char,
    pub password: Option<PasswordLogin>,
    pub session: fn() -> Result<Box<dyn CloudStorage>>,
    pub signed_in: fn() -> bool,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Yandex, Provider::Mail];

    pub fn module(self) -> &'static CloudModule {
        match self {
            Self::Yandex => &crate::disk::MODULE,
            Self::Mail => &crate::mail::MODULE,
        }
    }

    pub fn from_command(command: &std::ffi::OsStr) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.module().command.is_some_and(|name| command == name))
    }

    pub fn directory_in(self, profile: &Path) -> PathBuf {
        let root = profile.join("YadClient");
        if self.module().directory.is_empty() {
            root
        } else {
            root.join(self.module().directory)
        }
    }

    pub fn directory(self) -> Result<PathBuf> {
        let profile = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
        Ok(self.directory_in(Path::new(&profile)))
    }

    pub fn suffix(self) -> String {
        match self.module().directory {
            "" => String::new(),
            directory => format!(".{directory}"),
        }
    }
}

pub(crate) trait CloudStorage: Send + Sync {
    fn provider(&self) -> Provider;
    fn user(&self) -> Result<User>;
    fn space(&self) -> Result<(u64, u64)>;
    fn list(&self, parent: &str) -> Result<Vec<Resource>>;
    fn directory_is_empty(&self, path: &str) -> Result<bool> {
        Ok(self.list(path)?.is_empty())
    }
    fn resource(&self, path: &str) -> Result<Option<Resource>>;
    fn mkdir(&self, path: &str) -> Result<()>;
    fn copy_new(&self, _from: &Resource, _to: &str) -> Result<()> {
        Err("Server-side copy is unavailable".into())
    }
    fn rename_entry(&self, from: &Resource, to: &str, replaced: Option<&Resource>) -> Result<()>;
    fn remove(&self, entry: &Resource) -> Result<()>;
    fn publish(&self, op: &Upload, original: &Resource, payload: &Path) -> Result<Resource>;
    fn open_range(&self, id: &Identity, size: i64, start: i64, end: i64) -> Result<ReadStream>;
    fn open_listed_range(
        &self,
        id: &Identity,
        size: i64,
        start: i64,
        end: i64,
    ) -> Result<ReadStream> {
        self.open_range(id, size, start, end)
    }
}

impl<T: CloudStorage + 'static> From<T> for Box<dyn CloudStorage> {
    fn from(disk: T) -> Self {
        Box::new(disk)
    }
}
