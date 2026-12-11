#[cfg(test)]
use crate::provider::CloudStorage;
use crate::{
    Provider, Result, catalog, cloud,
    i18n::{Language, Text},
    settings::{DriveLabel, PreviousRoot, Settings},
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
use std::time::{Duration, Instant, SystemTime};
use windows_sys::Win32::Foundation::*;
#[cfg(test)]
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::{Console::*, Registry::*, Threading::*};
use windows_sys::core::w;

#[cfg(test)]
use crate::{
    cloud::Connection,
    disk::{Disk, User},
    drive::Drive,
    settings::MountMode,
};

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

#[cfg(test)]
pub fn stop(path: &Path) -> Result<()> {
    signal_stop(&fs::canonicalize(path)?)
}

fn signal_stop(path: &Path) -> Result<()> {
    let name = event_name(path);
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

fn ready_event(parent: u32) -> Vec<u16> {
    wide(format!("Local\\YadClient.BackgroundReady.{parent}"))
}

pub fn run(provider: Provider, letter: char, reconnect: bool, parent: Option<u32>) -> Result<()> {
    let _instance = crate::instance::Instance::profile(provider)?.claim_console()?;
    crate::drive::cleanup_for(provider)?;
    let settings = Settings {
        letter,
        ..Settings::load_for(provider)?
    };
    run_volume(
        provider,
        settings,
        &AtomicBool::new(false),
        reconnect,
        parent,
        || {},
        |_| {},
    )
}

fn signal_ready(parent: Option<u32>) -> Result<()> {
    if let Some(pid) = parent {
        let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, ready_event(pid).as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub fn open_desktop(provider: Provider) -> Result<()> {
    for cloud in Provider::ALL {
        if crate::instance::Instance::profile(cloud)?.console_running()? {
            return Err(Text::AppRunning.into());
        }
    }
    let exe = std::env::current_exe()?.with_file_name("yadclient-gui.exe");
    let mut command = Command::new(exe);
    if let Some(argument) = provider.module().command {
        command.arg(argument);
    }
    command.spawn()?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Connecting,
    Syncing,
    Current,
    Retrying(String),
    DeleteFailed(String),
}

fn storage() -> Result<PathBuf> {
    storage_for(Provider::Yandex)
}

fn storage_for(provider: Provider) -> Result<PathBuf> {
    let data = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
    Ok(provider.directory_in(&fs::canonicalize(data)?))
}

#[cfg(test)]
fn canonical_destination(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(Text::FolderRequired.into());
    }
    let path = std::path::absolute(path)?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(base) => {
                let rest = path.strip_prefix(ancestor)?;
                return Ok(if rest.as_os_str().is_empty() {
                    base
                } else {
                    base.join(rest)
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(Text::DirectoryRequired.into())
}

#[cfg(test)]
fn overlaps(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| PathBuf::from(p.as_os_str().to_string_lossy().to_uppercase());
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

impl PreviousRoot {
    fn inspect(&self, storage: &Path) -> Result<bool> {
        if !self.path.try_exists()? {
            return Ok(false);
        }
        let Some(binding) = cloud::binding(&self.path)? else {
            return Ok(false);
        };
        if binding.account != self.account || binding.generation != self.generation {
            return Ok(false);
        }
        let state = state_directory(&self.path, storage, &binding)?;
        let sync = catalog::Sync::open(&self.path, state, &self.account)?;
        if sync.local_status()? != (0, None, 0) {
            return Err(Text::FolderPending.into());
        }
        Ok(true)
    }

    fn retire(&self, storage: &Path) -> Result<()> {
        if self.inspect(storage)? {
            cloud::detach(&self.path)?;
        }
        Ok(())
    }
}

pub fn run_desktop(
    provider: Provider,
    settings: Settings,
    cancelled: &AtomicBool,
    ready: impl FnMut(),
    report: impl FnMut(Progress),
) -> Result<()> {
    run_volume(provider, settings, cancelled, true, None, ready, report)
}

fn run_volume(
    provider: Provider,
    settings: Settings,
    cancelled: &AtomicBool,
    reconnect: bool,
    parent: Option<u32>,
    mut ready: impl FnMut(),
    mut report: impl FnMut(Progress),
) -> Result<()> {
    let storage = storage_for(provider)?;
    let disk = (provider.module().session)()?;
    let stop = StopEvent::new(&storage, cancelled)?;
    if !crate::drive::available(settings.letter) {
        return Err(Text::DriveOccupied.into());
    }
    signal_ready(parent)?;
    unsafe {
        SetConsoleCtrlHandler(Some(interrupt), TRUE);
    }
    let user = loop {
        if stop.stopped() {
            return Ok(());
        }
        report(Progress::Connecting);
        match disk.user() {
            Ok(user) => break user,
            Err(e) if reconnect && !matches!(e.downcast_ref::<Text>(), Some(Text::MailAccess)) => {
                report(Progress::Retrying(e.to_string()));
                if stop.wait(10) {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    };
    if provider == Provider::Yandex
        && let Some(old) = &settings.previous
    {
        if old.account != user.uid {
            return Err(Text::FolderBelongsToOtherAccount.into());
        }
        let _lock = StopEvent::new(&old.path, cancelled)?;
        old.retire(&storage)?;
    }
    if provider == Provider::Yandex
        && !settings.folder.as_os_str().is_empty()
        && settings.folder.try_exists()?
        && cloud::installed_registration(&settings.folder)?
        && let Some(binding) = cloud::binding(&settings.folder)?
    {
        if binding.account != user.uid {
            return Err(Text::FolderBelongsToOtherAccount.into());
        }
        let old = PreviousRoot {
            path: fs::canonicalize(&settings.folder)?,
            account: binding.account,
            generation: binding.generation,
        };
        let _lock = StopEvent::new(&old.path, cancelled)?;
        old.retire(&storage)?;
    }
    let volume = crate::volume::Volume::new(disk, &user.uid, user.drive_label(), &storage)?;
    volume.serve(
        settings.letter,
        |seconds| stop.wait(seconds),
        || {
            Settings::update(provider, |saved| {
                saved.previous = None;
                saved.folder.clear();
                saved.letter = settings.letter;
                saved.drive_label = Some(DriveLabel {
                    account: user.uid.clone(),
                    label: user.drive_label().to_owned(),
                });
                saved.resume = true;
            })?;
            ready();
            Ok(())
        },
        &mut report,
    )
}

#[cfg(test)]
pub(crate) fn desktop_session(
    previous: &Settings,
    mut requested: Settings,
    disk: Disk,
    storage: &Path,
    cancelled: &AtomicBool,
    mut ready: impl FnMut(),
    report: impl FnMut(Progress),
) -> Result<()> {
    let path = canonical_destination(&requested.folder)?;
    if path.parent().is_none() || overlaps(&path, storage) {
        return Err(Text::FolderOverlap.into());
    }
    // Завершаем прерванную смену папки только для того же поколения регистрации.
    if let Some(old) = &previous.previous
        && old.path != path
    {
        let _lock = StopEvent::new(&old.path, cancelled)?;
        old.retire(storage)?;
        let mut recovered = previous.clone();
        recovered.previous = None;
        recovered.save_in(storage)?;
    }
    requested.previous = None;
    let current = if previous.folder.try_exists()? {
        let original = fs::canonicalize(&previous.folder)?;
        if original != path {
            cloud::binding(&original)?.map(|b| PreviousRoot {
                path: original,
                account: b.account,
                generation: b.generation,
            })
        } else {
            None
        }
    } else {
        None
    };
    let mut old_lock = if let Some(old) = &current {
        if overlaps(&old.path, &path) {
            return Err(Text::FolderOverlap.into());
        }
        let lock = StopEvent::new(&old.path, cancelled)?;
        old.inspect(storage)?;
        Some(lock)
    } else {
        None
    };
    // Перед созданием каталога проверяем его ближайшего существующего родителя.
    if !path.try_exists()? {
        for parent in path.ancestors().skip(1) {
            if parent.try_exists()? {
                if cloud::binding(parent)?.is_some() {
                    return Err(Text::InsideCloudFolder.into());
                }
                break;
            }
        }
    }
    fs::create_dir_all(&path)?;
    let stop = StopEvent::new(&path, cancelled)?;
    let existing = cloud::binding(&path)?;
    if existing.is_some() && requested.mode == MountMode::Drive {
        // После аварийного выхода старая буква могла уже перейти другому устройству.
        cloud::restore_presentation(&path)?;
    }
    let mut drive = None;
    if requested.mode == MountMode::Drive {
        if !crate::drive::available(requested.letter) {
            return Err(Text::DriveOccupied.into());
        }
        if let Some(binding) = &existing
            && current.is_none()
        {
            let cached = requested
                .drive_label
                .as_ref()
                .filter(|label| label.account == binding.account);
            drive = Some(Drive::mount(
                requested.letter,
                &path,
                cached.map_or("YadClient", |entry| &entry.label),
            )?);
        }
    }
    let mut committed = false;
    let result = serve_session(
        &path,
        true,
        disk,
        storage,
        &stop,
        |user| {
            if let Some(old) = &current {
                old.inspect(storage)?;
            }
            let label = user.drive_label();
            if let Some(drive) = &drive {
                drive.set_label(label)?;
            } else if requested.mode == MountMode::Drive {
                drive = Some(Drive::mount(requested.letter, &path, label)?);
            }
            requested.drive_label = Some(DriveLabel {
                account: user.uid.clone(),
                label: label.to_owned(),
            });
            requested.resume = true;
            requested.previous = current.clone();
            requested.save_in(storage)?;
            committed = true;
            if let Some(old) = &current {
                if let Err(error) = old.retire(storage) {
                    previous.save_in(storage)?;
                    committed = false;
                    return Err(error);
                }
                requested.previous = None;
                requested.save_in(storage)?;
            }
            drop(old_lock.take());
            ready();
            Ok(())
        },
        report,
    );
    if !committed
        && existing.is_none()
        && fs::read_dir(&path)?.next().is_none()
        && cloud::binding(&path)?.is_some()
    {
        cloud::detach(&path)?;
    }
    result
}

fn root_key(root: &Path) -> Result<String> {
    let (id, volume) = cloud::location_id(root)?;
    Ok(format!("{volume:08x}-{id:016x}"))
}

fn state_directory(
    root: &Path,
    storage: &Path,
    binding: &crate::cloud::Binding,
) -> Result<PathBuf> {
    let mut name = root_key(root)?;
    if !binding.generation.is_empty() {
        name.push('-');
        name.push_str(&binding.generation);
    }
    Ok(storage.join("state").join(name))
}

#[cfg(test)]
fn recover_detached(root: &Path, storage: &Path, account: &str) -> Result<String> {
    let prefix = root_key(root)?;
    let directory = storage.join("state");
    if !directory.try_exists()? {
        return Err(Text::EmptyFolderRequired.into());
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        let generation = match suffix.strip_prefix('-') {
            Some(id) if !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()) => id,
            None if suffix.is_empty() => "",
            _ => continue,
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let catalog = entry.path().join("catalog.json");
        if catalog.try_exists()? {
            candidates.push((
                catalog.metadata()?.modified()?,
                entry.path(),
                generation.to_owned(),
            ));
        }
    }
    candidates.sort_unstable();
    let (time, directory, generation) = candidates.pop().ok_or(Text::EmptyFolderRequired)?;
    if candidates.last().is_some_and(|other| other.0 == time) {
        return Err("Cannot identify the last synchronization journal for this folder".into());
    }
    crate::journal::Journal::recover(directory, account)?;
    Ok(generation)
}

pub fn stop_volume(provider: Provider) -> Result<()> {
    let path = storage_for(provider)?;
    signal_stop(&path)
}

pub fn volume_status(provider: Provider, language: Language) -> Result<()> {
    let state = storage_for(provider)?;
    let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, event_name(&state).as_ptr()) };
    let running = !raw.is_null();
    if running {
        drop(unsafe { OwnedHandle::from_raw_handle(raw) });
    } else if io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
        return Err(io::Error::last_os_error().into());
    }
    let settings = Settings::load_for(provider)?;
    let pending = match settings.drive_label {
        Some(user) => crate::volume::pending_count(&state, &user.account)?,
        None => 0,
    };
    println!(
        "{}: {}",
        language.text(Text::Running),
        language.text(if running { Text::Yes } else { Text::No })
    );
    println!("{}: {pending}", language.text(Text::Pending));
    println!("{}: {}:", language.text(Text::DriveLetter), settings.letter);
    Ok(())
}

#[cfg(test)]
pub fn serve(path: &Path, reconnect: bool, disk: Disk, storage: &Path) -> Result<()> {
    serve_with(
        path,
        reconnect,
        disk,
        storage,
        &AtomicBool::new(false),
        None,
        |_| {},
    )
}

#[cfg(test)]
pub(crate) fn serve_with(
    path: &Path,
    reconnect: bool,
    disk: Disk,
    storage: &Path,
    cancelled: &AtomicBool,
    parent: Option<u32>,
    report: impl FnMut(Progress),
) -> Result<()> {
    fs::create_dir_all(path)?;
    let path = fs::canonicalize(path)?;
    let stop = StopEvent::new(&path, cancelled)?;
    signal_ready(parent)?;
    serve_session(&path, reconnect, disk, storage, &stop, |_| Ok(()), report)
}

#[cfg(test)]
fn serve_session(
    path: &Path,
    reconnect: bool,
    disk: Disk,
    storage: &Path,
    stop: &StopEvent<'_>,
    ready: impl FnOnce(&User) -> Result<()>,
    mut report: impl FnMut(Progress),
) -> Result<()> {
    unsafe {
        SetConsoleCtrlHandler(Some(interrupt), TRUE);
    }
    let account = loop {
        if stop.stopped() {
            return Ok(());
        }
        report(Progress::Connecting);
        match disk.user() {
            Ok(user) => break user,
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
    if overlaps(path, storage) {
        return Err("Choose a folder separate from the client state directory".into());
    }
    if stop.stopped() {
        return Ok(());
    }
    let connection = Connection::open_with_recovery(path, disk, &account.uid, || {
        recover_detached(path, storage, &account.uid)
    })?;
    let state_dir = state_directory(path, storage, &connection.binding)?;
    let mut sync = catalog::Sync::open(path, state_dir, &account.uid)?;
    let changes = Changes::new(path)?;
    if stop.stopped() {
        return Ok(());
    }
    ready(&account)?;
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
        sync_required |= changes.wait(stop, delay)?;
    }
    Ok(())
}

#[cfg(test)]
struct Changes(HANDLE);
#[cfg(test)]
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
#[cfg(test)]
impl Drop for Changes {
    fn drop(&mut self) {
        unsafe {
            FindCloseChangeNotification(self.0);
        }
    }
}

// A migration staged this boot only runs on the next boot. The worker leaves
// the original timestamp intact, then removes the marker when its attempt ends.
pub(crate) fn pending_driver_at_logon() -> Option<PathBuf> {
    let marker = crate::driver_stage_path::directory().ok()?.join("pending");
    let uptime = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    let boot = SystemTime::now().checked_sub(Duration::from_millis(uptime))?;
    marker_predates_boot(&marker, boot).then_some(marker)
}

fn marker_predates_boot(marker: &Path, boot: SystemTime) -> bool {
    fs::metadata(marker)
        .and_then(|file| file.modified())
        .is_ok_and(|modified| modified <= boot)
}

pub fn background(provider: Provider, letter: char) -> Result<()> {
    // Older releases placed this same "background X:" command in the Run key.
    // Keep explicit "run", GUI Connect, and other background letters available.
    if let Some(marker) = pending_driver_at_logon()
        && let Some(command) = startup_command(provider)?
        && background_letter(provider, &command)? == Some(letter)
    {
        let deadline = Instant::now() + Duration::from_secs(120);
        while marker.is_file() {
            if Instant::now() >= deadline {
                return Err(Text::WaitingForDriver.into());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let instance = crate::instance::Instance::profile(provider)?;
    if instance.running()? {
        return Err(Text::AppRunning.into());
    }
    let directory = provider.directory()?;
    fs::create_dir_all(&directory)?;
    let log_path = directory.join("client.log");
    let truncate = fs::metadata(&log_path).is_ok_and(|f| f.len() > 2 * 1024 * 1024);
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(truncate)
        .append(!truncate)
        .open(log_path)?;
    let pid = std::process::id();
    let raw = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ready_event(pid).as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let ready = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut command = Command::new(std::env::current_exe()?);
    if let Some(argument) = provider.module().command {
        command.arg(argument);
    }
    let child = command
        .arg("serve")
        .arg(format!("{letter}:"))
        .arg(pid.to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    let handles = [ready.as_raw_handle(), child.as_raw_handle()];
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, 15000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_FAILED => Err(io::Error::last_os_error().into()),
        _ if instance.running()? => Err(Text::AppRunning.into()),
        _ => Err(Text::BackgroundFailed.into()),
    }
}

pub fn autostart(provider: Provider, letter: Option<char>) -> Result<()> {
    if gui_startup_enabled()? {
        Settings::update(provider, |saved| {
            saved.resume = letter.is_some();
            if let Some(letter) = letter {
                saved.letter = letter;
            }
        })?;
        return Ok(());
    }
    if let Some(letter) = letter {
        let mut command = background_startup_prefix(provider)?;
        command.push(format!("{letter}:"));
        set_startup(provider, Some(command))
    } else {
        cleanup_startup(provider)
    }
}

fn profile_argument(provider: Provider) -> String {
    provider
        .module()
        .command
        .map(|argument| format!(" {argument}"))
        .unwrap_or_default()
}

fn background_startup_prefix(provider: Provider) -> Result<OsString> {
    let mut command = OsString::from("\"");
    command.push(std::env::current_exe()?.with_file_name("yadclient.exe"));
    command.push(format!("\"{} background ", profile_argument(provider)));
    Ok(command)
}

fn background_letter(provider: Provider, command: &std::ffi::OsStr) -> Result<Option<char>> {
    let command = command.to_string_lossy().to_uppercase();
    let prefix = background_startup_prefix(provider)?
        .to_string_lossy()
        .to_uppercase();
    Ok(match command.strip_prefix(&prefix).map(str::as_bytes) {
        Some(&[letter @ b'D'..=b'Z', b':']) => Some(char::from(letter)),
        _ => None,
    })
}

fn set_startup(provider: Provider, command: Option<OsString>) -> Result<()> {
    let name = wide(format!("YadClient{}", provider.suffix()));
    let result = if let Some(command) = &command {
        let value = wide(command);
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                AUTO_RUN,
                name.as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, AUTO_RUN, name.as_ptr()) }
    };
    if result != ERROR_SUCCESS && !(command.is_none() && result == ERROR_FILE_NOT_FOUND) {
        return Err(io::Error::from_raw_os_error(result as i32).into());
    }
    Ok(())
}

fn startup_command(provider: Provider) -> Result<Option<OsString>> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 32768];
    let mut size = (buffer.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            AUTO_RUN,
            wide(format!("YadClient{}", provider.suffix())).as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32).into());
    }
    let end = buffer
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(size as usize / 2);
    Ok(Some(OsString::from_wide(&buffer[..end])))
}

fn gui_startup_command() -> Result<OsString> {
    let mut command = OsString::from("\"");
    command.push(std::env::current_exe()?.with_file_name("yadclient-gui.exe"));
    command.push("\" --startup");
    Ok(command)
}

pub fn gui_startup_enabled() -> Result<bool> {
    Ok(startup_command(Provider::Yandex)?.as_ref() == Some(&gui_startup_command()?))
}

pub fn gui_startup(enable: bool) -> Result<()> {
    if !enable {
        return cleanup_startup(Provider::Yandex);
    }
    // Переносим буквы из прежнего консольного автозапуска в общее окно.
    for provider in Provider::ALL {
        if let Some(command) = startup_command(provider)?
            && let Some(letter) = background_letter(provider, &command)?
        {
            Settings::update(provider, |saved| {
                saved.letter = letter;
                saved.resume = true;
            })?;
        }
    }
    set_startup(Provider::Yandex, Some(gui_startup_command()?))?;
    cleanup_startup(Provider::Mail)
}

fn cleanup_startup(provider: Provider) -> Result<()> {
    let Some(command) = startup_command(provider)? else {
        return Ok(());
    };
    if background_letter(provider, &command)?.is_some()
        || (provider == Provider::Yandex && command == gui_startup_command()?)
    {
        return set_startup(provider, None);
    }
    Ok(())
}

pub fn uninstall_cleanup() -> Result<()> {
    if let Ok(settings) = Settings::load()
        && let Ok(path) = fs::canonicalize(settings.folder)
        && cloud::installed_registration(&path).unwrap_or(false)
        && let Some(binding) = cloud::binding(&path)?
    {
        let cancelled = AtomicBool::new(false);
        let _lock = StopEvent::new(&path, &cancelled)?;
        cloud::restore_presentation(&path)?;
        let root = PreviousRoot {
            path,
            account: binding.account,
            generation: binding.generation,
        };
        // Сохраняем регистрацию и журнал, если ещё есть несинхронизированные данные.
        if let Err(error) = root.retire(&storage()?) {
            eprintln!("Preserving sync root during uninstall: {error}");
        }
    }
    for provider in Provider::ALL {
        crate::drive::cleanup_for(provider)?;
        cleanup_startup(provider)?;
    }
    Ok(())
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn automatic_mounts_wait_only_across_the_staged_reboot() -> Result<()> {
        let marker = std::env::temp_dir().join(format!(
            "yadclient-driver-pending-{}",
            crate::journal::unique_id()?
        ));
        fs::write(&marker, b"")?;
        let staged = fs::metadata(&marker)?.modified()?;
        let earlier_boot = staged - Duration::from_secs(30);
        let later_boot = staged + Duration::from_secs(30);
        let same_boot = marker_predates_boot(&marker, earlier_boot);
        let after_reboot = marker_predates_boot(&marker, later_boot);
        fs::remove_file(&marker)?;
        assert!(!same_boot);
        assert!(after_reboot);
        assert!(!marker_predates_boot(&marker, later_boot));
        Ok(())
    }
}
