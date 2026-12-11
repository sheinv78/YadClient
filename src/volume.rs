mod cache;
mod deletion;
mod handler;
mod library;
mod listings;
mod native;
mod spool;
#[cfg(test)]
mod tests;

use crate::{
    Result, names,
    provider::{Kind, ROOT, Resource},
    runtime::Progress,
};
type OperationResult<T> = std::result::Result<T, i32>;
use crate::provider::CloudStorage;
use spool::{Pending, Published};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use widestring::{U16CStr, U16CString};
use windows_sys::Win32::Foundation::*;

type Node = Arc<FileNode>;

struct OpenFile {
    node: Node,
    read_id: u64,
}

impl OpenFile {
    fn new(node: Node) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            node,
            read_id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl std::ops::Deref for OpenFile {
    type Target = Node;
    fn deref(&self) -> &Node {
        &self.node
    }
}

struct FileNode {
    entry: Mutex<Entry>,
    // Serializes changes to the spool body with its upload. Metadata and reads
    // remain accessible while the provider confirms the write.
    contents: Mutex<()>,
}
type Table = std::collections::BTreeMap<String, Node>;
const DIRECTORY_REFRESH: Duration = Duration::from_secs(5);
const MAX_DIRECTORY_AGE: Duration = Duration::from_secs(60);
const SPACE_TTL: Duration = Duration::from_secs(30);
// Explorer closes the new item before it opens the inline name editor.
const NEW_ITEM_NAMING_TIME: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Entry {
    key: PathBuf,
    resource: Resource,
    id: u64,
    handles: usize,
    content_generation: u64,
    pending: Option<Pending>,
    // Present only while this mount knows the initial upload has never been attempted.
    naming_until: Option<Instant>,
    deleted: bool,
    deleting: bool,
    restored: bool,
    committing: bool,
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
        etag: None,
        mail_content_hash: None,
        sha256: None,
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
    fn has_copy(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.copied.is_some())
    }

    fn finish_copy(&mut self, volume: &Volume) -> OperationResult<()> {
        if self.has_copy() {
            self.publish(volume).map_err(status)?;
            if self.deleted {
                return Err(STATUS_FILE_INVALID);
            }
        }
        Ok(())
    }

    fn new(key: PathBuf, resource: Resource) -> Self {
        Self {
            id: hash(&resource.path),
            key,
            resource,
            handles: 0,
            content_generation: 0,
            pending: None,
            naming_until: None,
            deleted: false,
            deleting: false,
            restored: false,
            committing: false,
        }
    }
    fn into_node(self) -> Node {
        Arc::new(FileNode {
            entry: Mutex::new(self),
            contents: Mutex::new(()),
        })
    }
    fn is_dir(&self) -> bool {
        self.resource.kind == Kind::Dir
    }

    fn verify_restored(&mut self, disk: &dyn CloudStorage) -> OperationResult<()> {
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
        self.finish_copy(volume)?;
        if self.pending.is_none() {
            self.pending = Some(
                Pending::create(
                    &volume.spool,
                    volume.disk.as_ref(),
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
            Some(p) => match &p.copied {
                Some(r) => Ok(r.length()? as u64),
                None => Ok(p.file(spool)?.metadata()?.len()),
            },
            None => Ok(self.resource.length()? as u64),
        }
    }
    fn publish(&mut self, volume: &Volume) -> Result<()> {
        self.naming_until = None;
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        let saved = pending.publish(&volume.spool, volume.disk.as_ref())?;
        self.finish_publish(&volume.spool, saved)
    }

    fn finish_publish(&mut self, spool: &Path, saved: Published) -> Result<()> {
        self.pending.as_ref().unwrap().retire(spool)?;
        self.pending = None;
        self.content_generation += 1;
        if let Published::Resource(saved) = saved
            && saved.path == self.resource.path
        {
            self.resource = saved;
            self.restored = false;
        } else {
            self.deleted = true;
        }
        Ok(())
    }
}

struct Namespace {
    deletes: deletion::DeleteQueue,
    nodes: Table,
    deleting: HashSet<String>,
    listed: HashMap<String, Listing>,
    loading: HashMap<String, Arc<()>>,
    failures: HashMap<String, (Instant, i32)>,
    snapshots: listings::Listings,
}

impl Namespace {
    fn ensure_available(&self, index: &str) -> OperationResult<()> {
        if self
            .deleting
            .iter()
            .any(|removed| Path::new(index).starts_with(removed))
        {
            return Err(STATUS_DELETE_PENDING);
        }
        Ok(())
    }

    fn ensure_mutable(&self, index: &str) -> OperationResult<()> {
        self.ensure_available(index)?;
        if self
            .deleting
            .iter()
            .any(|removed| Path::new(removed).starts_with(index))
        {
            return Err(STATUS_DELETE_PENDING);
        }
        Ok(())
    }

    fn check_listing(&self, index: &str, items: &[(String, Resource)]) -> OperationResult<()> {
        self.ensure_available(index)?;
        let parent = Path::new(index);
        for removed in &self.deleting {
            let Some(child) = Path::new(removed)
                .ancestors()
                .find(|p| p.parent() == Some(parent))
            else {
                continue;
            };
            // При совпадении имён без учёта регистра новый список может дать объекту другой путь Windows.
            let child_key = child.to_str().unwrap();
            let node = self.nodes.get(child_key).ok_or(STATUS_DELETE_PENDING)?;
            let entry = node.entry.lock().unwrap();
            let leaf = child.file_name().unwrap().to_str().unwrap();
            let mut found = false;
            for (name, resource) in items {
                let same_name = name.to_uppercase() == leaf;
                let same_resource = resource.path == entry.resource.path;
                if same_name != same_resource || (same_name && resource.kind != entry.resource.kind)
                {
                    return Err(STATUS_DELETE_PENDING);
                }
                found |= same_name;
            }
            if !found && child_key != removed {
                return Err(STATUS_DELETE_PENDING);
            }
        }
        Ok(())
    }

    fn has_descendants(&self, index: &str) -> bool {
        self.nodes
            .keys()
            .any(|child| child != index && Path::new(child).starts_with(index))
    }

    fn lookup(&self, path: &Path) -> OperationResult<Node> {
        let index = key(path);
        if self.deletes.contains(&index) {
            return Err(STATUS_OBJECT_NAME_NOT_FOUND);
        }
        self.ensure_available(&index)?;
        self.nodes
            .get(&index)
            .filter(|n| !n.entry.lock().unwrap().deleted)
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

    // The local change is already reflected in nodes. Keep the warm directory
    // for Explorer, but discard any snapshot or request predating the edit.
    fn children_changed(&mut self, index: &str) {
        // Removing a member of a case-insensitive collision group can change the
        // Windows aliases of the remaining children (for example file~1).
        if self
            .listed
            .get(index)
            .is_some_and(|l| l.has_name_collisions || l.restored)
        {
            self.invalidate(index);
            return;
        }
        self.loading.remove(index);
        self.failures.remove(index);
        self.snapshots.invalidate(|cached| cached == index);
        if let Some(listing) = self.listed.get_mut(index) {
            listing.generation = listing.generation.wrapping_add(1);
        }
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
    has_name_collisions: bool,
    generation: u64,
    refresh_requested: bool,
    restored: bool,
}

pub(crate) struct Volume {
    disk: Box<dyn CloudStorage>,
    label: U16CString,
    serial: u32,
    spool: PathBuf,
    reads: cache::ReadCache,
    recall_updates: Mutex<HashMap<PathBuf, Instant>>,
    space: Mutex<Option<(Instant, (u64, u64))>>,
    namespace: Mutex<Namespace>,
    directory_ready: Condvar,
    open_files: Mutex<HashMap<usize, Box<OpenFile>>>,
}

impl Volume {
    pub(crate) fn new(
        disk: impl Into<Box<dyn CloudStorage>>,
        account: &str,
        label: &str,
        storage: &Path,
    ) -> Result<Self> {
        let spool = spool_directory(storage, account);
        let snapshots = listings::Listings::load(
            storage
                .join("cache")
                .join(spool.file_name().unwrap())
                .join("listings-v1.json"),
        );
        let mut nodes = Table::new();
        let root = Entry::new(PathBuf::new(), make_resource(ROOT.to_owned(), Kind::Dir));
        nodes.insert(String::new(), root.into_node());
        let disk = disk.into();
        for mut pending in Pending::load(&spool)? {
            pending.recover_copy(&spool, disk.as_ref())?;
            let mut entry = Entry::new(pending.key.clone(), pending.original.clone());
            entry.pending = Some(pending);
            if nodes.insert(key(&entry.key), entry.into_node()).is_some() {
                return Err("Duplicate pending upload record".into());
            }
        }
        Ok(Self {
            disk,
            spool,
            reads: cache::ReadCache::new(storage),
            recall_updates: Mutex::default(),
            space: Mutex::new(None),
            serial: hash(account) as u32,
            label: U16CString::from_str(label)?,
            open_files: Mutex::new(HashMap::new()),
            directory_ready: Condvar::new(),
            namespace: Mutex::new(Namespace {
                deletes: Default::default(),
                nodes,
                deleting: HashSet::new(),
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

    // An unpublished directory is empty. Before adding any child, establish
    // its ownership on the provider and check the actual destination listing.
    fn writable_parent(&self, path: &Path) -> OperationResult<MutexGuard<'_, Namespace>> {
        loop {
            let mut ns = self.parent_directory(path, false)?;
            if ns.deletes.conflicts(&key(path)) {
                drop(self.directory_ready.wait(ns).unwrap());
                continue;
            }
            ns.ensure_mutable(&key(path))?;
            let Some(parent) = path.parent() else {
                return Ok(ns);
            };
            let node = ns.lookup(parent)?;
            if node.entry.lock().unwrap().pending.is_none() {
                if ns.listed.contains_key(&key(parent)) {
                    return Ok(ns);
                }
                // The worker confirmed the parent after directory() saw its
                // empty local view. Fetch the real listing before mutation.
                continue;
            }
            let _contents = node.contents.lock().unwrap();
            let mut e = node.entry.lock().unwrap();
            if !e.is_dir() {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            e.publish(self).map_err(status)?;
            let index = key(parent);
            ns.invalidate(&index);
            let grandparent = key(parent.parent().ok_or(STATUS_ACCESS_DENIED)?);
            if e.deleted {
                ns.nodes.remove(&index);
                ns.invalidate(&grandparent);
                return Err(STATUS_OBJECT_NAME_COLLISION);
            }
            ns.children_changed(&grandparent);
        }
    }

    fn directory(&self, path: &Path, browsing: bool) -> OperationResult<MutexGuard<'_, Namespace>> {
        let index = key(path);
        loop {
            let mut ns = self.namespace.lock().unwrap();
            ns.ensure_available(&index)?;
            if ns.nodes.get(&index).is_some_and(|node| {
                let e = node.entry.lock().unwrap();
                !e.deleted && e.is_dir() && e.pending.is_some()
            }) {
                return Ok(ns);
            }
            if ns.cached(&index, browsing) {
                return Ok(ns);
            }
            drop(ns);
            let mut ns = self.parent_directory(path, browsing)?;
            ns.ensure_available(&index)?;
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
            let dir = node.entry.lock().unwrap();
            if !dir.is_dir() {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            let (base, remote) = (dir.key.clone(), dir.resource.path.clone());
            drop(dir);
            if browsing && let Some(resources) = ns.snapshots.get(&index, &remote) {
                Self::apply_listing(&mut ns, index, &base, resources, true)?;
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
                    Self::apply_listing(&mut ns, index, &base, resources, false)?;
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
    ) -> OperationResult<bool> {
        let mut children = std::collections::HashSet::new();
        let mut removed_dirs = Vec::new();
        let mut changed = false;
        let (named, mut has_name_collisions) = names::named_resources(resources);
        if let Err(status) = ns.check_listing(&index, &named) {
            ns.snapshots.invalidate(|cached| cached == index);
            if let Some(listing) = ns.listed.get_mut(&index) {
                listing.refresh_requested = true;
            }
            return Err(status);
        }
        for (name, resource) in named {
            let child = base.join(name);
            let k = key(&child);
            has_name_collisions |= !children.insert(k.clone());
            if ns.ensure_mutable(&k).is_err() {
                continue;
            }
            let node = ns.nodes.entry(k).or_insert_with(|| {
                changed = true;
                let mut entry = Entry::new(child.clone(), resource.clone());
                entry.restored = restored;
                entry.into_node()
            });
            let mut entry = node.entry.lock().unwrap();
            if entry.pending.is_none()
                && entry.handles == 0
                && !entry.committing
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
            if Path::new(k).parent() != Some(Path::new(&index))
                || children.contains(k)
                || ns
                    .deleting
                    .iter()
                    .any(|removed| Path::new(removed).starts_with(k))
            {
                return true;
            }
            let entry = node.entry.lock().unwrap();
            if entry.is_dir() {
                removed_dirs.push(k.clone());
            }
            let keep = entry.pending.is_some() || entry.handles != 0 || entry.committing;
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
                has_name_collisions,
                generation: 0,
                refresh_requested: restored,
                restored,
            },
        );
        Ok(changed)
    }

    fn refresh_requested_directory(&self) -> Option<PathBuf> {
        let request = {
            let mut ns = self.namespace.lock().unwrap();
            let Namespace {
                listed, deleting, ..
            } = &mut *ns;
            let (index, listing) = listed.iter_mut().find(|(index, listing)| {
                listing.refresh_requested
                    && !deleting.iter().any(|removed| {
                        Path::new(removed).starts_with(index.as_str())
                            || Path::new(index.as_str()).starts_with(removed)
                    })
            })?;
            listing.refresh_requested = false;
            let (index, checked, generation) = (index.clone(), listing.checked, listing.generation);
            let node = ns.nodes.get(&index)?;
            let dir = node.entry.lock().unwrap();
            (
                index,
                checked,
                generation,
                dir.key.clone(),
                dir.resource.path.clone(),
            )
        };
        let (index, checked, generation, base, remote) = request;
        // Пока Яндекс отвечает, Проводник может открывать файлы по прежнему снимку.
        let resources = self.disk.list(&remote);
        let mut ns = self.namespace.lock().unwrap();
        if let Some(listing) = ns.listed.get_mut(&index)
            && listing.checked == checked
            && listing.generation == generation
        {
            if let Ok(resources) = resources {
                ns.snapshots.remember(&index, &remote, &resources);
                if Self::apply_listing(&mut ns, index, &base, resources, false) == Ok(true) {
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

    fn notify_cached_files(&self, letter: char) {
        use windows_sys::Win32::UI::Shell::{SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify};
        let ready: Vec<_> = self
            .recall_updates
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

    fn upload_closed(&self, node: &Node, draining: bool) -> Result<()> {
        let contents = if draining {
            node.contents.lock().unwrap()
        } else {
            match node.contents.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
                Err(error) => return Err(error.to_string().into()),
            }
        };
        let pending = {
            let mut e = node.entry.lock().unwrap();
            if (e.handles != 0 && !e.is_dir())
                || e.deleted
                || e.deleting
                || (!draining && e.naming_until.is_some_and(|t| Instant::now() < t))
            {
                return Ok(());
            }
            // Even a failed HTTP request may already have created the remote file.
            e.naming_until = None;
            let Some(pending) = &e.pending else {
                return Ok(());
            };
            pending.clone()
        };
        let saved = pending.publish(&self.spool, self.disk.as_ref())?;
        let (parent, conflict) = {
            let mut e = node.entry.lock().unwrap();
            e.finish_publish(&self.spool, saved)?;
            // Until the directory's in-flight listings are discarded, a stale
            // reply must not erase the file we just confirmed.
            e.committing = true;
            (key(e.key.parent().unwrap()), e.deleted)
        };
        // Переименование захватывает сначала пространство имён, затем содержимое.
        drop(contents);
        let mut ns = self.namespace.lock().unwrap();
        // A refresh may have seen the provider's temporary upload name before
        // it was moved. Reconcile aliases if the directory contains that name.
        if conflict && pending.original.kind == Kind::Dir {
            let index = key(&pending.key);
            if ns
                .nodes
                .get(&index)
                .is_some_and(|current| Arc::ptr_eq(current, node))
            {
                ns.nodes.remove(&index);
            }
            ns.invalidate_tree(&index);
        }
        if conflict || ns.nodes.contains_key(&key(&pending.local_staging_name())) {
            ns.invalidate(&parent);
        } else {
            ns.children_changed(&parent);
        }
        node.entry.lock().unwrap().committing = false;
        Ok(())
    }

    #[cfg(test)]
    fn retry(&self, draining: bool) -> Result<Progress> {
        self.retry_until(draining, || false)
    }

    fn retry_until(&self, draining: bool, mut stopped: impl FnMut() -> bool) -> Result<Progress> {
        let nodes: Vec<_> = self
            .namespace
            .lock()
            .unwrap()
            .nodes
            .values()
            .cloned()
            .collect();
        let mut result = Ok(Progress::Current);
        for node in nodes {
            let queued = {
                let e = node.entry.lock().unwrap();
                if e.pending.is_none() {
                    continue;
                }
                e.handles == 0 || e.is_dir()
            };
            if queued && stopped() {
                return Ok(Progress::Syncing);
            }
            if queued && let Err(error) = self.upload_closed(&node, draining) {
                result = Err(error);
            } else if result.is_ok() && node.entry.lock().unwrap().pending.is_some() {
                result = Ok(Progress::Syncing);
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
        mut stop: impl FnMut(u32) -> bool,
        ready: impl FnOnce() -> Result<()>,
        mut report: impl FnMut(Progress),
    ) -> Result<()> {
        if !crate::drive::available(letter) {
            return Err(crate::i18n::Text::DriveOccupied.into());
        }
        let result =
            self.with_delete_workers(|| self.serve_mounted(letter, &mut stop, ready, &mut report));
        self.save_listings();
        result
    }

    fn serve_mounted(
        &self,
        letter: char,
        mut stop: impl FnMut(u32) -> bool,
        ready: impl FnOnce() -> Result<()>,
        mut report: impl FnMut(Progress),
    ) -> Result<()> {
        let mount = native::Mount::start(self, letter)?;
        let result = (|| -> Result<()> {
            let _appearance = crate::drive::Decoration::new(
                letter,
                &self.label.to_string()?,
                self.disk.provider(),
            )?;
            ready()?;
            let mut last = None;
            let mut last_cache_save = Instant::now();
            let mut warm_root = true;
            while !stop(0) {
                let state = self
                    .retry_until(false, || stop(0))
                    .unwrap_or_else(|error| Progress::Retrying(error.to_string()));
                let state = self.namespace.lock().unwrap().deletes.progress(state);
                if last.as_ref() != Some(&state) {
                    report(state.clone());
                    last = Some(state);
                }
                if stop(1) {
                    break;
                }
                if last_cache_save.elapsed() >= DIRECTORY_REFRESH {
                    self.save_listings();
                    last_cache_save = Instant::now();
                }
                self.notify_cached_files(letter);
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
            node.entry.lock().unwrap().handles -= 1;
        }
        // При остановке сохраняем локальные записи. Следующее подключение продолжит отправку.
        let result = result.and_then(|_| {
            for node in self.namespace.lock().unwrap().nodes.values() {
                if let Some(pending) = &node.entry.lock().unwrap().pending {
                    pending.file(&self.spool)?.sync_all()?;
                }
            }
            Ok(())
        });
        result
    }
}
