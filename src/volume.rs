mod cache;
mod handler;
mod library;
mod listings;
mod native;
mod spool;
#[cfg(test)]
mod tests;

use crate::{
    Result,
    disk::{self, Disk, Kind, Resource},
    names,
    runtime::Progress,
};
type OperationResult<T> = std::result::Result<T, i32>;
use spool::Pending;
use std::{
    collections::HashMap,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use widestring::{U16CStr, U16CString};
use windows_sys::Win32::Foundation::*;

type Node = Arc<Mutex<Entry>>;
type Table = HashMap<String, Node>;
const DIRECTORY_REFRESH: Duration = Duration::from_secs(5);
const MAX_DIRECTORY_AGE: Duration = Duration::from_secs(60);
const SPACE_TTL: Duration = Duration::from_secs(30);

struct Entry {
    key: PathBuf,
    resource: Resource,
    id: u64,
    handles: usize,
    pending: Option<Pending>,
    deleted: bool,
    restored: bool,
}

fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn key(path: &Path) -> String {
    path.to_string_lossy().to_uppercase()
}

fn path(name: &U16CStr) -> OperationResult<PathBuf> {
    let name = name.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
    let mut result = PathBuf::new();
    for part in name.trim_start_matches('\\').split('\\') {
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." || part.contains(['/', ':']) {
            return Err(STATUS_OBJECT_NAME_INVALID);
        }
        result.push(part);
    }
    Ok(result)
}

fn make_resource(path: String, kind: Kind) -> Resource {
    Resource {
        name: path.rsplit('/').next().unwrap_or("").into(),
        path,
        kind,
        size: Some(0),
        created: String::new(),
        modified: String::new(),
        revision: None,
        md5: None,
    }
}

fn status(error: crate::Error) -> i32 {
    if let Some(os) = error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
    {
        return native::os_status(os as u32);
    }
    eprintln!("Disk operation failed: {error}");
    STATUS_IO_DEVICE_ERROR
}

impl Entry {
    fn new(key: PathBuf, resource: Resource) -> Self {
        Self {
            id: hash(&resource.path),
            key,
            resource,
            handles: 0,
            pending: None,
            deleted: false,
            restored: false,
        }
    }
    fn remote_audio(&self) -> bool {
        self.pending.is_none()
            && (self
                .resource
                .md5
                .as_ref()
                .is_some_and(|md5| !md5.is_empty())
                || self.resource.revision.is_some())
            && !self.is_dir()
            && self
                .key
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
    }

    fn is_dir(&self) -> bool {
        self.resource.kind == Kind::Dir
    }

    fn verify_restored(&mut self, disk: &Disk) -> OperationResult<()> {
        if self.restored {
            let original = &self.resource;
            let current = disk.resource(&original.path).map_err(status)?;
            if !current.is_some_and(|item| {
                item.kind == original.kind
                    && item.path == original.path
                    && item.created == original.created
                    && (self.is_dir()
                        || (item.identity() == original.identity() && item.size == original.size))
            }) {
                return Err(STATUS_FILE_INVALID);
            }
            self.restored = false;
        }
        Ok(())
    }

    fn stage(&mut self, volume: &Volume, preserve: bool) -> OperationResult<File> {
        if self.pending.is_none() {
            self.pending = Some(
                Pending::create(
                    &volume.spool,
                    &volume.disk,
                    &self.key,
                    &self.resource,
                    preserve,
                )
                .map_err(status)?,
            );
        }
        self.pending
            .as_ref()
            .unwrap()
            .file(&volume.spool)
            .map_err(|e| status(e.into()))
    }
    fn length(&self, spool: &Path) -> Result<u64> {
        match &self.pending {
            Some(p) => Ok(p.file(spool)?.metadata()?.len()),
            None => Ok(self.resource.length()? as u64),
        }
    }
    fn publish(&mut self, volume: &Volume) -> Result<bool> {
        let Some(pending) = &self.pending else {
            return Ok(false);
        };
        let saved = pending.publish(&volume.spool, &volume.disk)?;
        pending.retire(&volume.spool)?;
        self.pending = None;
        if saved.path != self.resource.path {
            // Облачная версия изменилась. После перечитывания каталога видны обе копии.
            self.deleted = true;
        } else {
            self.resource = saved;
            self.restored = false;
        }
        Ok(true)
    }
}

struct Namespace {
    nodes: Table,
    listed: HashMap<String, Listing>,
    loading: HashMap<String, Arc<()>>,
    failures: HashMap<String, (Instant, i32)>,
    snapshots: listings::Listings,
}

impl Namespace {
    fn lookup(&self, path: &Path) -> OperationResult<Node> {
        self.nodes
            .get(&key(path))
            .filter(|n| !n.lock().unwrap().deleted)
            .cloned()
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND)
    }

    fn cached(&mut self, index: &str, browsing: bool) -> bool {
        self.listed.get_mut(index).is_some_and(|listing| {
            let age = listing.checked.elapsed();
            listing.refresh_requested |= age >= DIRECTORY_REFRESH;
            browsing || (!listing.restored && age < MAX_DIRECTORY_AGE)
        })
    }

    fn invalidate(&mut self, index: &str) {
        self.listed.remove(index);
        self.loading.remove(index);
        self.failures.remove(index);
        self.snapshots.invalidate(|cached| cached == index);
    }

    fn invalidate_tree(&mut self, index: &str) {
        let inside = |cached: &str| Path::new(cached).starts_with(index);
        self.listed.retain(|cached, _| !inside(cached));
        self.loading.retain(|cached, _| !inside(cached));
        self.failures.retain(|cached, _| !inside(cached));
        self.snapshots.invalidate(inside);
    }
}

struct Listing {
    checked: Instant,
    refresh_requested: bool,
    restored: bool,
}

pub(crate) struct Volume {
    disk: Disk,
    label: U16CString,
    serial: u32,
    spool: PathBuf,
    reads: cache::ReadCache,
    audio_updates: Mutex<HashMap<PathBuf, Instant>>,
    space: Mutex<Option<(Instant, (u64, u64))>>,
    namespace: Mutex<Namespace>,
    directory_ready: Condvar,
    open_files: Mutex<HashMap<usize, Box<Node>>>,
}

impl Volume {
    pub(crate) fn new(disk: Disk, account: &str, label: &str, storage: &Path) -> Result<Self> {
        let spool = spool_directory(storage, account);
        let snapshots = listings::Listings::load(
            storage
                .join("cache")
                .join(spool.file_name().unwrap())
                .join("listings-v1.json"),
        );
        let mut nodes = Table::new();
        let root = Entry::new(
            PathBuf::new(),
            make_resource(disk::ROOT.to_owned(), Kind::Dir),
        );
        nodes.insert(String::new(), Arc::new(Mutex::new(root)));
        for pending in Pending::load(&spool)? {
            let mut entry = Entry::new(pending.key.clone(), pending.original.clone());
            entry.pending = Some(pending);
            if nodes
                .insert(key(&entry.key), Arc::new(Mutex::new(entry)))
                .is_some()
            {
                return Err("Duplicate pending upload record".into());
            }
        }
        Ok(Self {
            disk,
            spool,
            reads: cache::ReadCache::new(storage),
            audio_updates: Mutex::default(),
            space: Mutex::new(None),
            serial: hash(account) as u32,
            label: U16CString::from_str(label)?,
            open_files: Mutex::new(HashMap::new()),
            directory_ready: Condvar::new(),
            namespace: Mutex::new(Namespace {
                nodes,
                listed: HashMap::new(),
                loading: HashMap::new(),
                failures: HashMap::new(),
                snapshots,
            }),
        })
    }

    fn lookup(&self, path: &Path) -> OperationResult<Node> {
        self.parent_directory(path, true)?.lookup(path)
    }

    fn parent_directory(
        &self,
        path: &Path,
        browsing: bool,
    ) -> OperationResult<MutexGuard<'_, Namespace>> {
        match path.parent() {
            Some(parent) => self.directory(parent, browsing),
            None => Ok(self.namespace.lock().unwrap()),
        }
    }

    fn directory(&self, path: &Path, browsing: bool) -> OperationResult<MutexGuard<'_, Namespace>> {
        let index = key(path);
        loop {
            let mut ns = self.namespace.lock().unwrap();
            if ns.cached(&index, browsing) {
                return Ok(ns);
            }
            drop(ns);
            let mut ns = self.parent_directory(path, browsing)?;
            if ns.cached(&index, browsing) {
                return Ok(ns);
            }
            if let Some((when, status)) = ns.failures.get(&index)
                && when.elapsed() < Duration::from_secs(2)
            {
                return Err(*status);
            }
            if ns.loading.contains_key(&index) {
                drop(self.directory_ready.wait(ns).unwrap());
                continue;
            }
            let node = ns.lookup(path)?;
            let dir = node.lock().unwrap();
            if !dir.is_dir() {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            let (base, remote) = (dir.key.clone(), dir.resource.path.clone());
            drop(dir);
            if browsing && let Some(resources) = ns.snapshots.get(&index, &remote) {
                Self::apply_listing(&mut ns, index, &base, resources, true);
                return Ok(ns);
            }
            let ticket = Arc::new(());
            ns.loading.insert(index.clone(), ticket.clone());
            drop(ns);

            let response = self.disk.list(&remote);
            let mut ns = self.namespace.lock().unwrap();
            self.directory_ready.notify_all();
            // При переименовании или локальном изменении каталога старый ответ уже недействителен.
            if !ns
                .loading
                .get(&index)
                .is_some_and(|active| Arc::ptr_eq(active, &ticket))
            {
                continue;
            }
            ns.loading.remove(&index);
            match response {
                Ok(resources) => {
                    ns.snapshots.remember(&index, &remote, &resources);
                    Self::apply_listing(&mut ns, index, &base, resources, false);
                }
                Err(error) => {
                    let Some(previous) = ns.listed.get_mut(&index) else {
                        let error = status(error);
                        ns.failures.insert(index, (Instant::now(), error));
                        return Err(error);
                    };
                    if previous.restored && !browsing {
                        return Err(status(error));
                    }
                    previous.checked = Instant::now();
                }
            }
            return Ok(ns);
        }
    }

    fn apply_listing(
        ns: &mut Namespace,
        index: String,
        base: &Path,
        resources: Vec<Resource>,
        restored: bool,
    ) -> bool {
        let mut children = std::collections::HashSet::new();
        let mut removed_dirs = Vec::new();
        let mut changed = false;
        for (name, resource) in names::named_resources(resources) {
            let child = base.join(name);
            let k = key(&child);
            children.insert(k.clone());
            let node = ns.nodes.entry(k).or_insert_with(|| {
                changed = true;
                let mut entry = Entry::new(child.clone(), resource.clone());
                entry.restored = restored;
                Arc::new(Mutex::new(entry))
            });
            let mut entry = node.lock().unwrap();
            if entry.pending.is_none()
                && entry.handles == 0
                && (entry.resource != resource || entry.deleted)
            {
                changed = true;
                if entry.is_dir()
                    && (resource.kind != Kind::Dir || entry.resource.created != resource.created)
                {
                    removed_dirs.push(key(&entry.key));
                }
                *entry = Entry::new(child, resource);
                entry.restored = restored;
            } else if !restored && !entry.deleted && entry.resource == resource {
                entry.restored = false;
            }
        }
        ns.nodes.retain(|k, node| {
            if Path::new(k).parent() != Some(Path::new(&index)) || children.contains(k) {
                return true;
            }
            let entry = node.lock().unwrap();
            if entry.is_dir() {
                removed_dirs.push(k.clone());
            }
            let keep = entry.pending.is_some() || entry.handles != 0;
            changed |= !keep;
            keep
        });
        if !removed_dirs.is_empty() {
            let keep = |dir: &str| {
                !removed_dirs
                    .iter()
                    .any(|removed| Path::new(dir).starts_with(removed))
            };
            ns.listed.retain(|dir, _| keep(dir));
            ns.loading.retain(|dir, _| keep(dir));
            ns.failures.retain(|dir, _| keep(dir));
            ns.snapshots.invalidate(|dir| !keep(dir));
        }
        ns.failures.remove(&index);
        ns.listed.insert(
            index,
            Listing {
                checked: Instant::now(),
                refresh_requested: restored,
                restored,
            },
        );
        changed
    }

    fn refresh_requested_directory(&self) -> Option<PathBuf> {
        let request = {
            let mut ns = self.namespace.lock().unwrap();
            let (index, listing) = ns
                .listed
                .iter_mut()
                .find(|(_, listing)| listing.refresh_requested)?;
            listing.refresh_requested = false;
            let (index, checked) = (index.clone(), listing.checked);
            let node = ns.nodes.get(&index)?;
            let dir = node.lock().unwrap();
            (index, checked, dir.key.clone(), dir.resource.path.clone())
        };
        let (index, checked, base, remote) = request;
        // Пока Яндекс отвечает, Проводник может открывать файлы по прежнему снимку.
        let resources = self.disk.list(&remote);
        let mut ns = self.namespace.lock().unwrap();
        if let Some(listing) = ns.listed.get_mut(&index)
            && listing.checked == checked
        {
            if let Ok(resources) = resources {
                ns.snapshots.remember(&index, &remote, &resources);
                if Self::apply_listing(&mut ns, index, &base, resources, false) {
                    return Some(base);
                }
            } else {
                listing.checked = Instant::now();
                listing.refresh_requested = false;
            }
        }
        None
    }

    fn save_listings(&self) {
        let save = self.namespace.lock().unwrap().snapshots.pending_save();
        if let Some(save) = save
            && let Err(error) = save()
        {
            eprintln!("Cannot save directory cache: {error}");
        }
    }

    fn notify_cached_audio(&self, letter: char) {
        use windows_sys::Win32::UI::Shell::{SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify};
        let ready: Vec<_> = self
            .audio_updates
            .lock()
            .unwrap()
            .extract_if(|_, since| {
                // До истечения секундного кэша атрибутов WinFsp оболочка ещё увидит прежнее состояние.
                since.elapsed() >= Duration::from_secs(1)
            })
            .map(|(path, _)| path)
            .collect();
        for path in ready {
            let path = crate::wide(crate::drive::Drive::path(letter).join(path));
            unsafe {
                SHChangeNotify(
                    SHCNE_UPDATEITEM as i32,
                    SHCNF_PATHW,
                    path.as_ptr().cast(),
                    std::ptr::null(),
                )
            };
        }
    }

    fn space(&self) -> Result<(u64, u64)> {
        let mut cached = self.space.lock().unwrap();
        if let Some((checked, space)) = *cached
            && checked.elapsed() < SPACE_TTL
        {
            return Ok(space);
        }
        let space = match self.disk.space() {
            Ok(space) => space,
            Err(error) => cached.as_ref().map(|(_, space)| *space).ok_or(error)?,
        };
        *cached = Some((Instant::now(), space));
        Ok(space)
    }

    fn retry(&self) -> Result<()> {
        let nodes: Vec<_> = self
            .namespace
            .lock()
            .unwrap()
            .nodes
            .values()
            .cloned()
            .collect();
        let mut changed = Vec::new();
        let mut result = Ok(());
        for node in nodes {
            let mut e = node.lock().unwrap();
            if e.handles == 0 && e.pending.is_some() {
                match e.publish(self) {
                    Ok(true) => changed.push(key(e.key.parent().unwrap())),
                    Ok(false) => (),
                    Err(error) => result = Err(error),
                }
            }
        }
        if !changed.is_empty() {
            let mut ns = self.namespace.lock().unwrap();
            for parent in changed {
                ns.invalidate(&parent);
            }
        }
        result
    }
}

fn spool_directory(storage: &Path, account: &str) -> PathBuf {
    let id: String = account
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    storage.join("uploads").join(id)
}

pub(crate) fn pending_count(storage: &Path, account: &str) -> Result<usize> {
    Ok(Pending::load(&spool_directory(storage, account))?.len())
}

impl Volume {
    pub(crate) fn serve(
        &self,
        letter: char,
        mut stop: impl FnMut() -> bool,
        ready: impl FnOnce() -> Result<()>,
        mut report: impl FnMut(Progress),
    ) -> Result<()> {
        if !crate::drive::available(letter) {
            return Err(crate::i18n::Text::DriveOccupied.into());
        }
        let mount = native::Mount::start(self, letter)?;
        let result = (|| -> Result<()> {
            let _appearance = crate::drive::Decoration::new(letter, &self.label.to_string()?)?;
            ready()?;
            let mut last = None;
            let mut last_cache_save = Instant::now();
            let mut warm_root = true;
            loop {
                let state = match self.retry() {
                    Ok(()) => Progress::Current,
                    Err(error) => Progress::Retrying(error.to_string()),
                };
                if last.as_ref() != Some(&state) {
                    report(state.clone());
                    last = Some(state);
                }
                if stop() {
                    break;
                }
                if last_cache_save.elapsed() >= DIRECTORY_REFRESH {
                    self.save_listings();
                    last_cache_save = Instant::now();
                }
                self.notify_cached_audio(letter);
                if std::mem::take(&mut warm_root) {
                    // Диск уже подключён. Первый запрос Проводника может разделить этот ответ.
                    drop(self.directory(Path::new(""), true));
                }
                if let Some(folder) = self.refresh_requested_directory() {
                    use windows_sys::Win32::UI::Shell::{
                        SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify,
                    };
                    let path = crate::wide(crate::drive::Drive::path(letter).join(folder));
                    unsafe {
                        SHChangeNotify(
                            SHCNE_UPDATEDIR as i32,
                            SHCNF_PATHW,
                            path.as_ptr().cast(),
                            std::ptr::null(),
                        )
                    };
                }
            }
            Ok(())
        })();
        drop(mount);
        // Старый драйвер может завершить диспетчер без последнего Close для кэшированного файла.
        for (_, node) in self.open_files.lock().unwrap().drain() {
            node.lock().unwrap().handles -= 1;
        }
        let result = result.and_then(|_| self.retry());
        self.save_listings();
        result
    }
}
