use super::*;
use crate::tests::{
    TestRoot,
    fixture::{FILE, LEAF, Server},
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

fn requires_recall(volume: &Volume, node: &Node) -> bool {
    volume.info(&node.entry.lock().unwrap()).unwrap().attributes
        & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        != 0
}

#[test]
fn stopping_between_uploads_preserves_the_remaining_files_for_reconnect() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    for name in ["one.bin", "two.bin", "three.bin"] {
        let (node, _) = volume.open(&U16CString::from_str(name)?, true, 0).unwrap();
        volume
            .write(&node, 0, name.as_bytes(), false, false)
            .unwrap();
        node.entry.lock().unwrap().handles -= 1;
    }
    let stopping = || pending_count(&storage.0, "fixture").unwrap() < 3;
    assert_eq!(volume.retry_until(false, stopping)?, Progress::Syncing);
    assert_eq!(pending_count(&storage.0, "fixture")?, 2);
    drop(volume);

    let resumed = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    resumed.retry(false)?;
    assert_eq!(pending_count(&storage.0, "fixture")?, 0);
    for name in ["one.bin", "two.bin", "three.bin"] {
        assert_eq!(
            server.state.lock().unwrap().files[&format!("disk:/{name}")].as_deref(),
            Some(name.as_bytes())
        );
    }
    Ok(())
}

#[test]
fn legacy_staged_copy_is_published_after_restart() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let (dest, _) = volume
        .open(&U16CString::from_str("restored.bin")?, true, 0)
        .unwrap();
    let spool = volume.spool.clone();
    let queued = dest.entry.lock().unwrap().pending.clone().unwrap();
    let mut record = serde_json::to_value(queued)?;
    let id = record["id"].as_str().unwrap().to_owned();
    let stage = record["stage"].as_str().unwrap().to_owned();
    {
        let mut state = server.state.lock().unwrap();
        let data = state.files[FILE].clone();
        state.files.insert(stage.clone(), data);
    }
    record["id"] = format!("copy-{id}").into();
    record["copied"] = serde_json::to_value(volume.disk.resource(&stage)?.unwrap())?;
    std::fs::write(
        spool.join(format!("{id}.json")),
        serde_json::to_vec(&record)?,
    )?;
    drop(volume);
    let restored = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    restored.retry(true)?;
    let state = server.state.lock().unwrap();
    assert_eq!(state.files["disk:/restored.bin"], state.files[FILE]);
    assert_eq!((state.bytes_requested, state.uploaded_bytes), (0, 0));
    Ok(())
}

#[test]
fn confirmed_mutations_keep_warm_siblings_and_moved_file_metadata() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let root = Path::new("");
    drop(volume.directory(root, false).unwrap());
    let folder = Path::new("Архив");
    drop(volume.directory(folder, false).unwrap());
    let pages = server.state.lock().unwrap().pages.len();
    let (dir, _) = volume
        .open(&U16CString::from_str("test-dir")?, true, 1)
        .unwrap();
    dir.entry.lock().unwrap().handles -= 1;
    volume.retry(true)?;
    assert_eq!(
        dir.entry.lock().unwrap().resource,
        volume.disk.resource("disk:/test-dir")?.unwrap()
    );
    let (file, _) = volume
        .open(&U16CString::from_str("untouched.txt")?, false, 0)
        .unwrap();
    let moved = folder.join("moved.txt");
    volume
        .rename(&file, &U16CString::from_os_str(&moved)?, false)
        .unwrap();
    assert_eq!(
        file.entry.lock().unwrap().resource,
        volume.disk.resource("disk:/Архив/moved.txt")?.unwrap()
    );
    assert!(matches!(
        volume.lookup(Path::new("untouched.txt")),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert!(Arc::ptr_eq(&file, &volume.lookup(&moved).unwrap()));
    volume.remove(&file).unwrap();
    assert!(matches!(
        volume.lookup(&moved),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert!(volume.lookup(Path::new("empty.txt")).is_ok());
    assert!(volume.lookup(&folder.join(LEAF)).is_ok());
    assert_eq!(server.state.lock().unwrap().pages.len(), pages);
    Ok(())
}

#[test]
fn new_directory_can_be_browsed_and_named_before_any_cloud_request() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    drop(volume.directory(Path::new(""), false).unwrap());
    let before = server.state.lock().unwrap().requests;
    let (dir, _) = volume
        .open(&U16CString::from_str("New folder")?, true, 1)
        .unwrap();
    drop(volume.directory(Path::new("New folder"), true).unwrap());
    volume
        .rename(&dir, &U16CString::from_str("Project")?, false)
        .unwrap();
    assert!(matches!(
        volume.lookup(Path::new("New folder")),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert!(volume.lookup(Path::new("Project")).is_ok());
    assert_eq!(server.state.lock().unwrap().requests, before);
    drop(volume);

    let resumed = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    resumed.retry(false)?;
    assert_eq!(pending_count(&storage.0, "fixture")?, 0);
    let state = server.state.lock().unwrap();
    assert_eq!(state.files.get("disk:/Project"), Some(&None));
    assert!(!state.files.contains_key("disk:/New folder"));
    Ok(())
}

#[test]
fn directory_with_open_handle_syncs_and_does_not_replace_a_racing_file() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let (dir, _) = volume
        .open(&U16CString::from_str("project")?, true, 1)
        .unwrap();
    let conflict_path = {
        let mut e = dir.entry.lock().unwrap();
        e.naming_until = Some(Instant::now());
        e.pending.as_ref().unwrap().local_staging_name()
    };
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/project".into(), Some(b"keep".to_vec()));
    assert_eq!(volume.retry(false)?, Progress::Current);
    assert!(dir.entry.lock().unwrap().deleted);
    assert!(
        volume
            .lookup(&conflict_path)
            .unwrap()
            .entry
            .lock()
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        server.state.lock().unwrap().files["disk:/project"].as_deref(),
        Some(&b"keep"[..])
    );
    Ok(())
}

#[test]
fn first_child_needs_an_owned_parent_and_cancelling_a_new_folder_is_local() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let name = U16CString::from_str("New folder")?;
    let (local, _) = volume.open(&name, true, 1).unwrap();
    let before = server.state.lock().unwrap().requests;
    volume.can_delete(&local).unwrap();
    volume.remove(&local).unwrap();
    assert_eq!(server.state.lock().unwrap().requests, before);
    assert_eq!(pending_count(&storage.0, "fixture")?, 0);

    let (dir, _) = volume.open(&name, true, 1).unwrap();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/New folder".into(), None);
    let child = U16CString::from_str(r"New folder\child.txt")?;
    assert!(matches!(
        volume.open(&child, true, 0),
        Err(STATUS_OBJECT_NAME_COLLISION)
    ));
    assert!(dir.entry.lock().unwrap().deleted);
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("disk:/New folder")
    );
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("disk:/New folder/child.txt")
    );

    volume.open(&U16CString::from_str("own")?, true, 1).unwrap();
    let (child, _) = volume
        .open(&U16CString::from_str(r"own\child.txt")?, true, 0)
        .unwrap();
    child.entry.lock().unwrap().handles -= 1;
    volume.retry(true)?;
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("disk:/own/child.txt")
    );
    Ok(())
}

#[test]
fn directory_cleanup_checks_a_single_page_and_preserves_new_remote_children() -> Result<()> {
    let server = Server::new();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/album".into(), None);
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let folder = volume.lookup(Path::new("album")).unwrap();
    volume.can_delete(&folder).unwrap();
    let pages = {
        let mut state = server.state.lock().unwrap();
        for index in 0..8 {
            state
                .files
                .insert(format!("disk:/album/{index}.txt"), Some(Vec::new()));
        }
        state.pages.len()
    };
    assert_eq!(volume.remove(&folder), Err(STATUS_DIRECTORY_NOT_EMPTY));
    let state = server.state.lock().unwrap();
    assert_eq!(&state.pages[pages..], &[0]);
    assert!(state.trash.is_empty());
    assert!(!folder.entry.lock().unwrap().deleted);
    Ok(())
}

#[test]
fn delete_preserves_a_changed_version_and_reassigns_colliding_names_after_success() -> Result<()> {
    let server = Server::new();
    {
        let mut state = server.state.lock().unwrap();
        state
            .files
            .insert("disk:/A.txt".into(), Some(b"upper".to_vec()));
        state
            .files
            .insert("disk:/a.txt".into(), Some(b"lower".to_vec()));
    }
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let changed = volume.lookup(Path::new("untouched.txt")).unwrap();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/untouched.txt".into(), Some(b"updated".to_vec()));
    assert!(volume.remove(&changed).is_err());
    assert!(Arc::ptr_eq(
        &changed,
        &volume.lookup(Path::new("untouched.txt")).unwrap()
    ));
    let upper = volume.lookup(Path::new("A.txt")).unwrap();
    volume.remove(&upper).unwrap();
    let lower = volume.lookup(Path::new("a.txt")).unwrap();
    assert_eq!(lower.entry.lock().unwrap().resource.path, "disk:/a.txt");
    assert!(matches!(
        volume.lookup(Path::new("a.txt~1")),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert_eq!(server.state.lock().unwrap().trash.len(), 1);
    Ok(())
}

fn during_remote_delete(
    server: &Server,
    remote: &'static str,
    volume: &Volume,
    node: &Node,
    check: impl FnOnce() -> Result<()>,
) -> Result<OperationResult<()>> {
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    server.state.lock().unwrap().delete_gate = Some((remote, started, gate));
    std::thread::scope(move |scope| {
        let deletion = scope.spawn(|| volume.remove(node));
        waiting.recv_timeout(Duration::from_secs(3))?;
        let checked = check();
        release.send(())?;
        let result = deletion.join().unwrap();
        checked?;
        Ok(result)
    })
}

#[test]
fn directory_delete_protects_its_subtree_and_allows_sibling_changes() -> Result<()> {
    let server = Server::new();
    server.state.lock().unwrap().files.extend([
        ("disk:/parent".into(), None),
        ("disk:/parent/target".into(), None),
    ]);
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let parent = volume.lookup(Path::new("parent")).unwrap();
    let target_name = U16CString::from_str(r"parent\target")?;
    let target = volume.lookup(Path::new(r"parent\target")).unwrap();
    let child_name = U16CString::from_str(r"parent\target\child")?;
    let result = during_remote_delete(&server, "disk:/parent/target", &volume, &target, || {
        assert!(matches!(
            volume.open(&target_name, false, 0),
            Err(STATUS_DELETE_PENDING)
        ));
        assert!(matches!(
            volume.open(&child_name, true, 0),
            Err(STATUS_DELETE_PENDING)
        ));
        assert_eq!(
            volume.rename(&parent, &U16CString::from_str("moved")?, false),
            Err(STATUS_DELETE_PENDING)
        );
        let (sibling, _) = volume
            .open(&U16CString::from_str(r"parent\new")?, true, 0)
            .unwrap();
        assert_eq!(
            volume.rename(&sibling, &target_name, true),
            Err(STATUS_DELETE_PENDING)
        );
        let sibling_name = U16CString::from_str(r"parent\saved")?;
        volume.rename(&sibling, &sibling_name, false).unwrap();
        let (reopened, _) = volume.open(&sibling_name, false, 0).unwrap();
        assert!(Arc::ptr_eq(&sibling, &reopened));
        Ok(())
    })?;
    assert_eq!(result, Ok(()));
    assert!(matches!(
        volume.open(&target_name, false, 0),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    let (fresh, _) = volume.open(&target_name, true, 1).unwrap();
    assert!(!Arc::ptr_eq(&fresh, &target));
    Ok(())
}

#[test]
fn directory_refresh_cannot_expose_another_alias_for_a_file_being_deleted() -> Result<()> {
    let server = Server::new();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/a.txt".into(), Some(b"old".to_vec()));
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let file = volume.lookup(Path::new("a.txt")).unwrap();
    let empty = volume.lookup(Path::new("empty.txt")).unwrap();
    let result = during_remote_delete(&server, "disk:/a.txt", &volume, &file, || {
        server.state.lock().unwrap().files.extend([
            ("disk:/A.txt".into(), Some(b"other".to_vec())),
            ("disk:/a.txt".into(), Some(b"updated".to_vec())),
        ]);
        // Переименование пустого файла запрашивает фоновое обновление этой папки.
        volume
            .rename(&empty, &U16CString::from_str("renamed.txt")?, false)
            .unwrap();
        let pages = server.state.lock().unwrap().pages.len();
        volume.refresh_requested_directory();
        assert_eq!(server.state.lock().unwrap().pages.len(), pages);
        volume
            .namespace
            .lock()
            .unwrap()
            .listed
            .get_mut("")
            .unwrap()
            .checked = Instant::now() - MAX_DIRECTORY_AGE;
        assert!(matches!(
            volume.directory(Path::new(""), false),
            Err(STATUS_DELETE_PENDING)
        ));
        assert!(server.state.lock().unwrap().pages.len() > pages);
        assert!(matches!(
            volume.open(&U16CString::from_str("a.txt")?, false, 0),
            Err(STATUS_DELETE_PENDING)
        ));
        assert!(matches!(
            volume.open(&U16CString::from_str("a.txt~1")?, false, 0),
            Err(STATUS_OBJECT_NAME_NOT_FOUND | STATUS_DELETE_PENDING)
        ));
        Ok(())
    })?;
    assert!(result.is_err());
    let other = volume.lookup(Path::new("A.txt")).unwrap();
    let updated = volume.lookup(Path::new("a.txt~1")).unwrap();
    assert_eq!(other.entry.lock().unwrap().resource.path, "disk:/A.txt");
    assert_eq!(updated.entry.lock().unwrap().resource.path, "disk:/a.txt");
    assert!(server.state.lock().unwrap().trash.is_empty());
    volume.remove(&updated).unwrap();
    assert_eq!(server.state.lock().unwrap().trash[0].0, "disk:/a.txt");
    assert!(matches!(
        volume.lookup(Path::new("a.txt~1")),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    Ok(())
}

#[test]
fn explorer_commits_the_empty_document_name_locally_and_recovers_it() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let original = U16CString::from_str("New Text Document.txt")?;
    let dest = U16CString::from_str("Notes.txt")?;
    let (node, _) = volume.open(&original, true, 0).unwrap();
    node.entry.lock().unwrap().handles -= 1;
    let before = server.state.lock().unwrap().requests;
    assert_eq!(volume.retry(false)?, Progress::Syncing);
    assert_eq!(
        volume.rename(&node, &U16CString::from_str("untouched.txt")?, false),
        Err(STATUS_OBJECT_NAME_COLLISION)
    );
    volume
        .namespace
        .lock()
        .unwrap()
        .listed
        .get_mut("")
        .unwrap()
        .checked = Instant::now() - MAX_DIRECTORY_AGE;
    volume.rename(&node, &dest, false).unwrap();
    volume.rename(&node, &dest, false).unwrap();
    assert!(Arc::ptr_eq(
        &volume.lookup(Path::new("Notes.txt")).unwrap(),
        &node
    ));
    assert!(matches!(
        volume.lookup(Path::new("New Text Document.txt")),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert_eq!(server.state.lock().unwrap().requests, before);
    drop(volume);

    let resumed = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    assert_eq!(pending_count(&storage.0, "fixture")?, 1);
    assert_eq!(resumed.retry(false)?, Progress::Current);
    let state = server.state.lock().unwrap();
    assert!(!state.files.contains_key("disk:/New Text Document.txt"));
    assert_eq!(state.files["disk:/Notes.txt"].as_deref(), Some(&[][..]));
    assert_eq!(pending_count(&storage.0, "fixture")?, 0);
    Ok(())
}

#[test]
fn failed_name_commit_keeps_the_old_name_and_writing_publishes_without_delay() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let (node, _) = volume
        .open(&U16CString::from_str("New.txt")?, true, 0)
        .unwrap();
    let manifest = std::fs::read_dir(&volume.spool)?
        .filter_map(|f| f.ok().map(|f| f.path()))
        .find(|f| f.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    // A failed journal write must leave Explorer and crash recovery in agreement.
    let temp = manifest.with_extension("new");
    std::fs::create_dir(&temp)?;
    assert!(
        volume
            .rename(&node, &U16CString::from_str("Other.txt")?, false)
            .is_err()
    );
    assert_eq!(Pending::load(&volume.spool)?[0].key, Path::new("New.txt"));
    assert!(Arc::ptr_eq(
        &volume.lookup(Path::new("New.txt")).unwrap(),
        &node
    ));
    std::fs::remove_dir(temp)?;
    assert_eq!(volume.write(&node, 0, b"saved", false, false), Ok(5));
    node.entry.lock().unwrap().handles -= 1;
    assert_eq!(volume.retry(false)?, Progress::Current);
    assert_eq!(
        server.state.lock().unwrap().files["disk:/New.txt"].as_deref(),
        Some(&b"saved"[..])
    );
    Ok(())
}

#[test]
fn accepted_default_name_and_expired_naming_window_publish_without_an_edit() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    for (name, accept_default) in [("default.txt", true), ("expired.txt", false)] {
        let name_w = U16CString::from_str(name)?;
        let (node, _) = volume.open(&name_w, true, 0).unwrap();
        node.entry.lock().unwrap().handles -= 1;
        if accept_default {
            volume.rename(&node, &name_w, false).unwrap();
        } else {
            node.entry.lock().unwrap().naming_until = Some(Instant::now());
        }
        volume.retry(false)?;
        assert!(
            server
                .state
                .lock()
                .unwrap()
                .files
                .contains_key(&format!("disk:/{name}"))
        );
        let next = format!("late-{name}");
        let pages = server.state.lock().unwrap().pages.len();
        volume
            .rename(&node, &U16CString::from_str(&next)?, false)
            .unwrap();
        assert!(volume.lookup(Path::new(&next)).is_ok());
        assert!(matches!(
            volume.lookup(Path::new(name)),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        ));
        assert_eq!(server.state.lock().unwrap().pages.len(), pages);
    }
    Ok(())
}

#[test]
fn stale_root_snapshot_cannot_erase_an_acknowledged_new_document() -> Result<()> {
    let server = Server::new();
    server.state.lock().unwrap().files.clear();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    drop(volume.directory(Path::new(""), true).unwrap());
    let path = Path::new("new.txt");
    let (node, _) = volume
        .open(&U16CString::from_str("new.txt")?, true, 0)
        .unwrap();
    node.entry.lock().unwrap().handles -= 1;
    volume
        .namespace
        .lock()
        .unwrap()
        .listed
        .get_mut("")
        .unwrap()
        .refresh_requested = true;
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    server.state.lock().unwrap().listing_gate = Some(("disk:/", started, gate));
    std::thread::scope(|scope| -> Result<()> {
        let listing = scope.spawn(|| volume.refresh_requested_directory());
        waiting.recv_timeout(Duration::from_secs(3))?;
        volume.retry(true)?;
        assert!(
            server
                .state
                .lock()
                .unwrap()
                .files
                .contains_key("disk:/new.txt")
        );
        release.send(())?;
        listing.join().unwrap();
        Ok(())
    })?;
    assert!(Arc::ptr_eq(&volume.lookup(path).unwrap(), &node));
    assert!(node.entry.lock().unwrap().pending.is_none());
    Ok(())
}

#[test]
fn familiar_folders_open_after_reconnect_and_refresh_without_leaking_between_accounts() -> Result<()>
{
    let server = Server::new();
    let storage = TestRoot::new();
    let path = PathBuf::from("Архив").join(LEAF);
    {
        let old = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        assert!(old.lookup(&path).is_ok());
        old.save_listings();
    }
    let before = {
        let mut state = server.state.lock().unwrap();
        state.files.remove(FILE);
        state.requests
    };
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let stale = volume.lookup(&path).unwrap();
    assert!(stale.entry.lock().unwrap().restored);
    assert_eq!(server.state.lock().unwrap().requests, before);
    assert_eq!(
        stale
            .entry
            .lock()
            .unwrap()
            .verify_restored(volume.disk.as_ref()),
        Err(STATUS_FILE_INVALID)
    );
    for _ in 0..2 {
        volume.refresh_requested_directory();
    }
    assert!(matches!(
        volume.lookup(&path),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    let other = Volume::new(server.disk(), "different", "Test", &storage.0)?;
    let before_other = server.state.lock().unwrap().requests;
    assert!(matches!(
        other.lookup(&path),
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    ));
    assert!(server.state.lock().unwrap().requests > before_other);
    Ok(())
}

#[test]
fn recall_tracks_local_availability_and_remote_version() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    {
        let mut state = server.state.lock().unwrap();
        state
            .files
            .insert("disk:/sample".into(), Some(vec![42; 600_000]));
        state.files.insert("disk:/empty".into(), Some(Vec::new()));
    }
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let path = Path::new("sample");
    let node = OpenFile::new(volume.lookup(path).unwrap());
    let recalls = |node: &Node| requires_recall(&volume, node);
    assert!(recalls(&node));
    assert!(!recalls(&volume.lookup(Path::new("empty")).unwrap()));
    assert!(!recalls(&volume.lookup(Path::new("")).unwrap()));
    assert_eq!(server.state.lock().unwrap().downloads, 0);
    let mut byte = [0];
    assert_eq!(volume.read(&node, 0, &mut byte), Ok(1));
    assert!(recalls(&node));
    assert_eq!(volume.read(&node, 599_999, &mut byte), Ok(1));
    assert_eq!(byte, [42]);
    assert!(recalls(&node));
    assert_eq!(volume.read(&node, 70_000, &mut byte), Ok(1));
    assert!(!recalls(&node));
    assert!(volume.recall_updates.lock().unwrap().contains_key(path));
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/sample".into(), Some(vec![43; 600_000]));
    volume.namespace.lock().unwrap().invalidate("");
    assert!(recalls(&volume.lookup(path).unwrap()));
    // Одна дата изменения не позволяет безопасно переиспользовать сохранённые данные.
    {
        let mut entry = node.entry.lock().unwrap();
        entry.resource.md5 = None;
        entry.resource.revision = None;
        entry.resource.etag = None;
    }
    assert!(recalls(&node));
    assert_eq!(volume.resize(&node, 0, false), Ok(()));
    assert_eq!(volume.write(&node, 0, b"local", false, false), Ok(5));
    assert!(!recalls(&node));
    Ok(())
}

#[test]
fn remote_photos_need_every_block_before_explorer_can_read_properties_locally() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/large.jpg".into(), Some(vec![9; 600_000]));
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let node = OpenFile::new(volume.lookup(Path::new("large.jpg")).unwrap());
    assert!(requires_recall(&volume, &node));
    let mut buffer = [0];
    assert_eq!(volume.read(&node, 0, &mut buffer), Ok(1));
    assert_eq!(volume.read(&node, 599_999, &mut buffer), Ok(1));
    assert!(requires_recall(&volume, &node));
    assert_eq!(volume.read(&node, 70_000, &mut buffer), Ok(1));
    assert!(!requires_recall(&volume, &node));
    Ok(())
}

#[test]
fn a_slow_first_listing_leaves_cached_folders_responsive_and_shares_the_request() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    drop(volume.directory(Path::new(""), true).unwrap());
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let before = {
        let mut state = server.state.lock().unwrap();
        state.listing_gate = Some(("disk:/Архив", started, gate));
        state.requests
    };
    std::thread::scope(|scope| {
        let open = || drop(volume.directory(Path::new("Архив"), true).unwrap());
        scope.spawn(open);
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        scope.spawn(open);
        let (done, ready) = std::sync::mpsc::channel();
        let volume = &volume;
        scope.spawn(move || {
            volume.lookup(Path::new("untouched.txt")).unwrap();
            done.send(()).unwrap();
        });
        let cached = ready.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        cached.unwrap();
    });
    assert_eq!(server.state.lock().unwrap().requests - before, 1);
    {
        let mut ns = volume.namespace.lock().unwrap();
        ns.listed.get_mut("").unwrap().checked = Instant::now() - MAX_DIRECTORY_AGE;
    }
    volume.lookup(Path::new("untouched.txt")).unwrap();
    assert!(volume.namespace.lock().unwrap().listed[""].refresh_requested);
    assert_eq!(server.state.lock().unwrap().requests - before, 1);
    Ok(())
}

#[test]
fn photo_headers_use_listing_links_and_keep_original_bytes_across_boundaries() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let photo = Path::new("camera.JPG");
    let remote = "disk:/camera.JPG";
    let bytes: Vec<_> = (0..1_200_000).map(|i| (i % 251) as u8).collect();
    {
        let mut state = server.state.lock().unwrap();
        state.listing_links = true;
        state.files.insert(remote.into(), Some(bytes.clone()));
    }
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let node = OpenFile::new(volume.lookup(photo).unwrap());
    let before = server.state.lock().unwrap().requests;
    let mut buffer = vec![0; 4096];
    for offset in [0, 512, 16_384] {
        assert_eq!(volume.read(&node, offset as i64, &mut buffer), Ok(4096));
        assert_eq!(buffer, bytes[offset..offset + 4096]);
    }
    {
        let mut state = server.state.lock().unwrap();
        assert_eq!(state.requests - before, 1);
        assert_eq!(state.bytes_requested, 65_536);
        state.expired_links = true;
    }
    for offset in [65_535, 524_287] {
        assert_eq!(volume.read(&node, offset as i64, &mut buffer), Ok(4096));
        assert_eq!(buffer, bytes[offset..offset + 4096]);
    }
    let fresh = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let old = OpenFile::new(fresh.lookup(photo).unwrap());
    {
        let mut state = server.state.lock().unwrap();
        state.expired_links = false;
        state.files.get_mut(remote).unwrap().as_mut().unwrap()[0] ^= 0xff;
    }
    assert!(fresh.read(&old, 0, &mut buffer).is_err());
    Ok(())
}

#[test]
fn repeated_and_concurrent_reads_share_only_complete_blocks_of_one_version() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let path = PathBuf::from("Архив").join(LEAF);
    let lookup = || OpenFile::new(volume.lookup(&path).unwrap());
    let file = lookup();
    let expected = server.state.lock().unwrap().files[FILE].clone().unwrap();
    let before = server.state.lock().unwrap().requests;
    std::thread::scope(|scope| {
        for offset in [0, 32768, 65536, 98304] {
            let (file, volume, expected) = (&file, &volume, &expected);
            scope.spawn(move || {
                let mut out = [0; 4096];
                assert_eq!(volume.read(file, offset as i64, &mut out), Ok(4096));
                assert_eq!(&out, &expected[offset..offset + out.len()]);
            });
        }
    });
    for offset in (0..512 * 1024).step_by(4096) {
        let mut out = [0; 4096];
        assert_eq!(volume.read(&file, offset as i64, &mut out), Ok(4096));
        assert_eq!(&out, &expected[offset..offset + out.len()]);
    }
    assert_eq!(server.state.lock().unwrap().requests - before, 6);

    // Блок с неверным Content-Range нельзя оставить в кэше после ошибки.
    let mut crossing = [0; 32];
    let boundary = 512 * 1024 - 16;
    server.state.lock().unwrap().wrong_range = true;
    assert!(volume.read(&file, boundary as i64, &mut crossing).is_err());
    server.state.lock().unwrap().wrong_range = false;
    assert_eq!(volume.read(&file, boundary as i64, &mut crossing), Ok(32));
    assert_eq!(crossing.as_slice(), &expected[boundary..boundary + 32]);
    assert_eq!(
        volume.read(&file, expected.len() as i64 - 2, &mut crossing),
        Ok(2)
    );

    server
        .state
        .lock()
        .unwrap()
        .files
        .get_mut(FILE)
        .unwrap()
        .as_mut()
        .unwrap()[0] ^= 0xff;
    let mut ns = volume.namespace.lock().unwrap();
    ns.listed
        .get_mut(&key(path.parent().unwrap()))
        .unwrap()
        .checked = Instant::now() - DIRECTORY_REFRESH;
    let requests = server.state.lock().unwrap().requests;
    drop(ns);
    drop(volume.directory(path.parent().unwrap(), true).unwrap());
    assert_eq!(server.state.lock().unwrap().requests, requests);
    assert_eq!(
        volume.refresh_requested_directory().as_deref(),
        path.parent()
    );
    assert_eq!(volume.refresh_requested_directory(), None);
    let mut first = [0];
    assert_eq!(volume.read(&lookup(), 0, &mut first), Ok(1));
    assert_eq!(first, [expected[0] ^ 0xff]);
    drop(volume);
    assert_eq!(std::fs::read_dir(&storage.0)?.count(), 0);
    Ok(())
}

#[test]
fn sequential_reads_share_ranges_without_downloading_the_whole_file_on_open() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let expected: Vec<u8> = (0..6 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert(FILE.into(), Some(expected.clone()));
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let file = OpenFile::new(volume.lookup(&PathBuf::from("Архив").join(LEAF)).unwrap());
    let before = server.state.lock().unwrap().requests;
    let mut buffer = vec![0; 65536];
    for (index, chunk) in expected.chunks(buffer.len()).enumerate() {
        let offset = (index * buffer.len()) as i64;
        assert_eq!(
            volume.read(&file, offset, &mut buffer),
            Ok(chunk.len() as u32)
        );
        assert_eq!(buffer, chunk);
        if index == 0 {
            let state = server.state.lock().unwrap();
            assert_eq!(state.bytes_requested, 512 * 1024);
        }
    }
    let state = server.state.lock().unwrap();
    assert_eq!(state.requests - before, 9);
    assert_eq!(state.downloads, 3);
    assert_eq!(state.bytes_requested, expected.len());
    Ok(())
}

#[test]
fn explorer_reuses_space_until_its_deadline() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    for _ in 0..10 {
        assert_eq!(volume.space()?, (1_000_000_000, 999_800_000));
    }
    assert_eq!(server.state.lock().unwrap().requests, 1);
    volume.space.lock().unwrap().as_mut().unwrap().0 = Instant::now() - SPACE_TTL;
    volume.space()?;
    assert_eq!(server.state.lock().unwrap().requests, 2);
    Ok(())
}

#[test]
#[ignore = "mounts a temporary WinFsp drive with a delayed local HTTP server"]
fn mounted_folder_delete_overlaps_cloud_requests() -> Result<()> {
    for queued in [false, true] {
        let server = Server::new();
        {
            let mut state = server.state.lock().unwrap();
            state.delete_delay = Duration::from_millis(200);
            state.files.insert("disk:/folder".into(), None);
            for i in 0..8 {
                state
                    .files
                    .insert(format!("disk:/folder/{i}"), Some(vec![i]));
            }
        }
        let storage = TestRoot::new();
        let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        let letter = crate::drive::preferred();
        let run = || -> Result<Duration> {
            let _mount = native::Mount::start(&volume, letter)?;
            let target = crate::drive::Drive::path(letter).join("folder");
            assert_eq!(std::fs::read_dir(&target)?.count(), 8);
            let start = Instant::now();
            std::fs::remove_dir_all(&target)?;
            Ok(start.elapsed())
        };
        let duration = if queued {
            volume.with_delete_workers(run)?
        } else {
            run()?
        };
        let state = server.state.lock().unwrap();
        assert_eq!(state.trash.len(), 9);
        assert!(
            state
                .files
                .keys()
                .all(|path| !path.starts_with("disk:/folder"))
        );
        assert!(state.files.contains_key("disk:/untouched.txt"));
        eprintln!("Queued {queued}, confirmed folder deletion in {duration:?}");
    }
    Ok(())
}

#[test]
fn queued_deletes_overlap_and_restore_the_name_on_version_conflict() -> Result<()> {
    let server = Server::new();
    let storage = TestRoot::new();
    let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
    let first = volume.lookup(Path::new("empty.txt")).unwrap();
    let second = volume.lookup(Path::new("untouched.txt")).unwrap();
    let (started, waiting) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    server.state.lock().unwrap().delete_gate = Some(("disk:/empty.txt", started, gate));
    volume.with_delete_workers(|| {
        volume.remove_on_cleanup(&first).unwrap();
        waiting.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(
            volume.lookup(Path::new("empty.txt")),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        ));
        volume.remove_on_cleanup(&second).unwrap();
        let mut ns = volume.namespace.lock().unwrap();
        while ns.deletes.contains("UNTOUCHED.TXT") {
            let (next, timeout) = volume
                .directory_ready
                .wait_timeout(ns, Duration::from_secs(3))
                .unwrap();
            assert!(!timeout.timed_out());
            ns = next;
        }
        drop(ns);
        let mut state = server.state.lock().unwrap();
        assert!(!state.files.contains_key("disk:/untouched.txt"));
        state
            .files
            .insert("disk:/empty.txt".into(), Some(b"new version".to_vec()));
        drop(state);
        release.send(())?;
        Ok(())
    })?;
    let restored = volume.lookup(Path::new("empty.txt")).unwrap();
    assert_eq!(restored.entry.lock().unwrap().resource.size, Some(11));
    assert_eq!(server.state.lock().unwrap().trash.len(), 1);
    Ok(())
}
