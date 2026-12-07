use super::native::FileInfo;
use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
use windows_sys::Win32::Storage::FileSystem::*;

fn time(value: &str) -> SystemTime {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map(SystemTime::from)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

impl Volume {
    pub(super) fn info(&self, e: &Entry) -> OperationResult<FileInfo> {
        let modified = if let Some(p) = &e.pending {
            p.file(&self.spool)
                .and_then(|f| f.metadata()?.modified())
                .map_err(|e| status(e.into()))?
        } else {
            time(&e.resource.modified)
        };
        let size = e.length(&self.spool).map_err(status)?;
        let ticks = |value: SystemTime| {
            (value
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                / 100) as u64
                + 116444736000000000
        };
        Ok(FileInfo {
            attributes: if e.is_dir() {
                FILE_ATTRIBUTE_DIRECTORY
            } else if e.pending.is_none()
                && size > 0
                && (!e.resource.versioned()
                    || !self
                        .reads
                        .contains_entire_file(&e.resource.identity(), size))
            {
                FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            } else {
                FILE_ATTRIBUTE_ARCHIVE
            },
            created: ticks(time(&e.resource.created)),
            accessed: ticks(modified),
            written: ticks(modified),
            changed: ticks(modified),
            size,
            allocation: size.next_multiple_of(4096),
            index: e.id,
            ..Default::default()
        })
    }

    pub(super) fn remove(&self, ns: &mut Namespace, node: &Node) -> OperationResult<()> {
        let mut e = node.lock().unwrap();
        if e.deleted {
            return Ok(());
        }
        if e.key.as_os_str().is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        e.verify_restored(self.disk.as_ref())?;
        let remote = &e.resource;
        if e.is_dir() {
            if !self.disk.list(&remote.path).map_err(status)?.is_empty() {
                return Err(STATUS_DIRECTORY_NOT_EMPTY);
            }
        }
        if e.is_dir() || remote.versioned() || !remote.modified.is_empty() || e.pending.is_none() {
            self.disk.remove(remote).map_err(status)?;
        }
        if let Some(p) = &e.pending {
            p.retire(&self.spool).map_err(status)?;
        }
        e.deleted = true;
        e.pending = None;
        ns.nodes.remove(&key(&e.key));
        ns.invalidate(&key(e.key.parent().unwrap()));
        if e.is_dir() {
            ns.invalidate_tree(&key(&e.key));
        }
        Ok(())
    }
}

impl Volume {
    pub(super) fn open(
        &self,
        name: &U16CStr,
        create: bool,
        flags: u32,
    ) -> OperationResult<(Node, FileInfo)> {
        let path = path(name)?;
        let mut ns = self.parent_directory(&path, !create)?;
        let node = match ns.lookup(&path) {
            Ok(node) if !create => node,
            Ok(_) => return Err(STATUS_OBJECT_NAME_COLLISION),
            Err(STATUS_OBJECT_NAME_NOT_FOUND) if create => {
                let parent = ns.lookup(path.parent().ok_or(STATUS_ACCESS_DENIED)?)?;
                let mut parent = parent.lock().unwrap();
                if !parent.is_dir() {
                    return Err(STATUS_NOT_A_DIRECTORY);
                }
                parent.verify_restored(self.disk.as_ref())?;
                let leaf = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or(STATUS_OBJECT_NAME_INVALID)?;
                let dest = format!("{}/{}", parent.resource.path.trim_end_matches('/'), leaf);
                let directory = flags & 1 != 0;
                let mut e = Entry::new(
                    parent.key.join(leaf),
                    make_resource(dest, if directory { Kind::Dir } else { Kind::File }),
                );
                if directory {
                    self.disk.mkdir(&e.resource.path).map_err(status)?;
                } else {
                    e.stage(self, false)?;
                }
                let node = Arc::new(Mutex::new(e));
                ns.invalidate(&key(&parent.key));
                ns.nodes.insert(key(&path), node.clone());
                node
            }
            Err(e) => return Err(e),
        };
        let mut e = node.lock().unwrap();
        if e.is_dir() && flags & 0x40 != 0 {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        if !e.is_dir() && flags & 1 != 0 {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        let info = self.info(&e)?;
        e.handles += 1;
        drop(e);
        Ok((node, info))
    }

    pub(super) fn read(&self, node: &Node, offset: i64, out: &mut [u8]) -> OperationResult<u32> {
        if offset < 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let e = node.lock().unwrap();
        let length = e.length(&self.spool).map_err(status)?;
        let count = (length.saturating_sub(offset as u64)).min(out.len() as u64) as usize;
        if count == 0 {
            return Ok(0);
        }
        if let Some(p) = &e.pending {
            let mut f = p.file(&self.spool).map_err(|e| status(e.into()))?;
            f.seek(SeekFrom::Start(offset as u64))
                .and_then(|_| f.read_exact(&mut out[..count]))
                .map_err(|e| status(e.into()))?;
        } else {
            let id = e.resource.identity();
            let versioned = e.resource.versioned();
            drop(e);
            if versioned && !id.version.is_empty() {
                let was_cached = self.reads.contains_entire_file(&id, length);
                self.reads
                    .read(
                        self.disk.as_ref(),
                        &id,
                        length,
                        offset as u64,
                        &mut out[..count],
                    )
                    .map_err(status)?;
                if !was_cached && self.reads.contains_entire_file(&id, length) {
                    let path = node.lock().unwrap().key.clone();
                    self.recall_updates
                        .lock()
                        .unwrap()
                        .entry(path)
                        .or_insert_with(Instant::now);
                }
            } else {
                self.disk
                    .open_range(&id, length as i64, offset, offset + count as i64)
                    .map_err(status)?
                    .read_exact(&mut out[..count])
                    .map_err(|error| status(error.into()))?;
            }
        }
        Ok(count as u32)
    }

    pub(super) fn write(
        &self,
        node: &Node,
        offset: u64,
        data: &[u8],
        append: bool,
        constrained: bool,
    ) -> OperationResult<u32> {
        let mut e = node.lock().unwrap();
        if e.deleted {
            return Err(STATUS_DELETE_PENDING);
        }
        let size = e.length(&self.spool).map_err(status)?;
        let pos = if append { size } else { offset };
        let count = if constrained {
            (size.saturating_sub(pos)).min(data.len() as u64) as usize
        } else {
            data.len()
        };
        if count == 0 {
            return Ok(0);
        }
        let mut f = e.stage(self, pos != 0 || (count as u64) < size)?;
        f.seek(SeekFrom::Start(pos))
            .and_then(|_| f.write_all(&data[..count]))
            .map_err(|e| status(e.into()))?;
        Ok(count as u32)
    }

    pub(super) fn resize(&self, node: &Node, size: u64, allocation: bool) -> OperationResult<()> {
        let mut e = node.lock().unwrap();
        let current = e.length(&self.spool).map_err(status)?;
        if size != current && (!allocation || size < current) {
            e.stage(self, size != 0)?
                .set_len(size)
                .map_err(|e| status(e.into()))?;
        }
        Ok(())
    }
    pub(super) fn flush(&self, node: &Node) -> OperationResult<()> {
        if let Some(p) = &node.lock().unwrap().pending {
            p.file(&self.spool)
                .and_then(|f| f.sync_all())
                .map_err(|e| status(e.into()))?;
        }
        Ok(())
    }
    pub(super) fn can_delete(&self, node: &Node) -> OperationResult<()> {
        if !node.lock().unwrap().is_dir() {
            return Ok(());
        }
        let parent = node.lock().unwrap().key.clone();
        if parent.as_os_str().is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        let ns = self.directory(&parent, false)?;
        if ns
            .nodes
            .values()
            .any(|v| v.lock().unwrap().key.parent() == Some(&parent))
        {
            Err(STATUS_DIRECTORY_NOT_EMPTY)
        } else {
            Ok(())
        }
    }
    pub(super) fn rename(&self, node: &Node, dest: &U16CStr, replace: bool) -> OperationResult<()> {
        let dest = path(dest)?;
        let mut ns = self.parent_directory(&dest, false)?;
        let parent = ns.lookup(dest.parent().ok_or(STATUS_ACCESS_DENIED)?)?;
        let leaf = dest
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(STATUS_OBJECT_NAME_INVALID)?;
        let target = {
            let mut parent = parent.lock().unwrap();
            parent.verify_restored(self.disk.as_ref())?;
            format!("{}/{}", parent.resource.path.trim_end_matches('/'), leaf)
        };
        let previous = match ns.lookup(&dest) {
            Ok(node) => Some(node),
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => None,
            Err(e) => return Err(e),
        };
        let old = {
            let mut entry = node.lock().unwrap();
            entry.verify_restored(self.disk.as_ref())?;
            entry.key.clone()
        };
        if old.as_os_str().is_empty() || (dest.starts_with(&old) && dest != old) {
            return Err(STATUS_ACCESS_DENIED);
        }
        if let Some(other) = &previous
            && !Arc::ptr_eq(other, node)
        {
            let mut other = other.lock().unwrap();
            if !replace {
                return Err(STATUS_OBJECT_NAME_COLLISION);
            }
            if other.is_dir() {
                return Err(STATUS_ACCESS_DENIED);
            }
            other.publish(self).map_err(status)?;
            let current = self.disk.resource(&target).map_err(status)?;
            if other.deleted
                || !current.is_some_and(|item| item.identity() == other.resource.identity())
            {
                return Err(STATUS_FILE_INVALID);
            }
        }
        let affected: Vec<_> = ns
            .nodes
            .values()
            .filter(|n| n.lock().unwrap().key.starts_with(&old))
            .cloned()
            .collect();
        for n in &affected {
            let mut e = n.lock().unwrap();
            e.publish(self).map_err(status)?;
            if e.deleted {
                return Err(STATUS_FILE_INVALID);
            }
        }
        let source = node.lock().unwrap().resource.clone();
        let from = &source.path;
        if *from != target {
            // Windows может разрешить замену даже для свободного имени. В этом случае
            // защищаем файл, который успели создать в облаке после чтения каталога.
            let replaced = previous
                .as_ref()
                .filter(|other| replace && !Arc::ptr_eq(other, node))
                .map(|other| other.lock().unwrap().resource.clone());
            self.disk
                .rename_entry(&source, &target, replaced.as_ref())
                .map_err(status)?;
        }
        if let Some(other) = previous
            && !Arc::ptr_eq(&other, node)
        {
            other.lock().unwrap().deleted = true;
        }
        for node in affected {
            let mut e = node.lock().unwrap();
            ns.nodes.remove(&key(&e.key));
            let suffix = e.key.strip_prefix(&old).unwrap();
            e.key = if suffix.as_os_str().is_empty() {
                dest.clone()
            } else {
                dest.join(suffix)
            };
            e.resource.path = format!("{}{}", target, &e.resource.path[from.len()..]);
            e.resource.name = e.resource.path.rsplit('/').next().unwrap().into();
            ns.nodes.insert(key(&e.key), node.clone());
        }
        ns.invalidate(&key(old.parent().unwrap()));
        ns.invalidate(&key(dest.parent().unwrap()));
        ns.invalidate_tree(&key(&old));
        ns.invalidate_tree(&key(&dest));
        Ok(())
    }
}
