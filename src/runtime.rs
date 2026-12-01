use crate::{
    Result, catalog,
    cloud::Connection,
    credentials,
    disk::Disk,
    i18n::{Language, Text},
    wide,
};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::{Console::*, Registry::*, Threading::*};
use windows_sys::core::w;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
const AUTO_RUN: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const REVISION_POLL_SECONDS: u32 = 15;
const FALLBACK_SCAN_SECONDS: u32 = 60;
const FULL_SCAN_INTERVAL: Duration = Duration::from_secs(15 * 60);

unsafe extern "system" fn interrupt(event: u32) -> BOOL {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        INTERRUPTED.store(true, Ordering::Relaxed);
        return TRUE;
    }
    FALSE
}

fn event_name(path: &Path) -> Vec<u16> {
    let mut hash = DefaultHasher::new();
    path.as_os_str()
        .to_string_lossy()
        .to_uppercase()
        .hash(&mut hash);
    wide(format!("Local\\YadClient-{:016x}", hash.finish()))
}

struct StopEvent<'a>(OwnedHandle, &'a AtomicBool);
impl<'a> StopEvent<'a> {
    fn new(path: &Path, cancelled: &'a AtomicBool) -> Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, event_name(path).as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        if existed {
            return Err(Text::AlreadyConnected.into());
        }
        Ok(Self(owned, cancelled))
    }

    fn wait(&self, seconds: u32) -> bool {
        for _ in 0..seconds {
            if self.stopped()
                || unsafe { WaitForSingleObject(self.0.as_raw_handle(), 1000) } == WAIT_OBJECT_0
            {
                return true;
            }
        }
        self.stopped()
    }

    fn stopped(&self) -> bool {
        self.1.load(Ordering::Relaxed)
            || INTERRUPTED.load(Ordering::Relaxed)
            || unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } == WAIT_OBJECT_0
    }
}

pub fn stop(path: &Path) -> Result<()> {
    let name = event_name(&fs::canonicalize(path)?);
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, name.as_ptr()) };
    if handle.is_null() {
        return Err(format!("Provider is not running: {}", io::Error::last_os_error()).into());
    }
    let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    if unsafe { SetEvent(owned.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn run(path: &Path, reconnect: bool) -> Result<()> {
    let disk = Disk::new(&credentials::read()?)?;
    serve(path, reconnect, disk, &storage()?)
}

pub fn open_desktop() -> Result<()> {
    let exe = std::env::current_exe()?.with_file_name("yadclient-gui.exe");
    Command::new(exe).spawn()?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Connecting,
    Syncing,
    Current,
    Retrying(String),
}

pub fn run_observed(
    path: &Path,
    cancelled: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<()> {
    let disk = Disk::new(&credentials::read()?)?;
    serve_with(path, true, disk, &storage()?, cancelled, report)
}

fn storage() -> Result<PathBuf> {
    let data = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
    Ok(fs::canonicalize(data)?.join("YadClient"))
}

fn state_directory(
    root: &Path,
    storage: &Path,
    binding: &crate::cloud::Binding,
) -> Result<PathBuf> {
    let (id, volume) = crate::cloud::location_id(root)?;
    let mut name = format!("{volume:08x}-{id:016x}");
    if !binding.generation.is_empty() {
        name.push('-');
        name.push_str(&binding.generation);
    }
    Ok(storage.join("state").join(name))
}

pub fn status(path: &Path, language: Language) -> Result<()> {
    let path = fs::canonicalize(path)?;
    let binding = crate::cloud::binding(&path)?.ok_or(Text::NotConnected)?;
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, event_name(&path).as_ptr()) };
    let running = if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
            return Err(error.into());
        }
        false
    } else {
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        true
    };
    let sync = catalog::Sync::open(
        &path,
        state_directory(&path, &storage()?, &binding)?,
        &binding.account,
    )?;
    let (pending, upload, skipped) = sync.local_status()?;
    println!(
        "{}: {}",
        language.text(Text::Running),
        language.text(if running { Text::Yes } else { Text::No })
    );
    println!("{}: {pending}", language.text(Text::Pending));
    println!("{}: {skipped}", language.text(Text::Skipped));
    if let Some(key) = upload {
        println!("{}: {}", language.text(Text::QueuedUpload), key.display());
    }
    Ok(())
}

pub fn serve(path: &Path, reconnect: bool, disk: Disk, storage: &Path) -> Result<()> {
    serve_with(
        path,
        reconnect,
        disk,
        storage,
        &AtomicBool::new(false),
        |_| {},
    )
}

pub(crate) fn serve_with(
    path: &Path,
    reconnect: bool,
    disk: Disk,
    storage: &Path,
    cancelled: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<()> {
    fs::create_dir_all(path)?;
    let path = fs::canonicalize(path)?;
    let stop = StopEvent::new(&path, cancelled)?;
    unsafe {
        SetConsoleCtrlHandler(Some(interrupt), TRUE);
    }
    let account = loop {
        if stop.stopped() {
            return Ok(());
        }
        report(Progress::Connecting);
        match disk.account_id() {
            Ok(id) => break id,
            Err(error) if reconnect => {
                eprintln!("Cannot connect to Disk API: {error}");
                report(Progress::Retrying(error.to_string()));
                if stop.wait(30) {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    };
    let mount_key = std::path::PathBuf::from(path.to_string_lossy().to_uppercase());
    let storage_key = std::path::PathBuf::from(storage.to_string_lossy().to_uppercase());
    if mount_key.starts_with(&storage_key) || storage_key.starts_with(&mount_key) {
        return Err("Choose a folder separate from the client state directory".into());
    }
    if stop.stopped() {
        return Ok(());
    }
    let connection = Connection::open(&path, disk, &account)?;
    let state_dir = state_directory(&path, storage, &connection.binding)?;
    let mut sync = catalog::Sync::open(&path, state_dir, &account)?;
    let changes = Changes::new(&path)?;
    println!("Cloud folder connected: {}", path.display());
    let mut verified_revision = None;
    let mut full_scan_due = Instant::now();
    let mut sync_required = true;
    while !stop.stopped() {
        // Ревизия, прочитанная перед обходом, не скроет параллельное изменение в облаке.
        // Если сервер не отдаёт это поле, синхронизация по-прежнему работает по каталогу.
        let revision = connection.disk().revision().unwrap_or(None);
        let mut delay = if revision.is_some() {
            REVISION_POLL_SECONDS
        } else {
            FALLBACK_SCAN_SECONDS
        };
        if sync_required
            || revision.is_none()
            || revision != verified_revision
            || Instant::now() >= full_scan_due
        {
            report(Progress::Syncing);
            match sync.cycle_until(connection.disk(), || stop.stopped()) {
                Ok(true) => {
                    sync_required = true;
                    continue;
                }
                Ok(false) => {
                    if !stop.stopped() {
                        report(Progress::Current);
                    }
                    verified_revision = revision;
                    full_scan_due = Instant::now() + FULL_SCAN_INTERVAL;
                    sync_required = false;
                }
                Err(error) => {
                    eprintln!("Sync will retry: {error}");
                    report(Progress::Retrying(error.to_string()));
                    sync_required = true;
                    delay = 10;
                }
            }
        }
        sync_required |= changes.wait(&stop, delay)?;
    }
    Ok(())
}

struct Changes(HANDLE);
impl Changes {
    fn new(path: &Path) -> Result<Self> {
        let handle = unsafe {
            FindFirstChangeNotificationW(
                wide(path).as_ptr(),
                TRUE,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(handle))
    }

    fn wait(&self, stop: &StopEvent, seconds: u32) -> Result<bool> {
        let handles = [stop.0.as_raw_handle(), self.0];
        for _ in 0..seconds {
            if stop.stopped() {
                return Ok(false);
            }
            match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, 1000) } {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 => return Ok(false),
                result if result == WAIT_OBJECT_0 + 1 => {
                    // Редакторы часто сохраняют через несколько изменений подряд.
                    std::thread::sleep(Duration::from_millis(200));
                    if unsafe { FindNextChangeNotification(self.0) } == 0 {
                        return Err(io::Error::last_os_error().into());
                    }
                    return Ok(true);
                }
                _ => return Err(io::Error::last_os_error().into()),
            }
        }
        Ok(false)
    }
}
impl Drop for Changes {
    fn drop(&mut self) {
        unsafe {
            FindCloseChangeNotification(self.0);
        }
    }
}

pub fn background(path: &Path) -> Result<()> {
    let state = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
    let directory = Path::new(&state).join("YadClient");
    fs::create_dir_all(&directory)?;
    let log_path = directory.join("client.log");
    let truncate = fs::metadata(&log_path).is_ok_and(|f| f.len() > 2 * 1024 * 1024);
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(truncate)
        .append(!truncate)
        .open(log_path)?;
    Command::new(std::env::current_exe()?)
        .arg("serve")
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    Ok(())
}

pub fn autostart(path: Option<&Path>) -> Result<()> {
    let result = if let Some(path) = path {
        let executable = std::env::current_exe()?;
        let path = std::path::absolute(path)?;
        let mut command = OsString::from("\"");
        command.push(executable);
        command.push("\" background \"");
        command.push(path.as_os_str());
        // Закрывающая кавычка после обратной косой черты меняет разбор аргумента.
        if path.as_os_str().to_string_lossy().ends_with('\\') {
            command.push("\\");
        }
        command.push("\"");
        let value = wide(command);
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                AUTO_RUN,
                w!("YadClient"),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, AUTO_RUN, w!("YadClient")) }
    };
    if result != ERROR_SUCCESS && !(path.is_none() && result == ERROR_FILE_NOT_FOUND) {
        return Err(io::Error::from_raw_os_error(result as i32).into());
    }
    Ok(())
}
