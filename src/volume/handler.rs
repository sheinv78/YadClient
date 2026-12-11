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
    fn confirmed_metadata(&self, path: &str, kind: Kind) -> Option<Resource> {
        self.disk.resource(path).ok().flatten().filter(|r| {
            r.path == path
                && r.kind == kind
                && Some(r.name.as_str()) == path.rsplit('/').next()
                && r.length().is_ok()
        })
    }

    pub(super) fn info(&self, e: &Entry) -> OperationResult<FileInfo> {
        let (created, modified, size) = if let Some(p) = &e.pending {
            let meta = p
                .file(&self.spool)
                .and_then(|f| f.metadata())
                .map_err(|e| status(e.into()))?;
            let modified = meta.modified().map_err(|e| status(e.into()))?;
            let created = if e.resource.created.is_empty() {
                meta.created().unwrap_or(modified)
            } else {
                time(&e.resource.created)
            };
            let size = match &p.copied {
                Some(file) => file.length().map_err(status)? as u64,
                None => meta.len(),
            };
            (created, modified, size)
        } else {
            (
                time(&e.resource.created),
                time(&e.resource.modified),
                e.length(&self.spool).map_err(status)?,
            )
        };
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
            created: ticks(created),
            accessed: ticks(modified),
            written: ticks(modified),
            changed: ticks(modified),
            size,
            allocation: size.next_multiple_of(4096),
            index: e.id,
            ..Default::default()
        })
    }

    pub(super) fn remove(&self, node: &Node) -> OperationResult<()> {
        let (index, children, parent, parent_checked) = loop {
            let mut ns = self.namespace.lock().unwrap();
            let Ok(mut entry) = node.entry.try_lock() else {
                drop(ns);
                drop(node.entry.lock().unwrap());
                continue;
            };
            if entry.deleted {
                return Ok(());
            }
            if entry.key.as_os_str().is_empty() {
                return Err(STATUS_ACCESS_DENIED);
            }
            let index = key(&entry.key);
            ns.ensure_mutable(&index)?;
            if !ns.nodes.get(&index).is_some_and(|n| Arc::ptr_eq(n, node)) {
                return Err(STATUS_FILE_INVALID);
            }
            let children = if entry.is_dir() {
                let prefix = format!("{index}\\");
                ns.nodes
                    .range(prefix.clone()..)
                    .take_while(|(path, _)| path.starts_with(&prefix))
                    .map(|(_, node)| node.clone())
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            entry.deleting = true;
            ns.deleting.insert(index.clone());
            let parent = key(entry.key.parent().unwrap());
            let parent_checked = ns.listed.get(&parent).map(|listing| listing.checked);
            break (index, children, parent, parent_checked);
        };

        // Начатая ранее публикация могла изменить версию или создать конфликтную копию.
        let contents = node.contents.lock().unwrap();
        let mut state = node.entry.lock().unwrap().clone();
        let known_parent =
            state.is_dir() || state.pending.is_none() || state.naming_until.is_some();
        let result = if children.iter().any(|node| {
            let child = node.entry.lock().unwrap();
            child.pending.is_some() || child.committing || child.handles != 0
        }) {
            Err(STATUS_DIRECTORY_NOT_EMPTY)
        } else {
            self.remove_reserved(&mut state)
        };
        drop(contents);

        let mut ns = self.namespace.lock().unwrap();
        let mut entry = node.entry.lock().unwrap();
        entry.deleting = false;
        ns.deleting.remove(&index);
        if ns.nodes.get(&index).is_some_and(|n| Arc::ptr_eq(n, node)) {
            // Число дескрипторов и состояние фоновой публикации могли измениться.
            entry.resource = state.resource;
            entry.content_generation = state.content_generation;
            entry.pending = state.pending;
            entry.naming_until = state.naming_until;
            entry.restored = state.restored;
            entry.deleted = state.deleted;
            if entry.deleted {
                ns.nodes.remove(&index);
            }
            if entry.is_dir() && (entry.deleted || result.is_err()) {
                ns.invalidate_tree(&index);
            }
            // Обновление списка могло назначить освобождаемое имя другому объекту.
            if result.is_ok()
                && known_parent
                && ns.listed.get(&parent).map(|listing| listing.checked) == parent_checked
            {
                ns.children_changed(&parent);
            } else {
                ns.invalidate(&parent);
            }
        }
        result
    }

    fn remove_reserved(&self, e: &mut Entry) -> OperationResult<()> {
        if e.deleted {
            return Err(STATUS_FILE_INVALID);
        }
        e.verify_restored(self.disk.as_ref())?;
        e.finish_copy(self)?;
        let local_directory = e.is_dir() && e.pending.is_some() && e.naming_until.is_some();
        if e.is_dir() && e.pending.is_some() && !local_directory {
            e.publish(self).map_err(status)?;
            if e.deleted {
                return Err(STATUS_FILE_INVALID);
            }
        }
        let remote = &e.resource;
        if e.is_dir()
            && !local_directory
            && !self.disk.directory_is_empty(&remote.path).map_err(status)?
        {
            return Err(STATUS_DIRECTORY_NOT_EMPTY);
        }
        let remote_exists =
            e.is_dir() || remote.versioned() || !remote.modified.is_empty() || e.pending.is_none();
        if remote_exists && !local_directory {
            self.disk.remove(remote).map_err(status)?;
        }
        if let Some(p) = &e.pending {
            p.retire(&self.spool).map_err(status)?;
        }
        e.deleted = true;
        e.pending = None;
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
        let mut ns = if create {
            self.writable_parent(&path)?
        } else {
            self.parent_directory(&path, true)?
        };
        let node = match ns.lookup(&path) {
            Ok(node) if !create => node,
            Ok(_) => return Err(STATUS_OBJECT_NAME_COLLISION),
            Err(STATUS_OBJECT_NAME_NOT_FOUND) if create => {
                let parent = ns.lookup(path.parent().ok_or(STATUS_ACCESS_DENIED)?)?;
                let mut parent = parent.entry.lock().unwrap();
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
                let parent_index = key(&parent.key);
                let path_index = key(&path);
                if directory && ns.has_descendants(&path_index) {
                    // This name belonged to an earlier directory with cached
                    // descendants. Reconcile with the provider before reuse.
                    self.disk.mkdir(&e.resource.path).map_err(status)?;
                    if let Some(saved) = self.confirmed_metadata(&e.resource.path, Kind::Dir) {
                        e.resource = saved;
                    }
                    ns.invalidate(&parent_index);
                } else {
                    e.stage(self, false)?;
                    e.naming_until = Some(Instant::now() + NEW_ITEM_NAMING_TIME);
                    ns.children_changed(&parent_index);
                }
                if directory {
                    ns.invalidate_tree(&path_index);
                }
                let node = e.into_node();
                ns.nodes.insert(key(&path), node.clone());
                node
            }
            Err(e) => return Err(e),
        };
        let mut e = node.entry.lock().unwrap();
        if e.deleted {
            return Err(STATUS_DELETE_PENDING);
        }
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

    pub(super) fn read(
        &self,
        node: &OpenFile,
        offset: i64,
        out: &mut [u8],
    ) -> OperationResult<u32> {
        if offset < 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let mut e = node.entry.lock().unwrap();
        if e.has_copy() {
            drop(e);
            let _contents = node.contents.lock().unwrap();
            e = node.entry.lock().unwrap();
            e.finish_copy(self)?;
        }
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
            let versioned = e.resource.versioned() && !id.version.is_empty();
            let scope = (!versioned).then_some((node.read_id, e.content_generation));
            drop(e);
            if versioned || count < cache::BLOCK_SIZE as usize {
                let was_cached = versioned && self.reads.contains_entire_file(&id, length);
                self.reads
                    .read(
                        self.disk.as_ref(),
                        &id,
                        length,
                        scope,
                        offset as u64,
                        &mut out[..count],
                    )
                    .map_err(status)?;
                if versioned && !was_cached && self.reads.contains_entire_file(&id, length) {
                    let path = node.entry.lock().unwrap().key.clone();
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
        let _contents = node.contents.lock().unwrap();
        let mut e = node.entry.lock().unwrap();
        if e.deleted || e.deleting {
            return Err(STATUS_DELETE_PENDING);
        }
        if e.is_dir() {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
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
        e.naming_until = None;
        f.seek(SeekFrom::Start(pos))
            .and_then(|_| f.write_all(&data[..count]))
            .map_err(|e| status(e.into()))?;
        Ok(count as u32)
    }

    pub(super) fn resize(&self, node: &Node, size: u64, allocation: bool) -> OperationResult<()> {
        let _contents = node.contents.lock().unwrap();
        let mut e = node.entry.lock().unwrap();
        if e.deleted || e.deleting {
            return Err(STATUS_DELETE_PENDING);
        }
        if e.is_dir() {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        let current = e.length(&self.spool).map_err(status)?;
        if size != current && (!allocation || size < current) {
            e.stage(self, size != 0)?
                .set_len(size)
                .map_err(|e| status(e.into()))?;
            e.naming_until = None;
        }
        Ok(())
    }
    pub(super) fn flush(&self, node: &Node) -> OperationResult<()> {
        if let Some(p) = &node.entry.lock().unwrap().pending {
            p.file(&self.spool)
                .and_then(|f| f.sync_all())
                .map_err(|e| status(e.into()))?;
        }
        Ok(())
    }
    pub(super) fn can_delete(&self, node: &Node) -> OperationResult<()> {
        if !node.entry.lock().unwrap().is_dir() {
            return Ok(());
        }
        let parent = node.entry.lock().unwrap().key.clone();
        if parent.as_os_str().is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        let index = key(&parent);
        let ns = loop {
            let ns = self.directory(&parent, false)?;
            if !ns.deletes.conflicts(&index) {
                break ns;
            }
            drop(self.directory_ready.wait(ns).unwrap());
        };
        let prefix = format!("{}\\", key(&parent));
        if ns
            .nodes
            .range(prefix.clone()..)
            .map(|(index, _)| index)
            .take_while(|index| index.starts_with(&prefix))
            .any(|index| !index[prefix.len()..].contains('\\'))
        {
            Err(STATUS_DIRECTORY_NOT_EMPTY)
        } else {
            Ok(())
        }
    }
    fn rename_unpublished(&self, node: &Node, dest: &Path, leaf: &str) -> OperationResult<bool> {
        let mut ns = self.namespace.lock().unwrap();
        let mut e = node.entry.lock().unwrap();
        ns.ensure_mutable(&key(&e.key))?;
        ns.ensure_mutable(&key(dest))?;
        if e.deleted {
            return Err(STATUS_DELETE_PENDING);
        }
        let parent = dest.parent().ok_or(STATUS_ACCESS_DENIED)?;
        let index = key(parent);
        let dest_key = key(dest);
        if e.naming_until.is_none()
            || e.key.parent() != Some(parent)
            || (e.is_dir() && ns.has_descendants(&dest_key))
            || !ns
                .listed
                .get(&index)
                .is_some_and(|listing| !listing.restored)
            || ns
                .nodes
                .get(&dest_key)
                .is_some_and(|other| !Arc::ptr_eq(other, node))
        {
            return Ok(false);
        }
        // A live listing that aged while the user was typing can refresh in the
        // background. Publication still enforces the provider's no-overwrite check.
        ns.cached(&index, true);
        let pending = e.pending.as_mut().unwrap();
        pending.retarget(&self.spool, dest, leaf).map_err(status)?;
        e.resource = pending.original.clone();
        if e.is_dir() {
            ns.invalidate_tree(&key(&e.key));
            ns.invalidate_tree(&dest_key);
        }
        ns.nodes.remove(&key(&e.key));
        e.key = dest.to_owned();
        e.naming_until = Some(Instant::now());
        ns.nodes.insert(dest_key, node.clone());
        ns.children_changed(&index);
        Ok(true)
    }

    pub(super) fn rename(&self, node: &Node, dest: &U16CStr, replace: bool) -> OperationResult<()> {
        let dest = path(dest)?;
        let unpublished = {
            let mut e = node.entry.lock().unwrap();
            if e.deleted || e.deleting {
                return Err(STATUS_DELETE_PENDING);
            }
            if e.key == dest && !dest.as_os_str().is_empty() {
                if let Some(deadline) = &mut e.naming_until {
                    *deadline = Instant::now();
                }
                return Ok(());
            }
            e.naming_until.is_some()
        };
        if dest.as_os_str().is_empty() {
            return Err(STATUS_ACCESS_DENIED);
        }
        let leaf = dest
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(STATUS_OBJECT_NAME_INVALID)?;
        if unpublished && self.rename_unpublished(node, &dest, leaf)? {
            return Ok(());
        }
        let mut ns = self.writable_parent(&dest)?;
        ns.ensure_mutable(&key(&node.entry.lock().unwrap().key))?;
        let parent = ns.lookup(dest.parent().ok_or(STATUS_ACCESS_DENIED)?)?;
        let target = {
            let mut parent = parent.entry.lock().unwrap();
            parent.verify_restored(self.disk.as_ref())?;
            format!("{}/{}", parent.resource.path.trim_end_matches('/'), leaf)
        };
        let previous = match ns.lookup(&dest) {
            Ok(node) => Some(node),
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => None,
            Err(e) => return Err(e),
        };
        let (old, is_directory) = {
            let mut entry = node.entry.lock().unwrap();
            entry.verify_restored(self.disk.as_ref())?;
            (entry.key.clone(), entry.is_dir())
        };
        if old.as_os_str().is_empty() || (dest.starts_with(&old) && dest != old) {
            return Err(STATUS_ACCESS_DENIED);
        }
        let affected: Vec<_> = if is_directory {
            ns.nodes
                .values()
                .filter(|n| n.entry.lock().unwrap().key.starts_with(&old))
                .cloned()
                .collect()
        } else {
            vec![node.clone()]
        };
        let _contents: Vec<_> = affected
            .iter()
            .map(|n| n.contents.lock().unwrap())
            .collect();
        let _target_contents = previous
            .as_ref()
            .filter(|other| !affected.iter().any(|n| Arc::ptr_eq(n, other)))
            .map(|other| other.contents.lock().unwrap());
        if let Some(other) = &previous
            && !Arc::ptr_eq(other, node)
        {
            let mut other = other.entry.lock().unwrap();
            if !replace {
                return Err(STATUS_OBJECT_NAME_COLLISION);
            }
            if is_directory || other.is_dir() {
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
        for n in &affected {
            let mut e = n.entry.lock().unwrap();
            e.publish(self).map_err(status)?;
            if e.deleted {
                if e.is_dir() {
                    ns.nodes.remove(&key(&e.key));
                    ns.invalidate(&key(e.key.parent().unwrap()));
                }
                return Err(STATUS_FILE_INVALID);
            }
        }
        let source = node.entry.lock().unwrap().resource.clone();
        let from = &source.path;
        if *from != target {
            // Windows может разрешить замену даже для свободного имени. В этом случае
            // защищаем файл, который успели создать в облаке после чтения каталога.
            let replaced = previous
                .as_ref()
                .filter(|other| replace && !Arc::ptr_eq(other, node))
                .map(|other| other.entry.lock().unwrap().resource.clone());
            self.disk
                .rename_entry(&source, &target, replaced.as_ref())
                .map_err(status)?;
        }
        if let Some(other) = &previous
            && !Arc::ptr_eq(other, node)
        {
            other.entry.lock().unwrap().deleted = true;
        }
        for node in &affected {
            let mut e = node.entry.lock().unwrap();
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
        let old_parent = key(old.parent().unwrap());
        let new_parent = key(dest.parent().unwrap());
        if is_directory {
            ns.invalidate_tree(&key(&old));
            ns.invalidate_tree(&key(&dest));
        }
        if !is_directory && source.size == Some(0) && old_parent == new_parent && previous.is_none()
        {
            ns.children_changed(&new_parent);
            if let Some(listing) = ns.listed.get_mut(&new_parent) {
                listing.refresh_requested = true;
            }
        } else {
            if old_parent != new_parent {
                ns.children_changed(&old_parent);
            }
            // Use the destination metadata only if the moved version is still
            // there. An open handle must not acquire a replacement's write token.
            let confirmed = self
                .confirmed_metadata(&target, source.kind.clone())
                .filter(|saved| match source.kind {
                    Kind::Dir => saved.created == source.created,
                    Kind::File => {
                        saved.size == source.size
                            && saved.identity().version == source.identity().version
                    }
                });
            if let Some(saved) = confirmed {
                node.entry.lock().unwrap().resource = saved;
                ns.children_changed(&new_parent);
            } else {
                ns.invalidate(&new_parent);
            }
        }
        Ok(())
    }
}
