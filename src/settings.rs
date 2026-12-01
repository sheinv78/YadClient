use crate::{
    Result,
    i18n::{Language, Text},
    journal,
};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Serialize, Deserialize)]
pub struct Settings {
    pub folder: PathBuf,
    pub resume: bool,
    #[serde(default)]
    pub language: Option<Language>,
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
            }),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self) -> Result<()> {
        let target = Self::file()?;
        fs::create_dir_all(target.parent().unwrap())?;
        let temporary = target.with_extension("new");
        fs::write(&temporary, serde_json::to_vec(self)?)?;
        journal::rename(&temporary, &target, true)
    }
}
