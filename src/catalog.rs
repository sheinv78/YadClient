use crate::cloud::{self, LocalEntry};
use crate::disk::{Disk, Kind, ROOT, Resource};
use crate::i18n::{Language, Text};
use crate::journal::{self, Journal, Record, Upload};
use crate::{Result, names};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Seek};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

struct Local {
    file_id: u64,
    modified: u64,
    size: u64,
    dir: bool,
    placeholder: Option<LocalEntry>,
    cache_request: Option<cloud::CacheRequest>,
}

impl Local {
    fn inspect(path: &Path) -> Result<Option<Self>> {
        let file = cloud::open_entry(path)?;
        let metadata = file.metadata()?;
        let placeholder = cloud::read_entry(&file)?;
        if placeholder.is_none() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            file_id: cloud::file_info(&file)?.0,
            modified: metadata.last_write_time(),
            size: metadata.file_size(),
            dir: metadata.is_dir(),
            placeholder,
            cache_request: cloud::CacheRequest::from_attributes(metadata.file_attributes()),
        }))
    }

    fn clean(&self, base: Option<&Record>) -> bool {
        self.placeholder.as_ref().is_some_and(|p| p.in_sync)
            && base.is_some_and(|b| {
                b.file_id == self.file_id
                    && b.dir == self.dir
                    && (self.dir || (b.modified == self.modified && b.size == self.size))
            })
    }

    fn record(&self, resource: &Resource) -> Record {
        Record {
            identity: resource.identity(),
            md5: resource.md5.clone(),
            file_id: self.file_id,
            modified: self.modified,
            size: self.size,
            dir: self.dir,
        }
    }
}

struct LocalTree {
    entries: BTreeMap<PathBuf, Local>,
    links: Vec<PathBuf>,
}

impl LocalTree {
    fn scan(root: &Path) -> Result<Self> {
        let mut tree = Self {
            entries: BTreeMap::new(),
            links: Vec::new(),
        };
        let mut folders = vec![PathBuf::new()];
        while let Some(dir) = folders.pop() {
            for entry in fs::read_dir(root.join(&dir))? {
                let key = dir.join(entry?.file_name());
                match Local::inspect(&root.join(&key)) {
                    Ok(Some(local)) => {
                        if local.dir {
                            folders.push(key.clone());
                        }
                        tree.entries.insert(key, local);
                    }
                    Ok(None) => tree.links.push(key),
                    Err(error) => {
                        eprintln!("Deferring inaccessible entry {}: {error}", key.display());
                        tree.links.push(key);
                    }
                }
            }
        }
        Ok(tree)
    }
    fn blocked(&self, key: &Path) -> bool {
        self.links.iter().any(|link| key.starts_with(link))
    }
}

type RemoteTree = BTreeMap<PathBuf, Resource>;

pub struct Sync {
    root: PathBuf,
    journal: Journal,
}

fn join_remote(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}
fn parent_of(key: &Path) -> &Path {
    key.parent().unwrap_or(Path::new(""))
}

fn conflict_name(key: &Path, language: Language) -> Result<String> {
    let stem = key.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = key
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut name: String = stem.chars().take(65).collect();
    name.push_str(&format!(
        " ({} {})",
        language.text(Text::Conflict),
        &journal::unique_id()?[..16]
    ));
    name.extend(ext.chars().take(40));
    Ok(name)
}

impl Sync {
    pub fn open(root: &Path, state_dir: PathBuf, account: &str) -> Result<Self> {
        Ok(Self {
            root: root.into(),
            journal: Journal::open(state_dir, account)?,
        })
    }

    fn destination(&self, key: &Path) -> Result<String> {
        if key.as_os_str().is_empty() {
            return Ok(ROOT.into());
        }
        if let Some(record) = self.journal.base(key) {
            return Ok(record.identity.path.clone());
        }
        let name = key
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Unsupported local file name")?;
        Ok(join_remote(&self.destination(parent_of(key))?, name))
    }

    pub fn local_status(&self) -> Result<(usize, Option<PathBuf>, usize)> {
        let local = LocalTree::scan(&self.root)?;
        let changed = local
            .entries
            .iter()
            .filter(|(key, item)| !item.clean(self.journal.files().get(*key)))
            .count();
        let missing = self
            .journal
            .files()
            .keys()
            .filter(|key| !local.blocked(key) && !local.entries.contains_key(*key))
            .count();
        Ok((
            changed + missing,
            self.journal.upload().map(|u| u.key),
            local.links.len(),
        ))
    }

    fn remote_tree(&self, disk: &Disk, stopped: &impl Fn() -> bool) -> Result<RemoteTree> {
        let preferred: HashMap<_, _> = self
            .journal
            .detached()
            .iter()
            .chain(self.journal.files())
            .map(|(key, base)| (base.identity.path.as_str(), key))
            .collect();
        let mut result = BTreeMap::new();
        let mut folders = vec![(PathBuf::new(), ROOT.to_owned())];
        while let Some((parent, path)) = folders.pop() {
            if stopped() {
                return Err("Sync interrupted".into());
            }
            let mut children = names::named_resources(disk.list(&path)?);
            children.sort_by(|a, b| {
                let rank = |r: &Resource| !preferred.contains_key(r.path.as_str());
                rank(&a.1)
                    .cmp(&rank(&b.1))
                    .then_with(|| a.1.name.cmp(&b.1.name))
            });
            let mut used = BTreeSet::new();
            for (name, entry) in children {
                let wanted = preferred
                    .get(entry.path.as_str())
                    .filter(|p| parent_of(p) == parent)
                    .and_then(|p| p.file_name()?.to_str())
                    .unwrap_or(&name);
                let mut candidate = wanted.to_owned();
                let mut index = 1;
                while !used.insert(candidate.to_uppercase()) {
                    candidate = names::unique_name(wanted, &format!("~{index}"));
                    index += 1;
                }
                let key = parent.join(candidate);
                if entry.kind == Kind::Dir {
                    folders.push((key.clone(), entry.path.clone()));
                }
                if result.insert(key, entry).is_some() {
                    return Err("Cloud names map to the same local path".into());
                }
            }
        }
        Ok(result)
    }

    fn remember(&mut self, key: &Path, resource: &Resource) -> Result<()> {
        let local =
            Local::inspect(&self.root.join(key))?.ok_or("Unsupported local reparse point")?;
        self.journal
            .files_mut()
            .insert(key.into(), local.record(resource));
        Ok(())
    }

    fn forget_tree(&mut self, key: &Path) {
        self.journal.files_mut().retain(|p, _| !p.starts_with(key));
    }

    fn project(&mut self, key: &Path, resource: &Resource) -> Result<()> {
        let name = key
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Invalid projected name")?;
        cloud::create(&self.root.join(parent_of(key)), name, resource)?;
        self.remember(key, resource)
    }

    fn save_file(&mut self, disk: &Disk, key: &Path, remote: Option<&Resource>) -> Result<bool> {
        let path = self.root.join(key);
        let mut file = cloud::stable_file(&path, false)?;
        let digest = journal::copy_digest(&mut file, io::sink())?;
        if let Some(remote) = remote.filter(|r| r.md5.as_deref() == Some(&digest)) {
            cloud::acknowledge(&file, remote)?;
            drop(file);
            self.remember(key, remote)?;
            return Ok(false);
        }
        if let Some(remote) = remote
            && !self.journal.files().contains_key(key)
            && let Some(base) = self.journal.detached().get(key)
            && base.identity.path == remote.path
            && base.md5.as_deref() == Some(&digest)
        {
            // Скачанная копия не менялась. Сначала подтверждаем проверенные байты,
            // затем Windows проверяет состояние файла под эксклюзивной блокировкой.
            cloud::acknowledge_identity(&file, &base.identity)?;
            drop(file);
            cloud::update(&path, &base.identity, remote)?;
            self.remember(key, remote)?;
            return Ok(false);
        }
        let target = self.destination(key)?;
        let parent = target.rsplit_once('/').ok_or("Invalid remote path")?.0;
        let pending = Upload {
            key: key.into(),
            target: target.clone(),
            stage: join_remote(parent, &conflict_name(key, Language::preferred())?),
            digest,
            file_id: cloud::file_info(&file)?.0,
            base: self.journal.base(key).and_then(|r| r.md5.clone()),
        };
        file.rewind()?;
        let mut payload = File::create(self.journal.payload())?;
        io::copy(&mut file, &mut payload)?;
        payload.sync_all()?;
        drop(payload);
        drop(file);
        self.journal.set_upload(Some(pending));
        self.journal.save()?;
        self.finish_upload(disk)
    }

    fn publish(&self, disk: &Disk, op: &Upload) -> Result<Resource> {
        let target = disk.resource(&op.target)?;
        let staged = disk.resource(&op.stage)?;
        if let Some(staged) = &staged
            && staged.md5.as_deref() != Some(&op.digest)
        {
            return Err("Staging name is occupied by different content".into());
        }
        if let Some(same) = target
            .as_ref()
            .filter(|r| r.md5.as_deref() == Some(&op.digest))
        {
            if staged.is_some() {
                disk.trash(&op.stage, Some(&op.digest))?;
            }
            return Ok(same.clone());
        }
        let staged = match staged {
            Some(r) => r,
            None => {
                disk.upload_new(&op.stage, File::open(self.journal.payload())?)?;
                disk.resource(&op.stage)?
                    .ok_or("Uploaded file is not visible yet")?
            }
        };
        if staged.md5.as_deref() != Some(&op.digest) {
            return Err("Uploaded file checksum is not confirmed".into());
        }
        if let Some(original) = target {
            if op.base.is_none() || original.md5 != op.base {
                return Ok(staged);
            }
            // Проверку MD5 при удалении делает сам сервер. Старое содержимое остаётся в корзине.
            disk.trash(&op.target, op.base.as_deref())?;
        }
        disk.move_new(&op.stage, &op.target)?;
        let saved = disk
            .resource(&op.target)?
            .ok_or("Published file is not visible yet")?;
        if saved.md5.as_deref() != Some(&op.digest) {
            return Err("Published file changed during upload".into());
        }
        Ok(saved)
    }

    fn finish_upload(&mut self, disk: &Disk) -> Result<bool> {
        let Some(op) = self.journal.upload() else {
            return Ok(false);
        };
        let saved = self.publish(disk, &op)?;
        let conflict = saved.path != op.target;
        let key = if conflict {
            parent_of(&op.key).join(&saved.name)
        } else {
            op.key.clone()
        };
        let path = self.root.join(&key);
        if conflict {
            let source = self.root.join(&op.key);
            if !path.try_exists()?
                && source.try_exists()?
                && cloud::location_id(&source)?.0 == op.file_id
            {
                journal::rename(&source, &path, false)?;
            }
            self.journal.files_mut().remove(&op.key);
            eprintln!("Conflict copy: {}", key.display());
        }
        let mut record = Record {
            identity: saved.identity(),
            md5: saved.md5.clone(),
            file_id: op.file_id,
            modified: 0,
            size: saved.length()? as u64,
            dir: false,
        };
        if path.try_exists()? && Local::inspect(&path)?.is_some_and(|l| !l.dir) {
            let mut local = cloud::stable_file(&path, false)?;
            if journal::copy_digest(&mut local, io::sink())? == op.digest {
                cloud::acknowledge(&local, &saved)?;
                drop(local);
                record = Local::inspect(&path)?
                    .ok_or("File disappeared")?
                    .record(&saved);
            }
        }
        if !conflict || path.try_exists()? {
            self.journal.files_mut().insert(key, record);
        }
        self.journal.set_upload(None);
        self.journal.save()?;
        match fs::remove_file(self.journal.payload()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("Cannot remove acknowledged upload cache: {error}"),
        }
        Ok(conflict)
    }

    fn ensure_parents(&self, disk: &Disk, key: &Path) -> Result<()> {
        let mut missing = Vec::new();
        for parent in parent_of(key).ancestors() {
            if parent.as_os_str().is_empty() {
                break;
            }
            let path = self.destination(parent)?;
            if let Some(resource) = disk.resource(&path)? {
                if resource.kind != Kind::Dir {
                    return Err("The remote parent is a file".into());
                }
                break;
            }
            missing.push(path);
        }
        for path in missing.iter().rev() {
            disk.mkdir(path)?;
        }
        Ok(())
    }

    fn move_local_changes(
        &mut self,
        disk: &Disk,
        local: &LocalTree,
        remote: &RemoteTree,
    ) -> Result<bool> {
        let by_id: HashMap<_, _> = self
            .journal
            .files()
            .iter()
            .map(|(key, r)| (r.file_id, key.clone()))
            .collect();
        for (new, entry) in &local.entries {
            let Some(old) = by_id.get(&entry.file_id).filter(|old| *old != new) else {
                continue;
            };
            if local.blocked(old) || local.blocked(new) {
                continue;
            }
            if local
                .entries
                .get(old)
                .is_some_and(|l| l.file_id == entry.file_id)
            {
                continue;
            }
            let previous = self.journal.files()[old].clone();
            let new_path = join_remote(
                &self.destination(parent_of(new))?,
                new.file_name()
                    .and_then(|s| s.to_str())
                    .ok_or("Invalid move destination")?,
            );
            let destination = disk.resource(&new_path)?;
            if let Some(source) = remote.get(old) {
                if destination.is_some() {
                    // При занятом назначении оставляем обе облачные версии и отдельно сохраняем локальную.
                    let copy = parent_of(new).join(conflict_name(new, Language::preferred())?);
                    self.forget_tree(new);
                    self.journal.save()?;
                    journal::rename(&self.root.join(new), &self.root.join(copy), false)?;
                    return Ok(true);
                }
                self.ensure_parents(disk, new)?;
                disk.move_new(&source.path, &new_path)?;
            } else if destination.is_none() {
                // Удалённый на другом устройстве источник обрабатывается обычной сверкой.
                self.forget_tree(old);
                self.journal.save()?;
                return Ok(true);
            } else if !previous.dir
                && destination
                    .as_ref()
                    .map(Resource::identity)
                    .is_none_or(|id| id.version != previous.identity.version)
            {
                self.forget_tree(old);
                self.journal.save()?;
                return Ok(true);
            }
            let branch: Vec<_> = self
                .journal
                .files()
                .iter()
                .filter(|(k, _)| k.starts_with(old))
                .map(|(k, b)| (k.clone(), b.clone()))
                .collect();
            for (key, mut record) in branch {
                self.journal.files_mut().remove(&key);
                let next_key = new.join(key.strip_prefix(old)?);
                let suffix = record
                    .identity
                    .path
                    .strip_prefix(&previous.identity.path)
                    .ok_or("Invalid moved subtree")?;
                record.identity.path = format!("{new_path}{suffix}");
                self.journal.files_mut().insert(next_key, record);
            }
            self.journal.save()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn deletions(
        &mut self,
        disk: &Disk,
        local: &mut LocalTree,
        remote: &mut RemoteTree,
    ) -> Result<()> {
        // Сначала обрабатываем детей. Новые облачные файлы удерживают родительский каталог.
        let keys: Vec<_> = self.journal.files().keys().rev().cloned().collect();
        for key in keys {
            if local.blocked(&key) {
                continue;
            }
            let base = self.journal.files()[&key].clone();
            let local_item = local.entries.get(&key);
            let remote_item = remote.get(&key);
            match (local_item, remote_item) {
                (None, Some(item)) => {
                    if self.root.join(&key).try_exists()? {
                        continue;
                    }
                    let same = if base.dir && item.kind == Kind::Dir {
                        disk.list(&item.path)?.is_empty()
                    } else {
                        !base.dir && base.md5.is_some() && base.md5 == item.md5
                    };
                    if same {
                        disk.trash(&item.path, base.md5.as_deref())?;
                        remote.remove(&key);
                    }
                    self.journal.files_mut().remove(&key);
                }
                (Some(item), None) if item.clean(Some(&base)) => {
                    if item.dir
                        && fs::read_dir(self.root.join(&key))?
                            .next()
                            .transpose()?
                            .is_some()
                    {
                        continue;
                    }
                    if let Some(ph) = &item.placeholder {
                        cloud::remove(&self.root.join(&key), &ph.identity)?;
                    }
                    local.entries.remove(&key);
                    self.journal.files_mut().remove(&key);
                }
                (None, None) => {
                    self.journal.files_mut().remove(&key);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn sync_entry(
        &mut self,
        disk: &Disk,
        key: &Path,
        local: Option<&Local>,
        remote: Option<&Resource>,
    ) -> Result<bool> {
        let path = self.root.join(key);
        let Some(local) = local else {
            if let Some(resource) = remote {
                self.project(key, resource)?;
            }
            return Ok(false);
        };
        if let Some(changed) = remote.filter(|r| (r.kind == Kind::Dir) != local.dir) {
            if local.clean(self.journal.files().get(key))
                && let Some(ph) = &local.placeholder
                && (!local.dir || fs::read_dir(&path)?.next().transpose()?.is_none())
            {
                cloud::remove(&path, &ph.identity)?;
                self.forget_tree(key);
                self.project(key, changed)?;
                return Ok(true);
            }
            let copy = parent_of(key).join(conflict_name(key, Language::preferred())?);
            self.forget_tree(key);
            self.journal.save()?;
            journal::rename(&path, &self.root.join(copy), false)?;
            return Ok(true);
        }
        let base = self.journal.files().get(key);
        if let Some(resource) = remote {
            let identity = resource.identity();
            if let Some(ph) = &local.placeholder
                && (local.clean(base)
                    || (base.is_none() && ph.in_sync && ph.identity.path == resource.path))
            {
                if ph.identity != identity {
                    if local.dir || ph.identity.version == identity.version {
                        cloud::retag(&path, resource)?;
                    } else {
                        cloud::update(&path, &ph.identity, resource)?;
                    }
                }
                if ph.identity != identity || base.is_none() {
                    self.remember(key, resource)?;
                }
                if let Some(request) = local.cache_request {
                    request.apply(&path, &identity)?;
                }
                return Ok(false);
            }
            if local.dir {
                cloud::retag(&path, resource)?;
                self.remember(key, resource)?;
                return Ok(false);
            }
        } else if local.dir {
            let target = self.destination(key)?;
            disk.mkdir(&target)?;
            let resource = disk
                .resource(&target)?
                .ok_or("New folder is not visible yet")?;
            cloud::retag(&path, &resource)?;
            self.remember(key, &resource)?;
            return Ok(false);
        }
        self.save_file(disk, key, remote)
    }

    #[cfg(test)]
    pub fn cycle(&mut self, disk: &Disk) -> Result<bool> {
        self.cycle_until(disk, || false)
    }

    pub fn cycle_until(&mut self, disk: &Disk, stopped: impl Fn() -> bool) -> Result<bool> {
        self.journal.save()?;
        self.finish_upload(disk)?;
        let mut remote = self.remote_tree(disk, &stopped)?;
        let mut local = LocalTree::scan(&self.root)?;
        if self.move_local_changes(disk, &local, &remote)? {
            return Ok(true);
        }
        self.deletions(disk, &mut local, &mut remote)?;
        let keys: BTreeSet<_> = remote.keys().chain(local.entries.keys()).cloned().collect();
        let mut failure = None;
        for key in keys {
            if stopped() {
                break;
            }
            if local.blocked(&key) {
                continue;
            }
            match self.sync_entry(disk, &key, local.entries.get(&key), remote.get(&key)) {
                Ok(true) => {
                    self.journal.save()?;
                    return Ok(true);
                }
                Ok(false) => {}
                Err(error) if self.journal.upload().is_some() => return Err(error),
                Err(error) => {
                    eprintln!("Deferring {}: {error}", key.display());
                    local.links.push(key);
                    failure = Some(error);
                }
            }
        }
        if failure.is_none() && !stopped() && local.links.is_empty() {
            self.journal.finish_recovery();
        }
        self.journal.save()?;
        failure.map_or(Ok(false), Err)
    }
}
