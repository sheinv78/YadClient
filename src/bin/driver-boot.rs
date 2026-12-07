#![windows_subsystem = "windows"]

#[path = "../driver_stage_path.rs"]
mod driver_stage_path;

use std::{
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    ptr, thread,
    time::Duration,
};
use windows::{
    Win32::System::{Com::*, TaskScheduler::*, Variant::VARIANT},
    core::{BSTR, Interface},
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_INSTALL_ALREADY_RUNNING, ERROR_INSTALL_FAILURE, ERROR_INVALID_DATA},
        Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash},
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ},
        System::ApplicationInstallationAndServicing::*,
    },
    core::w,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const TASK: &str = "YadClient WinFsp Setup {8704CE67-C889-4361-BE55-0D27CAECAB36}";
const SOURCE: &str = "YadClient.DriverSetup.8704CE67-C889-4361-BE55-0D27CAECAB36";
const WORKER: &str = "driver-boot.exe";
const SHA256: &str = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19";
const PRODUCT: *const u16 = w!("{6C5B526B-1884-4388-B46B-5349A211BDD4}");

fn protected_directory() -> Result<PathBuf> {
    let dir = driver_stage_path::directory()?;
    let expected = dir.join(WORKER);
    for path in [&dir, &expected] {
        if fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("Unexpected reparse point in the driver staging path".into());
        }
    }
    if std::env::current_exe()?.canonicalize()? != expected.canonicalize()? {
        return Err("Worker must run from its installed Program Files location".into());
    }
    Ok(dir)
}

fn verified_package(path: &Path) -> Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    if file.metadata()?.len() > 8 * 1024 * 1024 {
        return Err("Unexpected WinFsp MSI length".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut digest = [0; 32];
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            ptr::null(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            digest.as_mut_ptr(),
            digest.len() as u32,
        )
    };
    if status < 0
        || digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            != SHA256
    {
        return Err(io::Error::from_raw_os_error(ERROR_INVALID_DATA as i32).into());
    }
    Ok(file)
}

struct Scheduler {
    service: ITaskService,
    root: ITaskFolder,
}

impl Scheduler {
    fn connect() -> Result<Self> {
        unsafe {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            service.Connect(&empty, &empty, &empty, &empty)?;
            let root = service.GetFolder(&BSTR::from("\\"))?;
            Ok(Self { service, root })
        }
    }

    fn owns_task(&self, exe: &Path) -> Result<bool> {
        unsafe {
            let task = match self.root.GetTask(&BSTR::from(TASK)) {
                Ok(task) => task,
                Err(e) if e.code().0 as u32 == 0x80070002 => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            let owner = task.GetSecurityDescriptor(1)?.to_string();
            let def = task.Definition()?;
            let mut source = BSTR::new();
            def.RegistrationInfo()?.Source(&mut source)?;
            let actions = def.Actions()?;
            let mut count = 0;
            actions.Count(&mut count)?;
            if matches!(owner.as_str(), "O:SY" | "O:S-1-5-18")
                && source.to_string() == SOURCE
                && count == 1
            {
                let action: IExecAction = actions.get_Item(1)?.cast()?;
                let mut path = BSTR::new();
                let mut args = BSTR::new();
                action.Path(&mut path)?;
                action.Arguments(&mut args)?;
                if Path::new(&path.to_string()) == exe && args.to_string() == "--install" {
                    return Ok(true);
                }
            }
            Err("The existing task belongs to another installation".into())
        }
    }

    fn register(&self, exe: &Path) -> Result<()> {
        if self.owns_task(exe)? {
            return Ok(());
        }
        unsafe {
            let def = self.service.NewTask(0)?;
            def.RegistrationInfo()?.SetSource(&BSTR::from(SOURCE))?;
            let principal = def.Principal()?;
            principal.SetUserId(&BSTR::from("S-1-5-18"))?;
            principal.SetLogonType(TASK_LOGON_SERVICE_ACCOUNT)?;
            principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
            let settings = def.Settings()?;
            settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
            settings.SetDisallowStartIfOnBatteries(false.into())?;
            settings.SetStopIfGoingOnBatteries(false.into())?;
            def.Triggers()?.Create(TASK_TRIGGER_BOOT)?;
            let exec: IExecAction = def.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
            exec.SetPath(&BSTR::from_wide(
                &exe.as_os_str().encode_wide().collect::<Vec<_>>(),
            ))?;
            exec.SetArguments(&BSTR::from("--install"))?;
            self.root.RegisterTaskDefinition(
                &BSTR::from(TASK),
                &def,
                TASK_CREATE.0,
                &VARIANT::from("SYSTEM"),
                &VARIANT::default(),
                TASK_LOGON_SERVICE_ACCOUNT,
                &VARIANT::from("O:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)"),
            )?;
        }
        Ok(())
    }

    fn remove(&self, exe: &Path) -> Result<()> {
        if self.owns_task(exe)? {
            unsafe {
                self.root.DeleteTask(&BSTR::from(TASK), 0)?;
            }
        }
        Ok(())
    }
}

fn remove_if_present(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn error_code(e: &(dyn Error + 'static)) -> u32 {
    if let Some(e) = e.downcast_ref::<io::Error>() {
        if let Some(code) = e.raw_os_error() {
            return code as u32;
        }
    }
    if let Some(e) = e.downcast_ref::<windows::core::Error>() {
        let hr = e.code().0 as u32;
        if hr >> 16 == 0x8007 {
            return hr & 0xffff;
        }
    }
    ERROR_INSTALL_FAILURE
}

fn retry_busy(mut install: impl FnMut() -> u32, mut wait: impl FnMut()) -> u32 {
    for _ in 0..15 {
        let rc = install();
        if rc != ERROR_INSTALL_ALREADY_RUNNING {
            return rc;
        }
        wait();
    }
    install()
}

fn driver_installed() -> Result<bool> {
    let mut state = [0u16; 16];
    let mut length = state.len() as u32;
    let rc = unsafe {
        MsiGetProductInfoExW(
            PRODUCT,
            ptr::null(),
            MSIINSTALLCONTEXT_MACHINE,
            INSTALLPROPERTY_PRODUCTSTATE,
            state.as_mut_ptr(),
            &mut length,
        )
    };
    match rc {
        0 => Ok(&state[..length as usize] == [u16::from(b'5')]),
        windows_sys::Win32::Foundation::ERROR_UNKNOWN_PRODUCT => Ok(false),
        code => Err(io::Error::from_raw_os_error(code as i32).into()),
    }
}

fn install_msi(dir: &Path) -> Result<u32> {
    let path = dir.join("WinFsp.msi");
    // Keep this handle while MSI opens its package, preventing replacement or writing.
    let _verified = verified_package(&path)?;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let package = wide(&path);
    let log = wide(&dir.join("winfsp-install.log"));
    unsafe {
        MsiSetInternalUI(INSTALLUILEVEL_NONE, ptr::null_mut());
        let rc = MsiEnableLogW(0x1fff, log.as_ptr(), 0);
        if rc != 0 {
            return Ok(rc);
        }
        Ok(retry_busy(
            || MsiInstallProductW(package.as_ptr(), w!("REBOOT=ReallySuppress")),
            || thread::sleep(Duration::from_secs(3)),
        ))
    }
}

fn record_result(dir: &Path, rc: u32) -> Result<u32> {
    let mut result = File::create(dir.join("result.txt"))?;
    writeln!(result, "{rc}")?;
    result.sync_all()?;
    drop(result);
    remove_if_present(&dir.join("pending"))?;
    Ok(rc)
}

fn confirmed_install(dir: &Path) -> Result<u32> {
    remove_if_present(&dir.join("armed"))?;
    // On a recovered boot, retain any reboot request already flushed to disk.
    let rc = if dir.join("pending").try_exists()? {
        fs::read_to_string(dir.join("result.txt"))
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|v| matches!(v, 1641 | 3010))
            .unwrap_or(0)
    } else {
        0
    };
    record_result(dir, rc)
}

fn finish_attempt(
    dir: &Path,
    installed: impl FnOnce() -> Result<bool>,
    install: impl FnOnce() -> Result<u32>,
) -> Result<u32> {
    // Consume this protected ticket first. A crash may leave pending behind, but
    // the next boot then records interruption without launching the package again.
    let armed = remove_if_present(&dir.join("armed"))?;
    if !armed && !dir.join("pending").try_exists()? {
        return Ok(0);
    }
    let rc = match installed() {
        Ok(true) => return confirmed_install(dir),
        Ok(false) if armed => install().unwrap_or_else(|e| error_code(e.as_ref())),
        Ok(false) => ERROR_INSTALL_FAILURE,
        Err(e) => error_code(e.as_ref()),
    };
    record_result(dir, rc)
}

fn run(command: &str) -> Result<u32> {
    let dir = protected_directory()?;
    let exe = dir.join(WORKER);
    // Do not wait on a worker from an uninstall custom action while holding MSI's
    // transaction mutex. Either process may be about to enter Windows Installer.
    let _lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(dir.join("worker.lock"))?;
    match command {
        "--register" => {
            let scheduler = Scheduler::connect()?;
            if driver_installed()? {
                confirmed_install(&dir)?;
                scheduler.remove(&exe)?;
                return Ok(0);
            }
            let _verified = verified_package(&dir.join("WinFsp.msi"))?;
            scheduler.register(&exe)?;
            if dir.join("armed").try_exists()? && dir.join("pending").try_exists()? {
                return Ok(0);
            }
            remove_if_present(&dir.join("result.txt"))?;
            File::create(dir.join("pending"))?.sync_all()?;
            File::create(dir.join("armed"))?.sync_all()?;
            Ok(0)
        }
        "--unregister" => {
            remove_if_present(&dir.join("armed"))?;
            remove_if_present(&dir.join("pending"))?;
            Scheduler::connect()?.remove(&exe)?;
            Ok(0)
        }
        "--install" => {
            let rc = finish_attempt(&dir, driver_installed, || install_msi(&dir))?;
            Scheduler::connect()?.remove(&exe)?;
            Ok(rc)
        }
        _ => Err("Invalid driver setup action".into()),
    }
}

fn main() {
    let result: Result<u32> = (|| {
        let command = std::env::args()
            .nth(1)
            .ok_or("Missing driver setup action")?;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        let result = run(&command);
        unsafe {
            CoUninitialize();
        }
        result
    })();
    std::process::exit(result.unwrap_or_else(|e| error_code(e.as_ref())) as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_busy_installer_is_retried() {
        let mut outcomes = [1618, 3010].into_iter();
        let mut waits = 0;
        assert_eq!(retry_busy(|| outcomes.next().unwrap(), || waits += 1), 3010);
        assert_eq!(waits, 1);
        assert_eq!(retry_busy(|| 1603, || panic!()), 1603);
        assert_eq!(retry_busy(|| 1618, || {}), 1618);
    }

    #[test]
    fn consumed_attempt_cannot_install_again_even_after_interruption() {
        let dir = std::env::temp_dir().join(format!("yadclient-boot-state-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("pending"), []).unwrap();
        fs::write(dir.join("armed"), []).unwrap();
        assert_eq!(
            finish_attempt(&dir, || Ok(false), || Ok(3010)).unwrap(),
            3010
        );
        assert_eq!(
            fs::read_to_string(dir.join("result.txt")).unwrap().trim(),
            "3010"
        );
        assert!(!dir.join("pending").exists());
        assert_eq!(finish_attempt(&dir, || panic!(), || panic!()).unwrap(), 0);
        fs::write(dir.join("pending"), []).unwrap();
        assert_eq!(
            finish_attempt(&dir, || Ok(true), || panic!()).unwrap(),
            3010
        );
        fs::write(dir.join("pending"), []).unwrap();
        assert_eq!(
            finish_attempt(&dir, || Ok(false), || panic!()).unwrap(),
            ERROR_INSTALL_FAILURE
        );
        fs::write(dir.join("pending"), []).unwrap();
        fs::write(dir.join("armed"), []).unwrap();
        assert_eq!(confirmed_install(&dir).unwrap(), 0);
        assert!(!dir.join("pending").exists());
        assert!(!dir.join("armed").exists());
        fs::remove_file(dir.join("result.txt")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
