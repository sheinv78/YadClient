use super::*;
use std::collections::VecDeque;
use std::fs;

fn worker_count(provider: crate::Provider) -> usize {
    match provider {
        crate::Provider::Yandex => 12,
        crate::Provider::Mail => 4,
    }
}

struct Job {
    node: Node,
    index: String,
    parent: String,
    checked: Option<Instant>,
    record: PathBuf,
    verify: bool,
    remote: Resource,
}

#[derive(Default)]
pub(super) struct DeleteQueue {
    running: bool,
    jobs: VecDeque<Job>,
    paths: HashSet<String>,
    failure: Option<(Instant, String)>,
}

impl DeleteQueue {
    fn failed(&mut self, remote: &Resource, error: crate::Error) {
        let message = format!("Delete failed for {}: {error}", remote.path);
        eprintln!("{message}");
        self.failure = Some((Instant::now(), message));
    }

    pub(super) fn contains(&self, path: &str) -> bool {
        self.paths.contains(path)
    }

    pub(super) fn conflicts(&self, path: &str) -> bool {
        self.paths
            .iter()
            .any(|file| Path::new(file).starts_with(path))
    }

    pub(super) fn progress(&self, state: Progress) -> Progress {
        if let Some((when, message)) = &self.failure
            && when.elapsed() < Duration::from_secs(30)
        {
            return Progress::DeleteFailed(message.clone());
        }
        if state == Progress::Current && !self.paths.is_empty() {
            return Progress::Syncing;
        }
        state
    }
}

fn conditional_file(remote: &Resource, provider: crate::Provider) -> bool {
    remote.kind == Kind::File
        && match provider {
            crate::Provider::Yandex => remote
                .md5
                .as_ref()
                .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            crate::Provider::Mail => remote.etag.is_some() || !remote.modified.is_empty(),
        }
}

fn record_delete(spool: &Path, remote: &Resource) -> Result<PathBuf> {
    use std::io::Write;
    fs::create_dir_all(spool)?;
    let record = spool
        .join(crate::journal::unique_id()?)
        .with_extension("delete");
    let temporary = record.with_extension("tmp");
    let mut file = File::create_new(&temporary)?;
    let write = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(remote)?)?;
        file.sync_all()?;
        drop(file);
        crate::journal::rename(&temporary, &record, false)?;
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    Ok(record)
}

impl Volume {
    fn remove_checked(&self, saved: &Resource) -> Result<()> {
        match self.disk.resource(&saved.path)? {
            None => Ok(()),
            Some(current) if current == *saved => self.disk.remove(saved),
            Some(_) => Err("The cloud file changed before deletion".into()),
        }
    }

    fn recover_deletes(&self) -> Result<()> {
        if !self.spool.try_exists()? {
            return Ok(());
        }
        for item in fs::read_dir(&self.spool)? {
            let path = item?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("delete") {
                continue;
            }
            let saved: Resource = serde_json::from_reader(File::open(&path)?)?;
            if !conditional_file(&saved, self.disk.provider()) || saved.path == ROOT {
                return Err("Invalid pending file deletion".into());
            }
            // После сбоя имя могло перейти другому файлу. Сверяем запись до условного DELETE.
            if let Err(error) = self.remove_checked(&saved) {
                self.namespace.lock().unwrap().deletes.failed(&saved, error);
            }
            fs::remove_file(path)?;
            // Снимок родителя мог пережить завершившийся в облаке запрос.
            self.namespace
                .lock()
                .unwrap()
                .snapshots
                .invalidate(|_| true);
        }
        Ok(())
    }

    pub(super) fn with_delete_workers<T>(&self, mounted: impl FnOnce() -> Result<T>) -> Result<T> {
        self.recover_deletes()?;
        self.namespace.lock().unwrap().deletes.running = true;
        std::thread::scope(|scope| {
            struct Stop<'a>(&'a Volume);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.namespace.lock().unwrap().deletes.running = false;
                    self.0.directory_ready.notify_all();
                }
            }
            let _stop = Stop(self);
            for _ in 0..worker_count(self.disk.provider()) {
                scope.spawn(|| self.process_deletes());
            }
            mounted()
        })
    }

    fn lock_delete_entry<'a>(
        &'a self,
        node: &'a Node,
    ) -> (MutexGuard<'a, Namespace>, MutexGuard<'a, Entry>) {
        loop {
            let ns = self.namespace.lock().unwrap();
            if let Ok(entry) = node.entry.try_lock() {
                return (ns, entry);
            }
            // Операция с файлом может ждать облака. Остальные пути остаются доступны.
            drop(ns);
            drop(node.entry.lock().unwrap());
        }
    }

    pub(super) fn remove_on_cleanup(&self, node: &Node) -> OperationResult<()> {
        let provider = self.disk.provider();
        let capacity = 2 * worker_count(provider);
        let (mut ns, mut entry, index) = loop {
            let (ns, entry) = self.lock_delete_entry(node);
            let index = key(&entry.key);
            if entry.deleted || (ns.deletes.contains(&index) && entry.deleting) {
                return Ok(());
            }
            if !ns.deletes.running
                || entry.pending.is_some()
                || entry.committing
                || !conditional_file(&entry.resource, provider)
            {
                drop(entry);
                drop(ns);
                return self.remove(node);
            }
            ns.ensure_mutable(&index)?;
            if !ns.nodes.get(&index).is_some_and(|n| Arc::ptr_eq(n, node)) {
                return Err(STATUS_FILE_INVALID);
            }
            if ns.deletes.paths.len() < capacity {
                break (ns, entry, index);
            }
            drop(entry);
            drop(self.directory_ready.wait(ns).unwrap());
        };
        let parent = key(entry.key.parent().ok_or(STATUS_ACCESS_DENIED)?);
        let remote = entry.resource.clone();
        let checked = ns.listed.get(&parent).map(|listing| listing.checked);
        let verify = entry.restored || (provider == crate::Provider::Mail && remote.etag.is_none());
        entry.deleting = true;
        ns.deleting.insert(index.clone());
        ns.deletes.paths.insert(index.clone());
        drop(entry);
        drop(ns);
        let record = match record_delete(&self.spool, &remote) {
            Ok(record) => record,
            Err(error) => {
                let (mut ns, mut entry) = self.lock_delete_entry(node);
                entry.deleting = false;
                ns.deletes.paths.remove(&index);
                ns.deleting.remove(&index);
                self.directory_ready.notify_all();
                drop(entry);
                drop(ns);
                eprintln!("Could not record pending deletion: {error}");
                return self.remove(node);
            }
        };
        let mut ns = self.namespace.lock().unwrap();
        ns.deletes.jobs.push_back(Job {
            node: node.clone(),
            index,
            parent,
            checked,
            record,
            verify,
            remote,
        });
        self.directory_ready.notify_all();
        Ok(())
    }

    fn process_deletes(&self) {
        loop {
            let job = {
                let mut ns = self.namespace.lock().unwrap();
                loop {
                    if let Some(job) = ns.deletes.jobs.pop_front() {
                        break job;
                    }
                    if !ns.deletes.running {
                        return;
                    }
                    ns = self.directory_ready.wait(ns).unwrap();
                }
            };
            let result = if job.verify {
                self.remove_checked(&job.remote)
            } else {
                self.disk.remove(&job.remote)
            };
            let retired = fs::remove_file(&job.record);
            let (mut ns, mut entry) = self.lock_delete_entry(&job.node);
            entry.deleting = false;
            ns.deleting.remove(&job.index);
            ns.deletes.paths.remove(&job.index);
            if result.is_ok() {
                entry.deleted = true;
                ns.nodes.remove(&job.index);
            }
            if result.is_ok() && ns.listed.get(&job.parent).map(|l| l.checked) == job.checked {
                ns.children_changed(&job.parent);
            } else {
                ns.invalidate(&job.parent);
            }
            if let Err(error) = result.and_then(|_| retired.map_err(Into::into)) {
                ns.deletes.failed(&job.remote, error);
            }
            self.directory_ready.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TestRoot, fixture::Server};

    #[test]
    fn waiting_to_delete_a_busy_file_keeps_its_sibling_accessible() -> Result<()> {
        let server = Server::new();
        let storage = TestRoot::new();
        let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        let busy = volume.lookup(Path::new("empty.txt")).unwrap();
        volume.with_delete_workers(|| {
            std::thread::scope(|scope| {
                let entry = busy.entry.lock().unwrap();
                let (started, starting) = std::sync::mpsc::channel();
                let (done, completed) = std::sync::mpsc::channel();
                let volume = &volume;
                let busy = &busy;
                scope.spawn(move || {
                    started.send(()).unwrap();
                    done.send(volume.remove_on_cleanup(busy)).unwrap();
                });
                starting.recv().unwrap();
                let early = completed.recv_timeout(Duration::from_millis(150));
                let (found, sibling) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    found
                        .send(volume.lookup(Path::new("untouched.txt")).is_ok())
                        .unwrap();
                });
                let accessible = sibling.recv_timeout(Duration::from_secs(2));
                drop(entry);
                assert!(matches!(
                    early,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ));
                assert_eq!(accessible, Ok(true));
                assert_eq!(
                    completed.recv_timeout(Duration::from_secs(2)).unwrap(),
                    Ok(())
                );
            });
            Ok(())
        })
    }

    #[test]
    fn full_queue_waits_for_a_worker_before_accepting_another_file() -> Result<()> {
        let server = Server::new();
        let capacity = 2 * worker_count(crate::Provider::Yandex);
        let names: Vec<_> = (0..=capacity).map(|i| format!("queued-{i}")).collect();
        {
            let mut state = server.state.lock().unwrap();
            for name in &names {
                state.files.insert(format!("{ROOT}{name}"), Some(vec![1]));
            }
        }
        let storage = TestRoot::new();
        let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        let nodes: Vec<_> = names
            .iter()
            .map(|name| volume.lookup(Path::new(name)).unwrap())
            .collect();
        // Заполняем очередь до запуска обработчика, чтобы проверить поведение Cleanup на границе.
        volume.namespace.lock().unwrap().deletes.running = true;
        for node in &nodes[..capacity] {
            volume.remove_on_cleanup(node).unwrap();
        }
        std::thread::scope(|scope| {
            let (done, completed) = std::sync::mpsc::channel();
            let volume = &volume;
            let last = &nodes[capacity];
            scope.spawn(move || done.send(volume.remove_on_cleanup(last)).unwrap());
            let early = completed.recv_timeout(Duration::from_millis(150));
            scope.spawn(|| volume.process_deletes());
            let result = if early.is_err() {
                completed.recv_timeout(Duration::from_secs(3))
            } else {
                early
            };
            volume.namespace.lock().unwrap().deletes.running = false;
            volume.directory_ready.notify_all();
            assert!(matches!(
                early,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(result.unwrap(), Ok(()));
        });
        let state = server.state.lock().unwrap();
        assert_eq!(state.trash.len(), nodes.len());
        assert_eq!(
            state.trash.last().unwrap().0,
            format!("{ROOT}{}", names[capacity])
        );
        Ok(())
    }

    #[test]
    fn recovery_deletes_only_the_recorded_file_version() -> Result<()> {
        let server = Server::new();
        let storage = TestRoot::new();
        let spool = spool_directory(&storage.0, "fixture");
        let disk = server.disk();
        let first = disk.resource("disk:/empty.txt")?.unwrap();
        let second = disk.resource("disk:/untouched.txt")?.unwrap();
        record_delete(&spool, &first)?;
        record_delete(&spool, &second)?;
        server
            .state
            .lock()
            .unwrap()
            .files
            .insert(second.path.clone(), Some(b"replacement".to_vec()));

        let volume = Volume::new(disk, "fixture", "Test", &storage.0)?;
        volume.recover_deletes()?;
        volume.recover_deletes()?;
        let state = server.state.lock().unwrap();
        assert_eq!(state.trash.len(), 1);
        assert!(!state.files.contains_key(&first.path));
        assert_eq!(
            state.files[&second.path].as_deref(),
            Some(b"replacement".as_slice())
        );
        assert!(fs::read_dir(spool)?.next().is_none());
        Ok(())
    }
}
