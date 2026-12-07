#![windows_subsystem = "windows"]

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    mem::MaybeUninit,
    path::Path,
    ptr,
    time::{Duration, Instant, SystemTime},
};
#[path = "../driver_stage_path.rs"]
mod driver_stage_path;
use windows_sys::{
    Win32::{
        Foundation::*,
        System::{
            ApplicationInstallationAndServicing::{
                INSTALLSTATE_DEFAULT, MsiEnumRelatedProductsW, MsiQueryProductStateW,
            },
            Services::*,
            SystemInformation::GetTickCount64,
        },
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

struct ServiceHandle(SC_HANDLE);

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Legacy {
    Ready,
    Registered,
    Loaded,
}

fn legacy_state() -> io::Result<Legacy> {
    // These are the two independent launch checks in the signed WinFsp 2.2 MSI.
    let mut product = [0; 39];
    match unsafe {
        MsiEnumRelatedProductsW(
            w!("{82F812D9-4083-4EF1-8BC8-0F1EDA05B46B}"),
            0,
            0,
            product.as_mut_ptr(),
        )
    } {
        ERROR_SUCCESS => return Ok(Legacy::Registered),
        ERROR_NO_MORE_ITEMS => {}
        err => return Err(io::Error::from_raw_os_error(err as i32)),
    }
    let scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return Err(io::Error::last_os_error());
    }
    let scm = ServiceHandle(scm);
    let driver = unsafe { OpenServiceW(scm.0, w!("WinFsp"), SERVICE_QUERY_STATUS) };
    if driver.is_null() {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            Ok(Legacy::Ready)
        } else {
            Err(err)
        };
    }
    let driver = ServiceHandle(driver);
    let mut status = MaybeUninit::uninit();
    if unsafe { QueryServiceStatus(driver.0, status.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(
        if unsafe { status.assume_init() }.dwCurrentState == SERVICE_STOPPED {
            Legacy::Ready
        } else {
            Legacy::Loaded
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prompt {
    RemoveStandalone,
    ResumeAfterRestart,
    StillLoaded,
}

fn ask(prompt: Prompt, russian: bool) -> bool {
    let (ru, en, buttons, accept) = match prompt {
        Prompt::RemoveStandalone => (
            "В Windows установлен WinFsp 1.x. Отключите диски, которые его используют, и удалите WinFsp 1.x через «Установленные приложения». Затем нажмите «Повторить».",
            "WinFsp 1.x is installed. Disconnect drives using it and uninstall WinFsp 1.x in Windows Installed apps. Then select Retry.",
            MB_RETRYCANCEL,
            IDRETRY,
        ),
        Prompt::ResumeAfterRestart => (
            "Для установки WinFsp 2.2 требуется перезагрузка Windows. Сохраните файлы и отключите автоподключение облачных дисков, чтобы старый драйвер не загрузился при входе.\n\nСохранить ход установки? Мастер предложит перезагрузку и продолжит установку при следующем входе.",
            "Windows needs to restart before WinFsp 2.2 can be installed. Save your files and turn off automatic mounting of cloud drives so the old driver stays unloaded at sign-in.\n\nSave setup progress? Setup will offer a restart and continue the next time you sign in.",
            MB_YESNO | MB_DEFBUTTON2,
            IDYES,
        ),
        Prompt::StillLoaded => (
            "Старый драйвер WinFsp снова загружен. Проверьте автозапуск приложений, которые подключают облачные диски. После их отключения перезагрузите Windows и снова откройте мастер.",
            "The old WinFsp driver is loaded again. Check startup apps that mount cloud drives. After turning off automatic mounting, restart Windows and reopen setup.",
            MB_OK,
            IDOK,
        ),
    };
    let text: Vec<u16> = (if russian { ru } else { en })
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            text.as_ptr(),
            w!("YadClient — WinFsp"),
            buttons | MB_ICONINFORMATION | MB_SETFOREGROUND,
        ) == accept
    }
}

fn prepare(
    interactive: bool,
    resumed: bool,
    mut state: impl FnMut() -> io::Result<Legacy>,
    mut prompt: impl FnMut(Prompt) -> bool,
) -> u32 {
    loop {
        match state() {
            Ok(Legacy::Ready) => return ERROR_SUCCESS,
            Err(err) => return err.raw_os_error().unwrap_or(ERROR_INSTALL_FAILURE as i32) as u32,
            Ok(Legacy::Registered) => {
                if !interactive {
                    return ERROR_PRODUCT_VERSION;
                }
                if !prompt(Prompt::RemoveStandalone) {
                    return ERROR_INSTALL_USEREXIT;
                }
            }
            Ok(Legacy::Loaded) => {
                if !interactive {
                    return ERROR_BUSY;
                }
                if resumed {
                    prompt(Prompt::StillLoaded);
                    return ERROR_BUSY;
                }
                if prompt(Prompt::ResumeAfterRestart) {
                    // Burn saves its verified bundle and schedules resume. Its restart
                    // policy and final-page buttons decide when Windows restarts.
                    return ERROR_SUCCESS_REBOOT_INITIATED;
                }
                return ERROR_INSTALL_USEREXIT;
            }
        }
    }
}

fn installed_modern_driver() -> bool {
    unsafe {
        MsiQueryProductStateW(w!("{6C5B526B-1884-4388-B46B-5349A211BDD4}")) == INSTALLSTATE_DEFAULT
    }
}

fn staged_result(folder: &Path, installed: bool) -> io::Result<Option<u32>> {
    let result = match fs::read_to_string(folder.join("result.txt")) {
        Ok(text) => text.trim().parse::<u32>().map_err(io::Error::other)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(Some(match result {
        ERROR_SUCCESS | ERROR_SUCCESS_REBOOT_REQUIRED | ERROR_SUCCESS_REBOOT_INITIATED
            if !installed =>
        {
            ERROR_INSTALL_FAILURE
        }
        ERROR_SUCCESS_REBOOT_INITIATED => ERROR_SUCCESS_REBOOT_REQUIRED,
        code => code,
    }))
}

fn stage(folder: &Path, resumed: bool, log: &mut impl Write) -> io::Result<u32> {
    let pending = folder.join("pending");
    let _ = writeln!(
        log,
        "WinFsp boot task in {}; resumed={resumed}",
        folder.display()
    );
    if !resumed && pending.try_exists()? {
        return Ok(ERROR_SUCCESS_REBOOT_INITIATED);
    }
    // Reopening the cached bundle before the user actually restarts must not
    // consume the saved plan. The boot task never rewrites the pending marker.
    if resumed
        && folder.join("armed").try_exists()?
        && let Ok(modified) = fs::metadata(&pending).and_then(|m| m.modified())
    {
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        if age + Duration::from_secs(2) < Duration::from_millis(unsafe { GetTickCount64() }) {
            return Ok(ERROR_SUCCESS_REBOOT_INITIATED);
        }
    }
    let start = Instant::now();
    loop {
        // The worker publishes the result before removing pending. Wait until
        // both updates have finished, including any MSI commit/rollback.
        if !pending.try_exists()? {
            let installed = installed_modern_driver();
            if let Some(code) = staged_result(folder, installed)? {
                let _ = writeln!(log, "Boot MSI result {code}; registered={installed}");
                return Ok(code);
            }
            return Ok(if installed {
                ERROR_SUCCESS
            } else {
                ERROR_INSTALL_FAILURE
            });
        }
        if start.elapsed() >= Duration::from_secs(240) {
            let _ = writeln!(
                log,
                "The boot task has not finished. Check the WinFsp installation log in {}",
                folder.display()
            );
            return Ok(ERROR_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().unwrap_or_default();
    if mode == "--staged" {
        let resumed = args.next().is_some_and(|s| s == "DriverRestart");
        let mut log: Box<dyn Write> = match args
            .next()
            .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok())
        {
            Some(file) => Box::new(file),
            None => Box::new(io::sink()),
        };
        let result =
            driver_stage_path::directory().and_then(|folder| stage(&folder, resumed, &mut log));
        let _ = writeln!(log, "Boot setup check: {result:?}");
        let code = result
            .unwrap_or_else(|e| e.raw_os_error().unwrap_or(ERROR_INSTALL_FAILURE as i32) as u32);
        std::process::exit(code as i32);
    }
    let russian = mode.eq_ignore_ascii_case("ru-RU");
    let interactive = args.next().is_some_and(|s| s == "4"); // BOOTSTRAPPER_DISPLAY_FULL
    let resumed = args.next().is_some_and(|s| s == "WinFspPreflight");
    let mut log = args
        .next()
        .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok());
    let result = prepare(
        interactive,
        resumed,
        || {
            let state = legacy_state();
            if let Some(log) = &mut log {
                let _ = writeln!(log, "WinFsp 1.x check: {state:?}; resumed={resumed}");
            }
            state
        },
        |prompt| ask(prompt, russian),
    );
    if let Some(log) = &mut log {
        let _ = writeln!(log, "Preflight result: {result}");
    }
    std::process::exit(result as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_reboot_and_reported_success_require_the_correct_package() -> io::Result<()> {
        let dir =
            std::env::temp_dir().join(format!("yadclient-stage-check-{}", std::process::id()));
        fs::create_dir(&dir)?;
        fs::write(dir.join("pending"), [])?;
        assert_eq!(
            stage(&dir, false, &mut io::sink())?,
            ERROR_SUCCESS_REBOOT_INITIATED
        );
        fs::remove_file(dir.join("pending"))?;
        assert_eq!(staged_result(&dir, false)?, None);
        fs::write(dir.join("result.txt"), b"0\n")?;
        assert_eq!(staged_result(&dir, false)?, Some(ERROR_INSTALL_FAILURE));
        assert_eq!(staged_result(&dir, true)?, Some(ERROR_SUCCESS));
        fs::write(dir.join("result.txt"), b"1603\n")?;
        assert_eq!(staged_result(&dir, true)?, Some(ERROR_INSTALL_FAILURE));
        fs::remove_file(dir.join("result.txt"))?;
        fs::remove_dir(dir)
    }

    #[test]
    fn removal_is_rechecked_before_install_or_restart() {
        let mut states = [Legacy::Registered, Legacy::Loaded].into_iter();
        let mut prompts = Vec::new();
        let code = prepare(
            true,
            false,
            || Ok(states.next().unwrap()),
            |p| {
                prompts.push(p);
                true
            },
        );
        assert_eq!(
            prompts,
            [Prompt::RemoveStandalone, Prompt::ResumeAfterRestart]
        );
        assert_eq!(code, ERROR_SUCCESS_REBOOT_INITIATED);
    }

    #[test]
    fn resume_requires_an_unloaded_driver_and_cannot_request_another_restart() {
        assert_eq!(
            prepare(true, true, || Ok(Legacy::Ready), |_| panic!()),
            ERROR_SUCCESS
        );
        assert_eq!(
            prepare(
                true,
                true,
                || Ok(Legacy::Loaded),
                |p| {
                    assert_eq!(p, Prompt::StillLoaded);
                    true
                }
            ),
            ERROR_BUSY
        );
    }

    #[test]
    fn unattended_or_cancelled_migration_never_proceeds_with_a_loaded_driver() {
        assert_eq!(
            prepare(false, false, || Ok(Legacy::Loaded), |_| panic!()),
            ERROR_BUSY
        );
        assert_eq!(
            prepare(true, false, || Ok(Legacy::Loaded), |_| false),
            ERROR_INSTALL_USEREXIT
        );
    }
}
