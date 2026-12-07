use crate::provider::CloudStorage;
use crate::{
    Result, catalog,
    i18n::Language,
    journal::{self, Upload},
    provider::{Kind, Resource},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    pub key: PathBuf,
    pub original: Resource,
    id: String,
    stage: String,
}

impl Pending {
    fn body(&self, spool: &Path) -> PathBuf {
        spool.join(format!("{}.data", self.id))
    }
    fn manifest(&self, spool: &Path) -> PathBuf {
        spool.join(format!("{}.json", self.id))
    }

    pub fn file(&self, spool: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.body(spool))
    }

    pub fn create(
        spool: &Path,
        disk: &dyn CloudStorage,
        key: &Path,
        original: &Resource,
        preserve: bool,
    ) -> Result<Self> {
        fs::create_dir_all(spool)?;
        let parent = original
            .path
            .rsplit_once('/')
            .ok_or("Missing remote parent")?
            .0;
        let entry = Self {
            id: journal::unique_id()?,
            stage: format!(
                "{parent}/{}",
                catalog::conflict_name(key, Language::preferred())?
            ),
            key: key.to_owned(),
            original: original.clone(),
        };
        let mut file = File::create_new(entry.body(spool))?;
        let result = (|| -> Result<()> {
            let size = original.length()?;
            if preserve && size > 0 {
                let mut remote = disk.open_range(&original.identity(), size, 0, size)?;
                let digest = journal::copy_digest(&mut remote, &mut file)?;
                if file.metadata()?.len() != size as u64
                    || original.md5.as_ref().is_some_and(|md5| *md5 != digest)
                {
                    return Err("Downloaded content did not match the remote version".into());
                }
            }
            file.sync_all()?;
            let meta = entry.manifest(spool);
            let temp = meta.with_extension("new");
            let output = File::create_new(&temp)?;
            serde_json::to_writer(&output, &entry)?;
            output.sync_all()?;
            drop(output);
            journal::rename(&temp, &meta, false)
        })();
        if let Err(error) = result {
            drop(file);
            let _ = fs::remove_file(entry.body(spool));
            return Err(error);
        }
        Ok(entry)
    }

    pub fn load(spool: &Path) -> Result<Vec<Self>> {
        let mut entries = Vec::new();
        if !spool.try_exists()? {
            return Ok(entries);
        }
        for item in fs::read_dir(spool)? {
            let path = item?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let entry: Self = serde_json::from_reader(File::open(&path)?)?;
            if entry.id.len() != 32
                || !entry.id.bytes().all(|c| c.is_ascii_hexdigit())
                || entry.manifest(spool) != path
                || entry.original.kind != Kind::File
                || entry.key.as_os_str().is_empty()
                || entry
                    .key
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err("Invalid pending upload record".into());
            }
            entry.file(spool)?;
            entries.push(entry);
        }
        Ok(entries)
    }

    pub fn publish(&self, spool: &Path, disk: &dyn CloudStorage) -> Result<Resource> {
        let input = self.file(spool)?;
        input.sync_all()?;
        let digest = journal::copy_digest(input, io::sink())?;
        let op = Upload {
            key: self.key.clone(),
            target: self.original.path.clone(),
            base: self.original.md5.clone(),
            stage: self.stage.clone(),
            file_id: 0,
            digest,
        };
        disk.publish(&op, &self.original, &self.body(spool))
    }

    pub fn retire(&self, spool: &Path) -> Result<()> {
        fs::remove_file(self.manifest(spool))?;
        if let Err(error) = fs::remove_file(self.body(spool)) {
            eprintln!("Cannot remove acknowledged transfer data: {error}");
        }
        Ok(())
    }
}
