use super::*;
use crate::tests::{
    TestRoot,
    fixture::{FILE, LEAF, Server},
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

fn requires_recall(volume: &Volume, node: &Node) -> bool {
    volume.info(&node.lock().unwrap()).unwrap().attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        != 0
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
    assert!(stale.lock().unwrap().restored);
    assert_eq!(server.state.lock().unwrap().requests, before);
    assert_eq!(
        stale.lock().unwrap().verify_restored(volume.disk.as_ref()),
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
    let node = volume.lookup(path).unwrap();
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
        let mut entry = node.lock().unwrap();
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
    let node = volume.lookup(Path::new("large.jpg")).unwrap();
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
        state.listing_gate = Some((started, gate));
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
    let node = volume.lookup(photo).unwrap();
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
    let old = fresh.lookup(photo).unwrap();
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
    let lookup = || volume.lookup(&path).unwrap();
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
    let file = volume.lookup(&PathBuf::from("Архив").join(LEAF)).unwrap();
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
