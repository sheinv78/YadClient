mod handler;
mod library;
mod native;
mod spool;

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
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use widestring::{U16CStr, U16CString};
use windows_sys::Win32::Foundation::*;

type Node = Arc<Mutex<Entry>>;
type Table = HashMap<String, Node>;

struct Entry {
    key: PathBuf,
    resource: Resource,
    id: u64,
    handles: usize,
    pending: Option<Pending>,
    deleted: bool,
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
        }
    }
    fn is_dir(&self) -> bool {
        self.resource.kind == Kind::Dir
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
        }
        Ok(true)
    }
}

struct Namespace {
    nodes: Table,
    listed: HashMap<String, Instant>,
}

pub(crate) struct Volume {
    disk: Disk,
    label: U16CString,
    serial: u32,
    spool: PathBuf,
    namespace: Mutex<Namespace>,
    open_files: Mutex<HashMap<usize, Box<Node>>>,
}

impl Volume {
    pub(crate) fn new(disk: Disk, account: &str, label: &str, storage: &Path) -> Result<Self> {
        let spool = spool_directory(storage, account);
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
            serial: hash(account) as u32,
            label: U16CString::from_str(label)?,
            open_files: Mutex::new(HashMap::new()),
            namespace: Mutex::new(Namespace {
                nodes,
                listed: HashMap::new(),
            }),
        })
    }

    fn lookup(&self, ns: &mut Namespace, path: &Path) -> OperationResult<Node> {
        if let Some(parent) = path.parent() {
            self.list(ns, parent)?;
        }
        ns.nodes
            .get(&key(path))
            .filter(|n| !n.lock().unwrap().deleted)
            .cloned()
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND)
    }

    fn list(&self, ns: &mut Namespace, path: &Path) -> OperationResult<()> {
        let index = key(path);
        if ns
            .listed
            .get(&index)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return Ok(());
        }
        let dir = self.lookup(ns, path)?;
        let dir = dir.lock().unwrap();
        if !dir.is_dir() {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        let base = dir.key.clone();
        let remote = dir.resource.path.clone();
        drop(dir);
        let resources = match self.disk.list(&remote) {
            Ok(r) => r,
            Err(_) if ns.listed.contains_key(&index) => return Ok(()),
            Err(e) => return Err(status(e)),
        };
        let mut children = std::collections::HashSet::new();
        for (name, resource) in names::named_resources(resources) {
            let child = base.join(name);
            let k = key(&child);
            children.insert(k.clone());
            let node = ns.nodes.entry(k).or_insert_with(|| {
                Arc::new(Mutex::new(Entry::new(child.clone(), resource.clone())))
            });
            let mut entry = node.lock().unwrap();
            if entry.pending.is_none() && entry.handles == 0 {
                *entry = Entry::new(child, resource);
            }
        }
        ns.nodes.retain(|k, node| {
            let entry = node.lock().unwrap();
            entry.key.parent() != Some(&base)
                || children.contains(k)
                || entry.pending.is_some()
                || entry.handles != 0
        });
        ns.listed.insert(index, Instant::now());
        Ok(())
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
        let mut changed = false;
        let mut result = Ok(());
        for node in nodes {
            let mut e = node.lock().unwrap();
            if e.handles == 0 && e.pending.is_some() {
                match e.publish(self) {
                    Ok(done) => changed |= done,
                    Err(error) => result = Err(error),
                }
            }
        }
        if changed {
            self.namespace.lock().unwrap().listed.clear();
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
            }
            Ok(())
        })();
        drop(mount);
        // Старый драйвер может завершить диспетчер без последнего Close для кэшированного файла.
        for (_, node) in self.open_files.lock().unwrap().drain() {
            node.lock().unwrap().handles -= 1;
        }
        result.and_then(|_| self.retry())
    }
}
