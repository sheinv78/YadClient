use crate::{
    Result,
    i18n::{Language, Text},
    journal,
};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    Drive,
    #[default]
    Folder,
}

fn default_letter() -> char {
    'Y'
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
    pub folder: PathBuf,
    pub resume: bool,
    #[serde(default)]
    pub language: Option<Language>,
    #[serde(default)]
    pub mode: MountMode,
    #[serde(default = "default_letter")]
    pub letter: char,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PreviousRoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_label: Option<DriveLabel>,
}

impl Settings {
    fn file() -> Result<PathBuf> {
        Ok(
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?)
                .join("YadClient")
                .join("desktop.json"),
        )
    }

    pub fn load() -> Result<Self> {
        match fs::File::open(Self::file()?) {
            Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                folder: PathBuf::from(
                    std::env::var_os("USERPROFILE").ok_or("USERPROFILE is missing")?,
                )
                .join(Language::system().text(Text::DefaultFolder)),
                resume: false,
                language: None,
                mode: MountMode::Drive,
                letter: crate::drive::preferred(),
                previous: None,
                drive_label: None,
            }),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_in(Self::file()?.parent().unwrap())
    }

    pub fn save_in(&self, directory: &std::path::Path) -> Result<()> {
        let target = directory.join("desktop.json");
        fs::create_dir_all(target.parent().unwrap())?;
        let temporary = target.with_extension("new");
        fs::write(&temporary, serde_json::to_vec(self)?)?;
        journal::rename(&temporary, &target, true)
    }
}
