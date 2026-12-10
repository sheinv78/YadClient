use crate::provider::CloudStorage;
pub(crate) mod fixture;

use super::*;
use fixture::{FILE, LEAF, Server};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
fn yandex_copies_cloud_entries_without_transferring_contents() -> Result<()> {
    let server = Server::new();
    server.state.lock().unwrap().async_writes = true;
    let disk = server.disk();
    let source = disk.resource("disk:/Архив")?.unwrap();
    let dest = "disk:/Архив — копия";
    disk.copy_new(&source, dest)?;
    let file = disk.resource(FILE)?.unwrap();
    let duplicate = "disk:/another.bin";
    disk.copy_new(&file, duplicate)?;
    assert!(disk.copy_new(&file, "disk:/untouched.txt").is_err());
    let state = server.state.lock().unwrap();
    assert_eq!(state.files[&format!("{dest}/{LEAF}")], state.files[FILE]);
    assert_eq!(state.files[duplicate], state.files[FILE]);
    assert_eq!(
        state.files["disk:/untouched.txt"].as_deref(),
        Some(&b"cloud only"[..])
    );
    assert_eq!(state.downloads, 0);
    assert_eq!(state.completed_operations, 2);
    Ok(())
}

#[test]
#[ignore = "creates and removes unique test directories in the signed-in Yandex account"]
fn configured_yandex_copies_a_directory_on_the_server() -> Result<()> {
    let disk = disk::Disk::new(&credentials::read()?)?;
    let root = format!("disk:/YadClient-copy-test-{}", journal::unique_id()?);
    let source = format!("{root}/source");
    let dest = format!("{root}/copy");
    let payload = root.as_bytes();
    let hash: String = sha256(payload)?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let temp = TestRoot::new();
    let local = temp.0.join("payload");
    fs::write(&local, payload)?;
    disk.mkdir(&root)
        .map_err(|e| format!("Create test root {root}: {e}"))?;
    let check = (|| -> Result<()> {
        disk.mkdir(&source)?;
        disk.mkdir(&format!("{source}/child"))?;
        disk.upload_new(&format!("{source}/child/sample"), fs::File::open(local)?)?;
        let directory = disk.resource(&source)?.ok_or("Missing source directory")?;
        disk.copy_new(&directory, &dest)
            .map_err(|e| format!("Copy test directory: {e}"))?;
        if !disk
            .resource(&format!("{dest}/child/sample"))?
            .is_some_and(|r| r.sha256.as_ref() == Some(&hash))
        {
            return Err("Copied file SHA-256 was not confirmed".into());
        }
        disk.mkdir(&format!("{dest}/existing"))?;
        if disk.copy_new(&directory, &dest).is_ok()
            || disk.resource(&format!("{dest}/existing"))?.is_none()
        {
            return Err("Provider did not preserve the existing destination".into());
        }
        Ok(())
    })();
    for path in [
        format!("{dest}/child/sample"),
        format!("{source}/child/sample"),
    ] {
        if let Some(item) = disk.resource(&path)? {
            if item.path != path
                || item.md5.as_deref() != Some(&journal::copy_digest(payload, io::sink())?)
            {
                return Err("Test file changed before cleanup".into());
            }
            disk.remove(&item)?;
        }
    }
    for path in [
        format!("{dest}/existing"),
        format!("{dest}/child"),
        dest,
        format!("{source}/child"),
        source,
        root,
    ] {
        if let Some(entry) = disk.resource(&path)? {
            if entry.kind != crate::provider::Kind::Dir || !disk.directory_is_empty(&path)? {
                return Err(format!("Unexpected data in test directory {path}").into());
            }
            disk.remove(&entry)?;
        }
    }
    check
}

fn find_exact_name(path: &Path) -> io::Result<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let mut data = std::mem::MaybeUninit::<WIN32_FIND_DATAW>::uninit();
    let handle = unsafe { FindFirstFileW(wide(path).as_ptr(), data.as_mut_ptr()) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    unsafe { FindClose(handle) };
    let data = unsafe { data.assume_init() };
    let end = data.cFileName.iter().position(|&c| c == 0).unwrap();
    Ok(std::ffi::OsString::from_wide(&data.cFileName[..end]))
}

fn check_new_document_during_upload(server: &Server, root: &Path) -> Result<()> {
    let placeholder = root.join("Новый текстовый документ.txt");
    let name = "Итоговое имя.txt";
    let path = root.join(name);
    let (started, uploading) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    server.state.lock().unwrap().upload_gate = Some((started, wait));
    drop(fs::File::create_new(&placeholder)?);
    assert_eq!(
        find_exact_name(&placeholder)?,
        placeholder.file_name().unwrap()
    );
    // Explorer commits the edited name after the user can already see the icon.
    fs::rename(&placeholder, &path)?;
    assert!(!placeholder.try_exists()?);
    uploading
        .recv_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Upload link was not requested: {e}"))?;
    // The test server holds the first upload link. Explorer must still be able
    // to see and reopen the new file and query unrelated names in this folder.
    let probe = || -> Result<()> {
        assert_eq!(fs::metadata(&path)?.len(), 0);
        assert_eq!(fs::File::open(&path)?.metadata()?.len(), 0);
        assert_eq!(find_exact_name(&root.join(name.to_uppercase()))?, name);
        assert_eq!(
            find_exact_name(&root.join("missing.txt"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(fs::metadata(root.join("untouched.txt"))?.is_file());
        assert!(fs::read_dir(root)?.any(|entry| entry.is_ok_and(|e| e.file_name() == name)));
        Ok(())
    };
    std::thread::scope(|scope| -> Result<()> {
        let (done, result) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(probe());
        });
        let observed = result.recv_timeout(Duration::from_secs(3));
        let _ = release.send(());
        observed.map_err(|e| format!("Explorer metadata probe blocked during upload: {e}"))??;
        Ok(())
    })?;
    let remote = format!("disk:/{name}");
    wait_for(Duration::from_secs(5), || {
        server
            .state
            .lock()
            .unwrap()
            .files
            .get(&remote)
            .is_some_and(|f| f.as_deref() == Some(&[]))
    })?;
    // The same name must keep working after the upload is acknowledged.
    assert_eq!(find_exact_name(&path)?, name);
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("disk:/Новый текстовый документ.txt")
    );
    fs::remove_file(path)?;
    Ok(())
}

pub(crate) fn check_copy_of_cloud_only_file(server: &Server, root: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    let source = root.join("Архив").join(LEAF);
    let dest = root.join("копия.bin");
    let expected = server.state.lock().unwrap().files[FILE].clone().unwrap();
    assert_ne!(
        fs::metadata(&source)?.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        0
    );
    assert_eq!(fs::copy(&source, &dest)?, expected.len() as u64);
    assert_eq!(fs::read(&dest)?, expected);
    wait_for(Duration::from_secs(8), || {
        server
            .state
            .lock()
            .unwrap()
            .files
            .get("disk:/копия.bin")
            .is_some_and(|data| data.as_ref() == Some(&expected))
    })?;
    fs::remove_file(dest)?;
    Ok(())
}

fn check_offloaded_copy(server: &Server, root: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let control = |file: &fs::File, code, input: &[u8], output: &mut [u8]| -> io::Result<()> {
        let mut count = 0;
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                input.as_ptr().cast(),
                input.len() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut count,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(count as usize, output.len());
        Ok(())
    };
    let (length, downloads, uploads) = {
        let state = server.state.lock().unwrap();
        (
            state.files[FILE].as_ref().unwrap().len() as u64,
            state.downloads,
            state.uploaded_bytes,
        )
    };
    let src = fs::File::open(root.join("Архив").join(LEAF))?;
    let target = root.join("offload.bin");
    let dest = fs::File::create_new(&target)?;
    dest.set_len(length)?;
    let mut read = [0u8; 32];
    read[..4].copy_from_slice(&32u32.to_le_bytes());
    read[24..].copy_from_slice(&length.to_le_bytes());
    let mut token = [0; 528];
    control(&src, 0x80016400, &read, &mut token)?;
    assert_eq!(&token[8..16], &length.to_le_bytes());
    let mut write = [0u8; 544];
    write[..4].copy_from_slice(&544u32.to_le_bytes());
    write[16..24].copy_from_slice(&length.to_le_bytes());
    write[32..].copy_from_slice(&token[16..]);
    let mut result = [0; 88];
    control(&dest, 0x8001a404, &write, &mut result)?;
    assert_eq!(&result[8..16], &length.to_le_bytes());
    assert_eq!(&result[32..40], &length.to_le_bytes());
    drop(dest);
    wait_for(Duration::from_secs(8), || {
        let state = server.state.lock().unwrap();
        state.files.get("disk:/offload.bin") == state.files.get(FILE)
    })?;
    assert_eq!(server.state.lock().unwrap().downloads, downloads);
    assert_eq!(server.state.lock().unwrap().uploaded_bytes, uploads);
    fs::remove_file(target)?;
    Ok(())
}

pub(crate) fn check_new_folder_name(server: &Server, root: &Path) -> Result<()> {
    let placeholder = root.join("Новая папка");
    let final_path = root.join("Проект");
    fs::create_dir(&placeholder)?;
    assert!(fs::read_dir(&placeholder)?.next().is_none());
    fs::rename(&placeholder, &final_path)?;
    assert!(!placeholder.try_exists()?);
    assert!(fs::metadata(&final_path)?.is_dir());
    wait_for(Duration::from_secs(8), || {
        server.state.lock().unwrap().files.get("disk:/Проект") == Some(&None)
    })?;
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("disk:/Новая папка")
    );
    fs::remove_dir(final_path)?;
    Ok(())
}

fn check_unrelated_io_during_delete(server: &Server, root: &Path) -> Result<()> {
    use std::sync::mpsc;
    use windows_sys::Win32::Storage::FileSystem::RemoveDirectoryW;

    let (listing_started, listing_waiting) = mpsc::channel();
    let (release_listing, listing_gate) = mpsc::channel();
    let (delete_started, delete_waiting) = mpsc::channel();
    let (release_delete, delete_gate) = mpsc::channel();
    {
        let mut state = server.state.lock().unwrap();
        state.listing_gate = Some(("disk:/slow-delete", listing_started, listing_gate));
        state.delete_gate = Some(("disk:/slow-delete", delete_started, delete_gate));
    }
    std::thread::scope(|scope| -> Result<()> {
        let deletion = scope.spawn(|| {
            if unsafe { RemoveDirectoryW(wide(root.join("slow-delete")).as_ptr()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        for (stage, waiting, release) in [
            ("CanDelete", listing_waiting, release_listing),
            ("DELETE", delete_waiting, release_delete),
        ] {
            waiting
                .recv_timeout(Duration::from_secs(5))
                .map_err(|e| format!("{stage} did not reach the server: {e}"))?;
            if stage == "CanDelete" {
                assert!(server.state.lock().unwrap().delete_gate.is_some());
            }
            let (done, result) = mpsc::channel();
            let probe = move || -> Result<()> {
                let folder = root.join("independent");
                let names = fs::read_dir(&folder)?
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<io::Result<Vec<_>>>()?;
                assert!(names.iter().any(|name| name == "marker.txt"));
                assert_eq!(fs::read(folder.join("marker.txt"))?, b"independent bytes");
                drop(fs::File::create_new(
                    folder.join(format!("new-during-{stage}.txt")),
                )?);
                Ok(())
            };
            scope.spawn(move || {
                let _ = done.send(probe());
            });
            let observed = result.recv_timeout(Duration::from_secs(3));
            let finished_early = deletion.is_finished();
            let _ = release.send(());
            observed
                .map_err(|e| format!("Unrelated file operations blocked during {stage}: {e}"))??;
            assert!(
                !finished_early,
                "Directory deletion returned during {stage}"
            );
        }
        deletion.join().unwrap()?;
        Ok(())
    })?;
    assert!(!root.join("slow-delete").try_exists()?);
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .trash
            .iter()
            .any(|(path, _)| path == "disk:/slow-delete")
    );
    Ok(())
}

#[test]
#[ignore = "mounts a temporary WinFsp volume in the current Windows session"]
fn winfsp_volume_reads_writes_and_recovers_unconfirmed_uploads() -> Result<()> {
    run_mounted_yandex(false)
}

#[test]
#[ignore = "requires a Windows test machine running the WinFsp offload driver"]
fn windows_copy_uses_the_cloud_without_transferring_payloads() -> Result<()> {
    run_mounted_yandex(true)
}

fn run_mounted_yandex(require_windows_offload: bool) -> Result<()> {
    let server = Server::new();
    if require_windows_offload {
        server.state.lock().unwrap().files.insert(
            "disk:/aligned.bin".into(),
            Some(vec![0xa7; 2 * 1024 * 1024]),
        );
    }
    server.state.lock().unwrap().files.extend([
        ("disk:/slow-delete".into(), None),
        ("disk:/independent".into(), None),
        (
            "disk:/independent/marker.txt".into(),
            Some(b"independent bytes".to_vec()),
        ),
    ]);
    let storage = TestRoot::new();
    let letter = drive::preferred();
    let root = drive::Drive::path(letter);
    for pass in 0..2 {
        let (started, waiting) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        if pass == 0 {
            // Windows can browse a newly mounted volume before our first read.
            server.state.lock().unwrap().listing_gate = Some(("disk:/Архив", started, gate));
        }
        let (ready, mounted) = std::sync::mpsc::channel();
        let (quit, stop) = std::sync::mpsc::channel::<()>();
        let dir = storage.0.clone();
        let disk = server.disk();
        let worker = std::thread::spawn(move || {
            volume::Volume::new(disk, "12345", "drive.test", &dir)?.serve(
                letter,
                |seconds| {
                    !matches!(
                        stop.recv_timeout(Duration::from_millis(100 * u64::from(seconds))),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    )
                },
                || Ok(()),
                |progress| {
                    let _ = ready.send(progress);
                },
            )
        });
        let check = (|| -> Result<()> {
            mounted.recv_timeout(Duration::from_secs(20))?;
            if pass == 0 {
                let _ = fs::read_dir(&root)?.collect::<io::Result<Vec<_>>>()?;
                std::thread::scope(|scope| -> Result<()> {
                    let dir = root.join("Архив");
                    let slow =
                        scope.spawn(move || fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>());
                    waiting
                        .recv_timeout(Duration::from_secs(3))
                        .map_err(|e| format!("Archive listing was not requested: {e}"))?;
                    let (done, ready) = std::sync::mpsc::channel();
                    let sibling = root.join("uncached-probe.txt");
                    scope.spawn(move || {
                        let _ = done.send(sibling.try_exists());
                    });
                    let response = ready.recv_timeout(Duration::from_secs(2));
                    release.send(())?;
                    assert!(!response.map_err(|e| format!(
                        "Sibling lookup blocked during directory listing: {e}"
                    ))??);
                    slow.join().unwrap()?;
                    Ok(())
                })?;
                check_new_document_during_upload(&server, &root)?;
                check_new_folder_name(&server, &root)?;
                check_offloaded_copy(&server, &root)?;
                if require_windows_offload {
                    let (before_read, before_write) = {
                        let state = server.state.lock().unwrap();
                        (state.bytes_requested, state.uploaded_bytes)
                    };
                    fs::copy(root.join("aligned.bin"), root.join("windows-copy.bin"))?;
                    wait_for(Duration::from_secs(8), || {
                        let state = server.state.lock().unwrap();
                        state.files.get("disk:/windows-copy.bin")
                            == state.files.get("disk:/aligned.bin")
                    })?;
                    let state = server.state.lock().unwrap();
                    if (state.bytes_requested, state.uploaded_bytes) != (before_read, before_write)
                    {
                        return Err(format!(
                            "Windows used the byte stream: downloaded {}, uploaded {}",
                            state.bytes_requested - before_read,
                            state.uploaded_bytes - before_write
                        )
                        .into());
                    }
                }
                check_copy_of_cloud_only_file(&server, &root)?;
                check_unrelated_io_during_delete(&server, &root)?;
                let expected = server.state.lock().unwrap().files[FILE].clone().unwrap();
                assert_eq!(fs::read(root.join("Архив").join(LEAF))?, expected);
                fs::write(root.join("write.txt"), b"a document")?;
                fs::rename(root.join("write.txt"), root.join("renamed.txt"))?;
                assert_eq!(fs::read(root.join("renamed.txt"))?, b"a document");
                assert_eq!(
                    server.state.lock().unwrap().files["disk:/renamed.txt"].as_deref(),
                    Some(&b"a document"[..])
                );
                fs::remove_file(root.join("renamed.txt"))?;
                let folder = root.join("Test directory");
                fs::create_dir(&folder)?;
                let source = storage.0.join("original.bin");
                fs::write(&source, &expected)?;
                let copy = folder.join("copy.bin");
                fs::copy(&source, &copy)?;
                assert_eq!(fs::read(&copy)?, expected);
                assert!(
                    fs::read_dir(&folder)?
                        .any(|item| item.is_ok_and(|entry| entry.file_name() == "copy.bin"))
                );
                assert!(fs::remove_dir(&folder).is_err());
                let temporary = folder.join("save.tmp");
                fs::write(&temporary, b"saved document")?;
                fs::rename(temporary, &copy)?;
                assert_eq!(fs::read(&copy)?, b"saved document");
                fs::remove_file(copy)?;
                fs::remove_dir(folder)?;
                server.state.lock().unwrap().fail_move = true;
                fs::write(root.join("pending.txt"), b"keep these bytes")?;
            } else {
                assert_eq!(fs::read(root.join("pending.txt"))?, b"keep these bytes");
                wait_for(Duration::from_secs(8), || {
                    server
                        .state
                        .lock()
                        .unwrap()
                        .files
                        .get("disk:/pending.txt")
                        .and_then(Option::as_deref)
                        == Some(&b"keep these bytes"[..])
                })?;
            }
            Ok(())
        })();
        drop(quit);
        let ended = worker.join().unwrap();
        if check.is_err()
            && let Err(error) = &ended
        {
            eprintln!("Volume worker failed: {error}");
        }
        check?;
        ended?;
        if pass == 0 {
            assert!(volume::pending_count(&storage.0, "12345")? > 0);
        }
        server.state.lock().unwrap().fail_move = false;
        assert!(drive::available(letter));
    }
    Ok(())
}

#[test]
#[ignore = "requires an installed, connected client and explicit YADCLIENT_LIVE_DRIVE"]
fn installed_volume_round_trips_bytes_through_yandex() -> Result<()> {
    use std::io::Write;
    let Some(letter) = std::env::var("YADCLIENT_LIVE_DRIVE").ok() else {
        return Ok(());
    };
    if letter.len() != 1 || !matches!(letter.as_bytes()[0], b'D'..=b'Z') {
        return Err("Invalid test drive".into());
    }
    let disk = disk::Disk::new(&credentials::read()?)?;
    let id = journal::unique_id()?;
    let name = format!("YadClient-check-{id}.txt");
    let remote = format!("disk:/{name}");
    let path = drive::Drive::path(letter.as_bytes()[0] as char).join(&name);
    let bytes = format!("YadClient WinFsp {id}\r\n").into_bytes();
    assert!(disk.resource(&remote)?.is_none());
    let mut file = fs::File::create_new(&path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    let deadline = Instant::now() + Duration::from_secs(90);
    let saved = loop {
        if let Some(item) = disk.resource(&remote)? {
            break item;
        }
        if Instant::now() >= deadline {
            return Err(format!("Upload timed out: {name}").into());
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let size = saved.length()?;
    let mut downloaded = Vec::new();
    disk.open_range(&saved.identity(), size, 0, size)?
        .read_to_end(&mut downloaded)?;
    assert_eq!(downloaded, bytes);
    assert_eq!(fs::read(&path)?, bytes);
    fs::remove_file(&path)?;
    let deadline = Instant::now() + Duration::from_secs(45);
    while disk.resource(&remote)?.is_some() {
        if Instant::now() >= deadline {
            return Err(format!("Cloud deletion timed out: {name}").into());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

#[test]
fn disk_lists_pages_and_validates_bytes_and_versions() -> Result<()> {
    let server = Server::new();
    let disk = server.disk();
    let user = disk.user()?;
    assert_eq!(user.uid, "12345");
    assert_eq!(user.drive_label(), "drive.test");
    assert_eq!(disk.revision()?, Some(1));
    server.state.lock().unwrap().omit_revision = true;
    assert_eq!(disk.revision()?, None);
    disk.check_read_access()?;
    assert_eq!(disk.list(disk::ROOT)?.len(), 3);
    assert_eq!(server.state.lock().unwrap().pages, [0, 2]);
    let item = disk.list("disk:/Архив")?.pop().unwrap();
    assert_eq!(item.path, FILE);
    let id = item.identity();
    for ignored in [false, true] {
        server.state.lock().unwrap().ignore_range = ignored;
        let mut bytes = vec![0; 301];
        disk.open_range(&id, item.length()?, 127, 428)?
            .read_exact(&mut bytes)?;
        assert_eq!(
            bytes,
            server.state.lock().unwrap().files[FILE].as_ref().unwrap()[127..428]
        );
    }
    {
        let mut state = server.state.lock().unwrap();
        state.ignore_range = false;
        state.wrong_range = true;
    }
    assert!(disk.open_range(&id, item.length()?, 0, 4096).is_err());
    server
        .state
        .lock()
        .unwrap()
        .files
        .get_mut(FILE)
        .unwrap()
        .as_mut()
        .unwrap()[0] ^= 0xff;
    assert!(disk.open_range(&id, item.length()?, 0, 4096).is_err());
    assert_eq!(server.state.lock().unwrap().downloads, 3);
    Ok(())
}

pub(crate) struct TestRoot(pub(crate) PathBuf);

impl TestRoot {
    pub(crate) fn new() -> Self {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("cf-tests");
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!("{}-{suffix}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = cloud::detach(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_for(timeout: Duration, condition: impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return Err("Timed out waiting for background sync".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn external_read(path: &Path) -> Vec<u8> {
    let output = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference='Stop'; $s=[IO.File]::OpenRead($env:YADCLIENT_TEST_FILE); try { $s.CopyTo([Console]::OpenStandardOutput()) } finally { $s.Dispose() }"])
        .env("YADCLIENT_TEST_FILE", path).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn explorer_property(path: &Path, property: &str) -> Result<u32> {
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", r#"
            $ErrorActionPreference = 'Stop'
            $path = $env:YADCLIENT_TEST_FILE
            $shell = New-Object -ComObject Shell.Application
            $folder = $shell.NameSpace([IO.Path]::GetDirectoryName($path))
            $item = $folder.ParseName([IO.Path]::GetFileName($path))
            if ($env:YADCLIENT_TEST_PROPERTY -eq 'System.StorageProviderState' -and $null -eq $item.ExtendedProperty('System.StorageProviderUIStatus')) { throw 'Empty Explorer status column' }
            $value = $item.ExtendedProperty($env:YADCLIENT_TEST_PROPERTY)
            if ($null -eq $value) { throw 'Missing file property' }
            [Console]::Write($value)
        "#])
        .env("YADCLIENT_TEST_FILE", path)
        .env("YADCLIENT_TEST_PROPERTY", property)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

fn check_explorer_drive(letter: char, label: &str) {
    use windows_sys::Win32::UI::Shell::{
        SHFILEINFOW, SHGFI_DISPLAYNAME, SHGFI_ICONLOCATION, SHGetFileInfoW,
    };
    let path = wide(drive::Drive::path(letter));
    let info = |flags| {
        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe {
                SHGetFileInfoW(
                    path.as_ptr(),
                    0,
                    &mut info,
                    size_of::<SHFILEINFOW>() as u32,
                    flags,
                )
            },
            0
        );
        let end = info
            .szDisplayName
            .iter()
            .position(|&unit| unit == 0)
            .unwrap();
        (
            String::from_utf16(&info.szDisplayName[..end]).unwrap(),
            info.iIcon,
        )
    };
    assert_eq!(info(SHGFI_DISPLAYNAME).0, format!("{label} ({letter}:)"));
    let (path, index) = info(SHGFI_ICONLOCATION);
    assert_eq!(
        format!("{path},{index}"),
        cloud::application_icon().unwrap().to_string_lossy()
    );
}

fn wait_for_explorer_state(path: &Path, expected: &[u32]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let state = explorer_property(path, "System.StorageProviderState")?;
        if expected.contains(&state) {
            return Ok(());
        }
        assert!(
            Instant::now() < deadline,
            "Expected {expected:?}, Explorer reported {state}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "registers a temporary NTFS folder with File Explorer"]
fn explorer_upgrades_a_legacy_root_and_reports_file_states() -> Result<()> {
    use windows::Storage::{Provider::StorageProviderSyncRootManager, StorageFolder};
    use windows_sys::Win32::Storage::CloudFilters::*;
    use windows_sys::core::{GUID, w};

    // Значения свойства System.StorageProviderState из Windows SDK (propkey.h).
    const ONLINE_ONLY: u32 = 1;
    const LOCAL: u32 = 2;
    const PINNED: u32 = 3;
    const PENDING_UPLOAD: u32 = 4;
    const PENDING: u32 = 10;

    let root = TestRoot::new();
    let store = TestRoot::new();
    let server = Server::new();
    let disk = server.disk();
    // Воспроизводим регистрацию предыдущей версии до появления записи в Проводнике.
    let context = b"YadClient/1/12345\0decafbad";
    let registration = CF_SYNC_REGISTRATION {
        StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: w!("YadClient"),
        ProviderVersion: w!("0.1.0"),
        ProviderId: GUID::from_u128(0xa734d8db_26e6_42da_ae99_a46d07a81a7c),
        SyncRootIdentity: context.as_ptr().cast(),
        SyncRootIdentityLength: context.len() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let policies = CF_SYNC_POLICIES {
        StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_FULL,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME
            | CF_INSYNC_POLICY_TRACK_FILE_READONLY_ATTRIBUTE,
        ..unsafe { std::mem::zeroed() }
    };
    let hr = unsafe {
        CfRegisterSyncRoot(
            wide(&root.0).as_ptr(),
            &registration,
            &policies,
            CF_REGISTER_FLAG_NONE,
        )
    };
    assert_eq!(hr, 0);
    let resource = disk.resource("disk:/untouched.txt")?.unwrap();
    cloud::create(&root.0, &resource.name, &resource)?;
    let projected = root.0.join(&resource.name);
    let original_file = cloud::location_id(&projected)?;
    let local = root.0.join("new.txt");
    fs::write(&local, b"local change")?;

    let connection = cloud::Connection::open(&fs::canonicalize(&root.0)?, disk, "12345")?;
    assert_eq!(cloud::binding(&root.0)?.unwrap().generation, "decafbad");
    assert_eq!(cloud::location_id(&projected)?, original_file);
    let folder = StorageFolder::GetFolderFromPathAsync(&root.0.as_os_str().into())?.join()?;
    let registration = StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&folder)?;
    let id = registration.Id()?;
    assert!(id.to_string().starts_with("YadClient!"));
    assert_eq!(registration.DisplayNameResource()?, folder.Name()?);
    assert!(registration.IconResource()?.to_string().ends_with(",-102"));
    wait_for_explorer_state(&projected, &[ONLINE_ONLY])?;
    wait_for_explorer_state(&local, &[PENDING_UPLOAD, PENDING])?;
    let original = external_read(&projected);
    assert!(!original.is_empty());
    wait_for_explorer_state(&projected, &[LOCAL])?;
    let mut sync = catalog::Sync::open(&root.0, store.0.clone(), "12345")?;
    sync.cycle(connection.disk())?;
    wait_for_explorer_state(&local, &[LOCAL])?;
    let set_cache = |flags: [&str; 2]| -> Result<()> {
        let output = Command::new("attrib.exe")
            .args(flags)
            .arg(&projected)
            .output()?;
        assert!(output.status.success() && output.stdout.is_empty());
        Ok(())
    };
    set_cache(["-P", "+U"])?;
    sync.cycle(connection.disk())?;
    wait_for_explorer_state(&projected, &[ONLINE_ONLY])?;
    set_cache(["-U", "+P"])?;
    sync.cycle(connection.disk())?;
    wait_for_explorer_state(&projected, &[PINNED])?;
    set_cache(["-P", "+U"])?;
    sync.cycle(connection.disk())?;
    wait_for_explorer_state(&projected, &[ONLINE_ONLY])?;
    assert_eq!(external_read(&projected), original);
    sync.cycle(connection.disk())?;
    wait_for_explorer_state(&projected, &[LOCAL])?;
    fs::write(&local, b"edited")?;
    wait_for_explorer_state(&local, &[PENDING_UPLOAD, PENDING])?;
    assert_eq!(sync.local_status()?.0, 1);
    drop(connection);
    let again = cloud::Connection::open(&root.0, server.disk(), "12345")?;
    assert_eq!(
        StorageProviderSyncRootManager::GetSyncRootInformationForFolder(&folder)?.Id()?,
        id
    );
    drop(again);
    // При переносе программы новая сборка должна исправить устаревший путь к значку.
    let registration = StorageProviderSyncRootManager::GetSyncRootInformationForId(&id)?;
    let icon = registration.IconResource()?;
    let old_icon = format!("{},0", std::env::current_exe()?.display()).into();
    registration.SetIconResource(&old_icon)?;
    StorageProviderSyncRootManager::Register(&registration)?;
    assert_eq!(
        StorageProviderSyncRootManager::GetSyncRootInformationForId(&id)?.IconResource()?,
        old_icon
    );
    let moved = cloud::Connection::open(&root.0, server.disk(), "12345")?;
    assert_eq!(
        StorageProviderSyncRootManager::GetSyncRootInformationForId(&id)?.IconResource()?,
        icon
    );
    assert_eq!(cloud::location_id(&projected)?, original_file);
    drop(moved);
    cloud::detach(&root.0)?;
    assert!(StorageProviderSyncRootManager::GetSyncRootInformationForId(&id).is_err());
    assert!(cloud::binding(&root.0)?.is_none());
    Ok(())
}

#[test]
fn async_disk_writes_finish_before_success_is_reported() -> Result<()> {
    let server = Server::new();
    server.state.lock().unwrap().async_writes = true;
    let scratch = TestRoot::new();
    let local = scratch.0.join("upload.txt");
    fs::write(&local, b"example")?;
    let disk = server.disk();
    disk.upload_new("disk:/a.txt", fs::File::open(local)?)?;
    disk.move_new("disk:/a.txt", "disk:/b.txt")?;
    let meta = disk.resource("disk:/b.txt")?.unwrap();
    disk.trash(&meta.path, meta.md5.as_deref())?;
    assert_eq!(server.state.lock().unwrap().completed_operations, 3);
    Ok(())
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn windows_opens_cloud_files_on_demand() -> Result<()> {
    let server = Server::new();
    let root = TestRoot::new();
    let store = TestRoot::new();
    let mut sync = catalog::Sync::open(&root.0, store.0.clone(), "12345")?;
    let path = root.0.join("Архив").join(LEAF);
    let folder = cloud::Connection::open(&root.0, server.disk(), "12345")?;
    sync.cycle(folder.disk())?;
    assert_eq!(fs::read_dir(&root.0)?.count(), 3);
    assert_eq!(fs::metadata(&path)?.len(), 700_003);
    assert!(!fs::metadata(&path)?.permissions().readonly());
    assert_eq!(external_read(&root.0.join("empty.txt")).len(), 0);
    assert_eq!(server.state.lock().unwrap().downloads, 0);
    let bytes = external_read(&path);
    assert_eq!(
        &bytes,
        server.state.lock().unwrap().files[FILE].as_ref().unwrap()
    );
    let downloads = server.state.lock().unwrap().downloads;
    assert!(downloads > 0);
    assert_eq!(external_read(&path), bytes);
    assert_eq!(server.state.lock().unwrap().downloads, downloads);
    drop(folder);
    assert!(cloud::Connection::open(&root.0, server.disk(), "other-account").is_err());
    let folder = cloud::Connection::open(&root.0, server.disk(), "12345")?;
    fs::write(root.0.join("local.txt"), b"keep")?;
    {
        let mut state = server.state.lock().unwrap();
        state.files.remove("disk:/untouched.txt");
        state
            .files
            .insert(FILE.into(), Some(b"second version".to_vec()));
        state.revision += 1;
        state.fail_listing = true;
    }
    assert!(sync.cycle(folder.disk()).is_err());
    assert!(root.0.join("untouched.txt").exists());
    server.state.lock().unwrap().fail_listing = false;
    sync.cycle(folder.disk())?;
    assert!(!root.0.join("untouched.txt").exists());
    assert_eq!(external_read(&path), b"second version");
    assert_eq!(fs::read(root.0.join("local.txt"))?, b"keep");
    assert_eq!(
        server.state.lock().unwrap().files["disk:/local.txt"].as_deref(),
        Some(&b"keep"[..])
    );
    drop(folder);
    cloud::detach(&root.0)?;
    Ok(())
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn windows_synchronizes_edits_moves_deletes_offline_writes_and_conflicts() -> Result<()> {
    let server = Server::new();
    let root = TestRoot::new();
    let store = TestRoot::new();
    let folder = cloud::Connection::open(&root.0, server.disk(), "12345")?;
    let disk = folder.disk();
    let mut sync = catalog::Sync::open(&root.0, store.0.clone(), "12345")?;
    let settle = |s: &mut catalog::Sync| -> Result<()> {
        for _ in 0..8 {
            if !s.cycle(disk)? {
                return Ok(());
            }
        }
        Err("Sync did not settle".into())
    };
    settle(&mut sync)?;
    let dir = root.0.join("Проект");
    fs::create_dir(&dir)?;
    let document = dir.join("track.txt");
    fs::write(&document, b"one")?;
    settle(&mut sync)?;
    assert_eq!(
        server.state.lock().unwrap().files["disk:/Проект/track.txt"].as_deref(),
        Some(&b"one"[..])
    );
    let temporary = dir.join("editor.tmp");
    fs::write(&temporary, b"two")?;
    journal::rename(&temporary, &document, true)?;
    server.state.lock().unwrap().fail_move = true;
    assert!(sync.cycle(disk).is_err());
    drop(sync);
    server.state.lock().unwrap().fail_move = false;
    let mut sync = catalog::Sync::open(&root.0, store.0.clone(), "12345")?;
    settle(&mut sync)?;
    assert_eq!(
        server.state.lock().unwrap().files["disk:/Проект/track.txt"].as_deref(),
        Some(&b"two"[..])
    );
    let next = root.0.join("Архив").join("Mixes");
    fs::rename(&dir, &next)?;
    settle(&mut sync)?;
    let old = next.join("track.txt");
    let new = next.join("final.txt");
    fs::rename(&old, &new)?;
    settle(&mut sync)?;
    let cloud_path = "disk:/Архив/Mixes/final.txt";
    assert_eq!(
        server.state.lock().unwrap().files[cloud_path].as_deref(),
        Some(&b"two"[..])
    );
    fs::write(&new, b"local edit")?;
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert(cloud_path.into(), Some(b"remote edit".to_vec()));
    settle(&mut sync)?;
    settle(&mut sync)?;
    assert_eq!(external_read(&new), b"remote edit");
    let copied = fs::read_dir(&next)?
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|f| f.file_name().to_string_lossy().starts_with("final ("))
        .expect("conflict copy");
    assert_eq!(external_read(&copied.path()), b"local edit");
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .files
            .values()
            .any(|v| v.as_deref() == Some(&b"local edit"[..]))
    );
    fs::remove_dir_all(&next)?;
    settle(&mut sync)?;
    let state = server.state.lock().unwrap();
    assert!(!state.files.contains_key(cloud_path));
    assert!(
        state
            .trash
            .iter()
            .any(|(path, data)| path == cloud_path && data.as_deref() == Some(&b"remote edit"[..]))
    );
    Ok(())
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn windows_reconciles_offline_deletions_and_remote_additions_after_restart() -> Result<()> {
    let server = Server::new();
    let root = TestRoot::new();
    let store = TestRoot::new();
    let open = || cloud::Connection::open(&root.0, server.disk(), "12345");
    let engine = || catalog::Sync::open(&root.0, store.0.clone(), "12345");
    let connection = open()?;
    engine()?.cycle(connection.disk())?;
    drop(connection);
    fs::remove_dir_all(root.0.join("Архив"))?;
    fs::remove_file(root.0.join("empty.txt"))?;
    fs::write(root.0.join("с ноутбука.txt"), b"offline")?;
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("disk:/Архив/добавлен.txt".into(), Some(b"phone".to_vec()));
    let connection = open()?;
    engine()?.cycle(connection.disk())?;
    assert_eq!(
        external_read(&root.0.join("Архив").join("добавлен.txt")),
        b"phone"
    );
    let state = server.state.lock().unwrap();
    assert!(!state.files.contains_key(FILE));
    assert!(!state.files.contains_key("disk:/empty.txt"));
    assert_eq!(
        state.files["disk:/с ноутбука.txt"].as_deref(),
        Some(&b"offline"[..])
    );
    Ok(())
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn windows_background_worker_detects_changes_and_uses_a_fresh_journal_after_detach() -> Result<()> {
    let server = Server::new();
    let root = TestRoot::new();
    let storage = TestRoot::new();
    let start = || {
        let mount = root.0.clone();
        let data = storage.0.clone();
        let disk = server.disk();
        std::thread::spawn(move || runtime::serve(&mount, false, disk, &data))
    };
    let wait = |condition: &dyn Fn() -> bool| wait_for(Duration::from_secs(15), condition);
    let worker = start();
    wait(&|| root.0.join(LEAF).exists() || root.0.join("Архив").join(LEAF).exists())?;
    let local = root.0.join("watch.txt");
    fs::write(&local, b"created in Explorer")?;
    wait(&|| {
        server
            .state
            .lock()
            .unwrap()
            .files
            .get("disk:/watch.txt")
            .and_then(Option::as_deref)
            == Some(&b"created in Explorer"[..])
    })?;
    runtime::stop(&root.0)?;
    worker.join().unwrap()?;
    let first = cloud::binding(&root.0)?.unwrap().generation;
    cloud::detach(&root.0)?;
    // Сохраняем номер каталога NTFS, очищая только созданные тестом файлы.
    for entry in fs::read_dir(&root.0)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    let worker = start();
    wait(&|| local.exists() && root.0.join("untouched.txt").exists())?;
    assert_ne!(first, cloud::binding(&root.0)?.unwrap().generation);
    runtime::stop(&root.0)?;
    worker.join().unwrap()?;
    assert!(server.state.lock().unwrap().trash.is_empty());
    Ok(())
}

#[test]
#[ignore = "reattaches a previously unregistered NTFS folder"]
fn reinstall_recovers_local_copies_without_deleting_online_files() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let server = Server::new();
    let root = TestRoot::new();
    let storage = TestRoot::new();
    for name in ["same", "local-edit", "remote-edit", "both", "lost-cache"] {
        server
            .state
            .lock()
            .unwrap()
            .files
            .insert(format!("disk:/{name}.txt"), Some(b"original".to_vec()));
    }
    let run = |mut current: Box<dyn FnMut()>| -> Result<()> {
        let stop = AtomicBool::new(false);
        let mut failure = None;
        runtime::serve_with(
            &root.0,
            false,
            server.disk(),
            &storage.0,
            &stop,
            None,
            |progress| {
                match progress {
                    runtime::Progress::Current => current(),
                    runtime::Progress::Retrying(error) => failure = Some(error),
                    _ => return,
                }
                stop.store(true, Ordering::Relaxed);
            },
        )?;
        failure.map_or(Ok(()), |error| Err(error.into()))
    };
    run(Box::new(|| {
        for name in ["same", "local-edit", "remote-edit", "both", "lost-cache"] {
            assert_eq!(
                external_read(&root.0.join(format!("{name}.txt"))),
                b"original"
            );
        }
    }))?;
    cloud::detach(&root.0)?;
    assert!(!root.0.join("untouched.txt").exists());
    fs::remove_file(root.0.join("lost-cache.txt"))?;
    fs::write(root.0.join("local-edit.txt"), b"mine")?;
    fs::write(root.0.join("both.txt"), b"my version")?;
    fs::write(root.0.join("created-offline.txt"), b"new file")?;
    {
        let mut remote = server.state.lock().unwrap();
        for name in ["remote-edit", "both"] {
            remote.files.insert(
                format!("disk:/{name}.txt"),
                Some(b"another device".to_vec()),
            );
        }
        remote.account = "different-account".into();
    }
    assert!(run(Box::new(|| {})).is_err());
    assert!(cloud::binding(&root.0)?.is_none());
    server.state.lock().unwrap().account = "12345".into();
    run(Box::new(|| {
        for (name, bytes) in [
            ("same", &b"original"[..]),
            ("local-edit", b"mine"),
            ("remote-edit", b"another device"),
            ("both", b"another device"),
            ("lost-cache", b"original"),
        ] {
            assert_eq!(external_read(&root.0.join(format!("{name}.txt"))), bytes);
        }
    }))?;
    let remote = server.state.lock().unwrap();
    assert_eq!(
        remote.files["disk:/created-offline.txt"].as_deref(),
        Some(&b"new file"[..])
    );
    assert_eq!(
        remote.files["disk:/local-edit.txt"].as_deref(),
        Some(&b"mine"[..])
    );
    assert_eq!(
        remote.files["disk:/untouched.txt"].as_deref(),
        Some(&b"cloud only"[..])
    );
    assert_eq!(
        remote
            .files
            .values()
            .filter(|v| v.as_deref() == Some(&b"my version"[..]))
            .count(),
        1
    );
    assert!(
        remote
            .trash
            .iter()
            .all(|(path, _)| path == "disk:/local-edit.txt")
    );
    Ok(())
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn windows_checks_remote_revision_and_recovers_when_it_is_missing() -> Result<()> {
    let server = Server::new();
    server.state.lock().unwrap().files.clear();
    let root = TestRoot::new();
    let storage = TestRoot::new();
    let mount = root.0.clone();
    let data = storage.0.clone();
    let disk = server.disk();
    let worker = std::thread::spawn(move || runtime::serve(&mount, false, disk, &data));
    let timeout = Duration::from_secs(35);
    let result = (|| -> Result<()> {
        // Между первым и третьим запросами ревизии дерево прочитано ровно один раз.
        wait_for(timeout, || {
            server.state.lock().unwrap().revision_checks >= 3
        })?;
        {
            let mut state = server.state.lock().unwrap();
            assert_eq!(state.pages, [0]);
            state
                .files
                .insert("disk:/phone.txt".into(), Some(b"phone".to_vec()));
            state.revision += 1;
        }
        let file = root.0.join("phone.txt");
        wait_for(timeout, || file.exists())?;
        assert_eq!(server.state.lock().unwrap().downloads, 0);
        {
            let mut state = server.state.lock().unwrap();
            state.files.remove("disk:/phone.txt");
            state.omit_revision = true;
        }
        wait_for(timeout, || !file.exists())?;
        Ok(())
    })();
    runtime::stop(&root.0)?;
    worker.join().unwrap()?;
    result
}

#[test]
#[ignore = "registers a temporary NTFS folder with Windows Cloud Files"]
fn desktop_worker_reports_sync_and_pauses_cleanly() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let server = Server::new();
    let root = TestRoot::new();
    let storage = TestRoot::new();
    let (sender, receiver) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    let mount = root.0.clone();
    let data = storage.0.clone();
    let disk = server.disk();
    let worker = std::thread::spawn(move || {
        runtime::serve_with(&mount, true, disk, &data, &signal, None, |state| {
            sender.send(state).unwrap()
        })
    });
    for expected in [
        runtime::Progress::Connecting,
        runtime::Progress::Syncing,
        runtime::Progress::Current,
    ] {
        assert_eq!(receiver.recv_timeout(Duration::from_secs(15))?, expected);
    }
    cancel.store(true, Ordering::Relaxed);
    worker.join().unwrap()?;
    assert!(root.0.join("Архив").join(LEAF).exists());
    assert!(server.state.lock().unwrap().trash.is_empty());
    Ok(())
}

#[test]
#[ignore = "mounts a temporary drive and registers temporary NTFS sync roots"]
fn desktop_mounts_files_on_demand_and_switches_only_clean_roots() -> Result<()> {
    use settings::{MountMode, Settings};
    use std::sync::atomic::{AtomicBool, Ordering};
    let server = Server::new();
    let first = TestRoot::new();
    let second = TestRoot::new();
    let storage = TestRoot::new();
    let letter = drive::preferred();
    let before = Settings {
        folder: first.0.clone(),
        resume: false,
        language: None,
        mode: MountMode::Folder,
        letter,
        previous: None,
        drive_label: None,
    };
    let mut desired = before.clone();
    desired.mode = MountMode::Drive;
    let alias = drive::Drive::path(letter);
    let stop = AtomicBool::new(false);
    let mut wrote = false;
    let remote_file = PathBuf::from("Архив").join(LEAF);
    runtime::desktop_session(
        &before,
        desired.clone(),
        server.disk(),
        &storage.0,
        &stop,
        || {},
        |state| {
            if state != runtime::Progress::Current {
                return;
            }
            if wrote {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            assert!(drive::Drive::attached(letter));
            check_explorer_drive(letter, "drive.test");
            assert_eq!(
                cloud::location_id(&alias).unwrap(),
                cloud::location_id(&first.0).unwrap()
            );
            assert_eq!(server.state.lock().unwrap().downloads, 0);
            // Корень диска должен открываться через оболочку, включая свойства файлов первого уровня.
            let top = alias.join("untouched.txt");
            let flags = explorer_property(&top, "System.FilePlaceholderStatus").unwrap();
            assert_ne!(flags & 8, 0);
            assert_eq!(flags & 2, 0);
            assert_eq!(external_read(&top), b"cloud only");
            assert_ne!(
                explorer_property(&top, "System.FilePlaceholderStatus").unwrap() & 2,
                0
            );
            wait_for_explorer_state(&first.0.join(&remote_file), &[1]).unwrap();
            assert_eq!(
                external_read(&alias.join(&remote_file)),
                server.state.lock().unwrap().files[FILE].clone().unwrap()
            );
            wait_for_explorer_state(&first.0.join(&remote_file), &[2]).unwrap();
            fs::write(alias.join("from-drive.txt"), b"through the drive").unwrap();
            wrote = true;
        },
    )?;
    assert!(drive::available(letter));
    assert_eq!(
        server.state.lock().unwrap().files["disk:/from-drive.txt"].as_deref(),
        Some(&b"through the drive"[..])
    );
    let read = || -> Result<Settings> {
        Ok(serde_json::from_slice(&fs::read(
            storage.0.join("desktop.json"),
        )?)?)
    };
    let old = read()?;
    assert_eq!(old.folder, first.0);
    assert_eq!(old.drive_label.as_ref().unwrap().label, "drive.test");
    // При повторном запуске имя и значок доступны ещё до первого ответа Яндекса.
    let offline_stop = AtomicBool::new(false);
    runtime::desktop_session(
        &old,
        old.clone(),
        server.disk(),
        &storage.0,
        &offline_stop,
        || {},
        |state| {
            if state == runtime::Progress::Connecting {
                check_explorer_drive(letter, "drive.test");
                offline_stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        },
    )?;
    assert!(drive::available(letter));
    let attempt = |path: &Path, mode: MountMode, letter: char| -> Result<()> {
        let next = Settings {
            folder: path.to_owned(),
            mode,
            letter,
            ..old.clone()
        };
        let stop = AtomicBool::new(false);
        runtime::desktop_session(
            &old,
            next,
            server.disk(),
            &storage.0,
            &stop,
            || {},
            |state| {
                if state == runtime::Progress::Current {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        )
    };
    assert!(attempt(&first.0.join("nested"), MountMode::Folder, letter).is_err());
    assert!(!first.0.join("nested").exists());
    assert!(attempt(&second.0, MountMode::Drive, 'C').is_err());
    fs::write(second.0.join("keep.txt"), b"separate")?;
    assert!(attempt(&second.0, MountMode::Folder, letter).is_err());
    assert_eq!(fs::read(second.0.join("keep.txt"))?, b"separate");
    fs::remove_file(second.0.join("keep.txt"))?;
    fs::write(first.0.join("offline.txt"), b"pending")?;
    assert!(attempt(&second.0, MountMode::Folder, letter).is_err());
    assert_eq!(read()?.folder, first.0);
    assert!(cloud::binding(&first.0)?.is_some());
    assert!(cloud::binding(&second.0)?.is_none());
    fs::remove_file(first.0.join("offline.txt"))?;
    attempt(&second.0, MountMode::Folder, letter)?;
    assert_eq!(read()?.folder, second.0);
    assert!(read()?.previous.is_none());
    assert!(cloud::binding(&first.0)?.is_none());
    assert!(cloud::binding(&second.0)?.is_some());
    assert_eq!(
        fs::read(first.0.join("from-drive.txt"))?,
        b"through the drive"
    );
    assert!(second.0.join("from-drive.txt").exists());
    assert!(drive::available(letter));
    assert!(server.state.lock().unwrap().trash.is_empty());
    // После аварийного выхода следующий запуск снимает только ссылки этой установки.
    let disconnected = drive::Drive::mount(letter, &second.0, "test-recovery")?;
    disconnected.set_label("updated-login")?;
    check_explorer_drive(letter, "updated-login");
    std::mem::forget(disconnected);
    drive::cleanup_for(Provider::Yandex)?;
    assert!(drive::available(letter));
    let name = format!("{letter}:");
    assert!(
        Command::new("subst")
            .arg(&name)
            .arg(&second.0)
            .status()?
            .success()
    );
    let refused = drive::Drive::mount(letter, &first.0, "test-occupied").is_err();
    let cleanup = drive::cleanup_for(Provider::Yandex);
    let preserved = cloud::location_id(&alias);
    assert!(
        Command::new("subst")
            .args([&name, "/D"])
            .status()?
            .success()
    );
    assert!(refused);
    cleanup?;
    assert_eq!(preserved?, cloud::location_id(&second.0)?);
    Ok(())
}
