use crate::{Provider, Result, i18n::Language, journal};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    Drive,
    #[default]
    Folder,
}

fn empty_path(p: &std::path::Path) -> bool {
    p.as_os_str().is_empty()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PreviousRoot {
    pub path: PathBuf,
    pub account: String,
    pub generation: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DriveLabel {
    pub account: String,
    pub label: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "empty_path")]
    pub folder: PathBuf,
    pub resume: bool,
    #[serde(default)]
    pub language: Option<Language>,
    #[cfg(test)]
    #[serde(default, skip_serializing)]
    pub mode: MountMode,
    #[serde(default)]
    pub letter: char,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PreviousRoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_label: Option<DriveLabel>,
}

impl Settings {
    pub fn load() -> Result<Self> {
        Self::load_for(Provider::Yandex)
    }

    pub fn load_for(provider: Provider) -> Result<Self> {
        match fs::File::open(provider.directory()?.join("desktop.json")) {
            Ok(file) => {
                let mut settings: Self = serde_json::from_reader(io::BufReader::new(file))?;
                if settings.letter == '\0' {
                    settings.letter = provider.module().default_letter;
                }
                Ok(settings)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                folder: PathBuf::new(),
                resume: false,
                language: None,
                #[cfg(test)]
                mode: MountMode::Drive,
                letter: if provider == Provider::Mail {
                    provider.module().default_letter
                } else {
                    crate::drive::preferred()
                },
                previous: None,
                drive_label: None,
            }),
            Err(error) => Err(error.into()),
        }
    }

    pub fn update(provider: Provider, change: impl FnOnce(&mut Self)) -> Result<Self> {
        let directory = provider.directory()?;
        fs::create_dir_all(&directory)?;
        // Окно и консоль могут одновременно менять разные поля одного профиля.
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("desktop.lock"))?;
        lock.lock()?;
        let mut settings = Self::load_for(provider)?;
        change(&mut settings);
        settings.save_in(&directory)?;
        Ok(settings)
    }

    pub fn save_in(&self, directory: &std::path::Path) -> Result<()> {
        let target = directory.join("desktop.json");
        fs::create_dir_all(target.parent().unwrap())?;
        let temporary = target.with_extension("new");
        fs::write(&temporary, serde_json::to_vec(self)?)?;
        journal::rename(&temporary, &target, true)
    }
}
