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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied: Option<Resource>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    preparing_copy: bool,
}

pub(super) enum Published {
    Resource(Resource),
    // The requested directory exists, but an interrupted MKCOL or another
    // client may have created it. Never bind our open handle to that object.
    OccupiedDirectory,
}

impl Pending {
    pub fn local_staging_name(&self) -> PathBuf {
        let stage = self
            .copied
            .as_ref()
            .map_or(self.stage.as_str(), |r| &r.path);
        self.key
            .with_file_name(stage.rsplit('/').next().unwrap_or(stage))
    }

    fn body_id(&self) -> &str {
        self.id.strip_prefix("copy-").unwrap_or(&self.id)
    }

    fn body(&self, spool: &Path) -> PathBuf {
        spool.join(format!("{}.data", self.body_id()))
    }
    fn manifest(&self, spool: &Path) -> PathBuf {
        spool.join(format!("{}.json", self.body_id()))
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
            copied: None,
            preparing_copy: false,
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
            entry.save(spool, false)
        })();
        if let Err(error) = result {
            drop(file);
            let _ = fs::remove_file(entry.body(spool));
            return Err(error);
        }
        Ok(entry)
    }

    fn save(&self, spool: &Path, replace: bool) -> Result<()> {
        let meta = self.manifest(spool);
        let temp = meta.with_extension("new");
        let output = File::create(&temp)?;
        serde_json::to_writer(&output, self)?;
        output.sync_all()?;
        drop(output);
        journal::rename(&temp, &meta, replace)
    }

    // The body and its id stay in place. Recovery sees either complete name.
    pub fn retarget(&mut self, spool: &Path, dest: &Path, leaf: &str) -> Result<()> {
        let (parent, _) = self
            .original
            .path
            .rsplit_once('/')
            .ok_or("Missing remote parent")?;
        let mut next = self.clone();
        next.key = dest.to_owned();
        next.original.path = format!("{parent}/{leaf}");
        next.original.name = leaf.to_owned();
        next.stage = format!(
            "{parent}/{}",
            catalog::conflict_name(dest, Language::preferred())?
        );
        next.save(spool, true)?;
        *self = next;
        Ok(())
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
            if entry.body_id().len() != 32
                || !entry.body_id().bytes().all(|c| c.is_ascii_hexdigit())
                || entry.id.starts_with("copy-") != entry.copied.is_some()
                || (entry.preparing_copy && entry.copied.is_none())
                || entry.copied.as_ref().is_some_and(|r| {
                    r.kind != Kind::File
                        || r.path == entry.original.path
                        || r.path.rsplit_once('/').map(|p| p.0)
                            != entry.original.path.rsplit_once('/').map(|p| p.0)
                        || r.size.is_none_or(|n| n <= 0)
                        || !r.sha256.as_ref().is_some_and(|s| {
                            s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                })
                || entry.manifest(spool) != path
                || entry.key.as_os_str().is_empty()
                || entry
                    .key
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err("Invalid pending upload record".into());
            }
            let body = entry.file(spool)?;
            if entry.original.kind == Kind::Dir
                && (entry.original.size != Some(0) || body.metadata()?.len() != 0)
            {
                return Err("Invalid pending directory record".into());
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    fn publish_directory(&self, disk: &dyn CloudStorage) -> Result<Published> {
        let target = &self.original.path;
        if let Err(error) = disk.mkdir(target) {
            match disk.resource(target)? {
                None => return Err(error),
                Some(item) if item.path != *target => return Err(error),
                Some(item) if item.kind == Kind::Dir => return Ok(Published::OccupiedDirectory),
                Some(_) => {
                    // A file won the create race. Preserve it and the user's
                    // empty directory using the conflict name in the journal.
                    if let Err(error) = disk.mkdir(&self.stage)
                        && !disk
                            .resource(&self.stage)?
                            .is_some_and(|r| r.kind == Kind::Dir && r.path == self.stage)
                    {
                        return Err(error);
                    }
                    return Ok(Published::OccupiedDirectory);
                }
            }
        }
        let saved = disk
            .resource(target)?
            .filter(|r| r.kind == Kind::Dir && r.path == *target)
            .ok_or("Created directory has not been confirmed")?;
        Ok(Published::Resource(saved))
    }

    pub(super) fn prepare_copy(
        &mut self,
        spool: &Path,
        disk: &dyn CloudStorage,
        source: &Resource,
    ) -> Result<()> {
        if !disk
            .resource(&source.path)?
            .is_some_and(|r| r.path == source.path && Self::matches_snapshot(&r, source))
        {
            return Err("The copy source changed".into());
        }
        let mut next = self.clone();
        let mut snapshot = source.clone();
        snapshot.name = catalog::conflict_name(&self.key, Language::preferred())?;
        let (parent, _) = self
            .original
            .path
            .rsplit_once('/')
            .ok_or("Missing remote parent")?;
        snapshot.path = format!("{parent}/{}", snapshot.name);
        // Старые версии должны остановить восстановление, пока данные находятся в облачном временном файле.
        next.id = format!("copy-{}", self.id);
        next.copied = Some(snapshot.clone());
        next.preparing_copy = true;
        next.save(spool, true)?;
        let result = (|| -> Result<()> {
            disk.copy_new(source, &snapshot.path)?;
            let saved = disk
                .resource(&snapshot.path)?
                .filter(|r| Self::matches_snapshot(r, &snapshot) && r.path == snapshot.path)
                .ok_or("Staged copy does not match the source version")?;
            next.copied = Some(saved);
            next.preparing_copy = false;
            next.save(spool, true)
        })();
        if let Err(error) = result {
            self.save(spool, true)?;
            return Err(error);
        }
        *self = next;
        Ok(())
    }

    fn matches_snapshot(r: &Resource, snapshot: &Resource) -> bool {
        r.kind == Kind::File
            && r.size == snapshot.size
            && r.sha256.is_some()
            && r.sha256 == snapshot.sha256
    }

    pub fn recover_copy(&mut self, spool: &Path, disk: &dyn CloudStorage) -> Result<()> {
        if self.preparing_copy {
            let expected = self.copied.as_ref().ok_or("Missing copy intent")?;
            self.copied = disk
                .resource(&expected.path)?
                .filter(|r| r.path == expected.path && Self::matches_snapshot(r, expected));
            if self.copied.is_none() {
                self.id = self.body_id().to_owned();
            }
            self.preparing_copy = false;
            self.save(spool, true)?;
        }
        Ok(())
    }

    fn publish_copy(&self, disk: &dyn CloudStorage, snapshot: &Resource) -> Result<Resource> {
        let target = &self.original.path;
        let staged = disk.resource(&snapshot.path)?;
        if let Some(staged) = staged {
            if staged.path != snapshot.path || !Self::matches_snapshot(&staged, snapshot) {
                return Err("Staged copy was changed".into());
            }
            if disk.resource(target)?.is_some() {
                return Ok(staged);
            }
            disk.rename_entry(&staged, target, None)?;
        }
        disk.resource(target)?
            .filter(|r| r.path == *target && Self::matches_snapshot(r, snapshot))
            .ok_or_else(|| "Published copy has not been confirmed".into())
    }

    pub fn publish(&self, spool: &Path, disk: &dyn CloudStorage) -> Result<Published> {
        if let Some(snapshot) = &self.copied {
            return self.publish_copy(disk, snapshot).map(Published::Resource);
        }
        if self.original.kind == Kind::Dir {
            return self.publish_directory(disk);
        }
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
            .map(Published::Resource)
    }

    pub fn retire(&self, spool: &Path) -> Result<()> {
        fs::remove_file(self.manifest(spool))?;
        if let Err(error) = fs::remove_file(self.body(spool)) {
            eprintln!("Cannot remove acknowledged transfer data: {error}");
        }
        Ok(())
    }
}
