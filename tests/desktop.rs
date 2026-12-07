use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, mem, ptr, thread};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::Controls::{EM_GETPASSWORDCHAR, TCM_GETCURSEL, TCM_GETITEMCOUNT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LEFT, VK_RIGHT};
use windows_sys::Win32::UI::{Shell::*, WindowsAndMessaging::*};
use windows_sys::core::w;

struct TestProcess(Child);
impl Drop for TestProcess {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn launch(profile: &Path, project_id: Option<&str>) -> io::Result<TestProcess> {
    launch_mode(profile, project_id, false)
}

fn launch_mode(profile: &Path, project_id: Option<&str>, startup: bool) -> io::Result<TestProcess> {
    launch_at(
        Path::new(env!("CARGO_BIN_EXE_yadclient-gui")),
        profile,
        project_id,
        startup,
    )
}

fn launch_at(
    exe: &Path,
    profile: &Path,
    project_id: Option<&str>,
    startup: bool,
) -> io::Result<TestProcess> {
    let mut command = Command::new(exe);
    if startup {
        command.arg("--startup");
    }
    command.env_remove("YADCLIENT_CLIENT_ID");
    if let Some(id) = project_id {
        command.env("YADCLIENT_CLIENT_ID", id);
    }
    command
        .env("USERPROFILE", profile)
        .env("LOCALAPPDATA", profile)
        // Пустая переменная исключает чтение токена из Диспетчера учётных данных.
        .env("YADISK_TOKEN", "")
        .spawn()
        .map(TestProcess)
}

fn wait(mut condition: impl FnMut() -> bool, stage: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !condition() {
        assert!(Instant::now() < deadline, "Timed out: {stage}");
        thread::sleep(Duration::from_millis(40));
    }
}

fn find_window(pid: u32) -> HWND {
    find_window_of_class(pid, w!("#32770"))
}

fn find_window_of_class(pid: u32, class: *const u16) -> HWND {
    let mut previous = ptr::null_mut();
    loop {
        previous = unsafe { FindWindowExW(ptr::null_mut(), previous, class, ptr::null()) };
        if previous.is_null() {
            return previous;
        }
        let mut owner = 0;
        unsafe {
            GetWindowThreadProcessId(previous, &mut owner);
        }
        if pid == owner {
            return previous;
        }
    }
}

fn field(window: HWND, id: i32) -> String {
    let mut value = [0; 512];
    let count = unsafe {
        SendDlgItemMessageW(
            window,
            id,
            WM_GETTEXT,
            value.len(),
            value.as_mut_ptr() as isize,
        )
    };
    String::from_utf16_lossy(&value[..count as usize])
}

fn select_language(window: HWND, index: usize) {
    unsafe {
        SendDlgItemMessageW(window, 1014, CB_SETCURSEL, index, 0);
        SendMessageW(
            window,
            WM_COMMAND,
            ((CBN_SELCHANGE as usize) << 16) | 1014,
            GetDlgItem(window, 1014) as isize,
        );
    }
}

fn title(window: HWND) -> String {
    let mut buffer = [0; 128];
    let length = unsafe { GetWindowTextW(window, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..length as usize])
}

fn check_tray_drives(window: HWND, pid: u32, drives: [&str; 2], open: &str, actions: [&str; 2]) {
    unsafe { PostMessageW(window, WM_APP + 2, 0, WM_CONTEXTMENU as isize) };
    let mut popup = ptr::null_mut();
    let mut menu = ptr::null_mut();
    wait(
        || {
            popup = find_window_of_class(pid, w!("#32768"));
            if !popup.is_null() {
                menu = unsafe { SendMessageW(popup, MN_GETHMENU, 0, 0) as HMENU };
            }
            !menu.is_null()
        },
        "tray menu",
    );
    let label = |position| {
        let mut text = [0; 512];
        let len = unsafe {
            GetMenuStringW(
                menu,
                position,
                text.as_mut_ptr(),
                text.len() as i32,
                MF_BYPOSITION,
            )
        };
        String::from_utf16_lossy(&text[..len as usize])
    };
    let mut ids = std::collections::HashSet::new();
    for (index, drive) in drives.into_iter().enumerate() {
        let heading = 2 + 4 * index as u32;
        let status = label(heading);
        assert!(
            status
                .strip_prefix(&format!("{drive} — "))
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(label(heading + 1), format!("{open} {drive}"));
        assert_eq!(label(heading + 2), actions[index]);
        for position in [heading + 1, heading + 2] {
            assert!(ids.insert(unsafe { GetMenuItemID(menu, position as i32) }));
        }
        assert_ne!(
            unsafe { GetMenuState(menu, heading + 1, MF_BYPOSITION) } & MF_GRAYED,
            0
        );
    }
    unsafe { PostMessageW(window, WM_CANCELMODE, 0, 0) };
    wait(|| unsafe { IsWindow(popup) } == 0, "tray menu closed");
}

fn check_shared_controls(window: HWND) {
    let rect = |id| unsafe {
        let mut area = mem::zeroed::<RECT>();
        assert_ne!(GetWindowRect(GetDlgItem(window, id), &mut area), 0);
        area
    };
    let tabs = rect(1026);
    assert!(rect(1018).bottom <= tabs.top);
    assert!(rect(1014).bottom <= tabs.top);
    assert!(tabs.bottom <= rect(1017).top);
    let separator = rect(1030);
    assert!(rect(1009).bottom <= separator.top);
    assert!(separator.bottom <= rect(1025).top);
    assert!(separator.bottom <= rect(1012).top);
}

const TITLE_RU: &str = concat!("YadClient — Яндекс Диск (", env!("CARGO_PKG_VERSION"), ")");
const TITLE_EN: &str = concat!("YadClient — Yandex Disk (", env!("CARGO_PKG_VERSION"), ")");

#[test]
#[ignore = "opens a temporary Windows dialog and notification icon"]
fn one_window_switches_clouds_and_keeps_each_login_and_drive_letter() -> io::Result<()> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let profile =
        std::env::temp_dir().join(format!("yadclient-clouds-{}-{unique}", std::process::id()));
    let config = profile.join("YadClient");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("desktop.json"),
        r#"{"resume":false,"letter":"P","language":"en","drive_label":{"account":"fixture","label":"Test drive"}}"#,
    )?;
    let mut app = launch(&profile, None)?;
    let mut window = ptr::null_mut();
    wait(
        || {
            window = find_window(app.0.id());
            !window.is_null()
                && title(window) == TITLE_EN
                && unsafe { SendDlgItemMessageW(window, 1026, TCM_GETITEMCOUNT, 0, 0) } == 2
        },
        "central cloud selector",
    );
    let select = |key| unsafe {
        SendDlgItemMessageW(window, 1026, WM_KEYDOWN, key as usize, 0);
    };
    assert_eq!(field(window, 1017), "P:");
    check_shared_controls(window);
    check_tray_drives(
        window,
        app.0.id(),
        ["Yandex Disk (P:)", "Mail.ru Cloud (O:)"],
        "Open",
        ["Resume (P:)", "Connect (O:)"],
    );
    select(VK_RIGHT);
    wait(
        || title(window).starts_with("YadClient — Mail.ru Cloud"),
        "Mail in the same window",
    );
    if unsafe { IsWindowVisible(GetDlgItem(window, 1028)) } == 0 {
        unsafe {
            SendDlgItemMessageW(window, 1007, BM_CLICK, 0, 0);
        }
    }
    wait(
        || field(window, 1003) == "App password",
        "Mail password field",
    );
    assert_ne!(
        unsafe { SendDlgItemMessageW(window, 1004, EM_GETPASSWORDCHAR, 0, 0) },
        0
    );
    assert_eq!(field(window, 1017), "O:");
    assert_eq!(field(window, 1006), "Create password in Mail…");
    assert!(field(window, 1029).contains("access to Cloud"));
    select_language(window, 1);
    wait(
        || field(window, 1012) == "Выход",
        "Russian application controls",
    );
    check_shared_controls(window);
    check_tray_drives(
        window,
        app.0.id(),
        ["Яндекс Диск (P:)", "Облако Mail.ru (O:)"],
        "Открыть",
        ["Возобновить (P:)", "Подключить (O:)"],
    );
    select_language(window, 2);
    wait(
        || field(window, 1012) == "Exit",
        "English application controls",
    );
    unsafe {
        SendDlgItemMessageW(
            window,
            1028,
            WM_SETTEXT,
            0,
            w!("fixture@example.org") as isize,
        );
    }
    select(VK_LEFT);
    wait(|| title(window) == TITLE_EN, "Yandex selection restored");
    assert_eq!(field(window, 1017), "P:");
    assert_eq!(field(window, 1004), "");
    let status = Command::new(env!("CARGO_BIN_EXE_yadclient-gui"))
        .arg("mail")
        .env("LOCALAPPDATA", &profile)
        .env("USERPROFILE", &profile)
        .status()?;
    assert!(status.success());
    wait(
        || unsafe { SendDlgItemMessageW(window, 1026, TCM_GETCURSEL, 0, 0) } == 1 && title(window).starts_with("YadClient — Mail.ru Cloud"),
        "Mail shortcut activates the existing window",
    );
    assert_eq!(field(window, 1028), "fixture@example.org");
    unsafe {
        PostMessageW(window, WM_APP + 1, 1012, 0);
    }
    assert!(app.0.wait()?.success());
    fs::remove_dir_all(profile)
}

#[test]
fn explorer_can_extract_the_icon_from_both_executables() {
    for executable in [
        env!("CARGO_BIN_EXE_yadclient"),
        env!("CARGO_BIN_EXE_yadclient-gui"),
    ] {
        let path: Vec<u16> = executable.encode_utf16().chain([0]).collect();
        let mut icon = ptr::null_mut();
        let count = unsafe { ExtractIconExW(path.as_ptr(), 0, ptr::null_mut(), &mut icon, 1) };
        assert_eq!(count, 1, "{executable}");
        assert!(!icon.is_null());
        unsafe { DestroyIcon(icon) };
    }
}

#[test]
#[ignore = "opens a temporary Windows dialog and registers a notification icon"]
fn desktop_sign_in_controls_tray_and_single_instance_work() -> io::Result<()> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("gui-tests");
    fs::create_dir_all(&parent)?;
    let profile = parent.join(format!("{}-{unique}", std::process::id()));
    fs::create_dir(&profile)?;
    let config = profile.join("YadClient");
    fs::create_dir(&config)?;
    let folder = profile.join("Мой Диск");
    // У старых профилей поле языка отсутствует. Выбранная папка должна сохраниться.
    fs::write(
        config.join("desktop.json"),
        serde_json::to_vec(&serde_json::json!({
            "folder": folder, "resume": false
        }))?,
    )?;
    let mut first = launch(&profile, None)?;
    let pid = first.0.id();
    let mut window = ptr::null_mut();
    wait(
        || {
            window = find_window(pid);
            !window.is_null() && unsafe { IsWindowVisible(window) } != 0
        },
        "initial dialog",
    );
    for size in [ICON_SMALL, ICON_BIG] {
        assert_ne!(
            unsafe { SendMessageW(window, WM_GETICON, size as usize, 0) },
            0
        );
    }
    assert_eq!(
        unsafe { SendDlgItemMessageW(window, 1014, CB_GETCURSEL, 0, 0) },
        0
    );
    select_language(window, 1);
    wait(|| title(window) == TITLE_RU, "Russian title");
    let bundled = option_env!("YADCLIENT_CLIENT_ID").is_some_and(|id| !id.trim().is_empty());
    if bundled {
        assert_eq!(field(window, 1005), "Войти через Яндекс");
        for id in [1003, 1004, 1006] {
            assert_eq!(unsafe { IsWindowVisible(GetDlgItem(window, id)) }, 0);
        }
    } else {
        assert_eq!(field(window, 1003), "ClientID приложения Яндекса");
        assert_ne!(unsafe { IsWindowVisible(GetDlgItem(window, 1004)) }, 0);
    }
    assert!(!folder.exists());
    unsafe {
        SendDlgItemMessageW(window, 1004, WM_SETTEXT, 0, w!("sample-client-id") as isize);
    }
    select_language(window, 2);
    wait(
        || field(window, 1003) == "Yandex application client ID",
        "English sign-in form",
    );
    assert_eq!(title(window), TITLE_EN);
    assert_eq!(field(window, 1004), "sample-client-id");
    assert_eq!(
        field(window, 1009),
        "Sign in to Yandex to connect your drive."
    );
    assert_eq!(field(window, 1012), "Exit");
    assert_eq!(field(window, 1016), "Drive letter");
    assert_eq!(field(window, 1018), "Start when I sign in to Windows");
    assert!(unsafe { GetDlgItem(window, 1001) }.is_null());
    assert_ne!(unsafe { IsWindowVisible(GetDlgItem(window, 1017)) }, 0);
    for (index, expected) in [(1, "О программе"), (2, "About")] {
        select_language(window, index);
        wait(
            || field(window, 1025) == expected,
            "translated About button",
        );
        unsafe {
            PostMessageW(window, WM_APP + 1, 1025, 0);
        }
        let mut about = ptr::null_mut();
        wait(
            || {
                about = find_window(pid);
                !about.is_null() && about != window && title(about) == expected
            },
            "About dialog",
        );
        unsafe {
            PostMessageW(about, WM_CLOSE, 0, 0);
        }
        wait(|| unsafe { IsWindow(about) } == 0, "About dialog closed");
    }
    let mut identifier: NOTIFYICONIDENTIFIER = unsafe { mem::zeroed() };
    identifier.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
    identifier.hWnd = window;
    identifier.uID = 1;
    let mut area: RECT = unsafe { mem::zeroed() };
    wait(
        || unsafe { Shell_NotifyIconGetRect(&identifier, &mut area) } >= 0,
        "registered tray icon",
    );
    unsafe {
        SendDlgItemMessageW(window, 1007, BM_CLICK, 0, 0);
    }
    wait(
        || field(window, 1003) == "Yandex Disk OAuth token",
        "English token form",
    );
    select_language(window, 1);
    wait(
        || field(window, 1003).contains("OAuth-токен"),
        "Russian token form",
    );
    assert_ne!(
        unsafe { SendDlgItemMessageW(window, 1004, EM_GETPASSWORDCHAR, 0, 0) },
        0
    );
    unsafe {
        SendDlgItemMessageW(window, 1007, BM_CLICK, 0, 0);
    }
    wait(
        || field(window, 1003).starts_with("ClientID"),
        "browser form",
    );
    select_language(window, 2);
    wait(|| title(window) == TITLE_EN, "English before hiding");
    unsafe {
        PostMessageW(window, WM_CLOSE, 0, 0);
    }
    wait(|| unsafe { IsWindowVisible(window) } == 0, "close to tray");
    let portable = profile.join("portable");
    fs::create_dir(&portable)?;
    let copy = portable.join("yadclient-gui.exe");
    fs::copy(env!("CARGO_BIN_EXE_yadclient-gui"), &copy)?;
    let mut second = launch_at(&copy, &profile, None, false)?;
    let mut automatic = launch_mode(&profile, None, true)?;
    let alternative = "R:";
    for action in ["run", "serve", "background"] {
        let output = Command::new(env!("CARGO_BIN_EXE_yadclient"))
            .env("LOCALAPPDATA", &profile)
            .env("YADISK_TOKEN", "")
            .arg(action)
            .arg(alternative)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("YadClient is already running"));
    }
    assert!(automatic.0.wait()?.success());
    wait(
        || second.0.try_wait().unwrap().is_some_and(|s| s.success()),
        "second instance returned",
    );
    wait(
        || unsafe { IsWindowVisible(window) } != 0,
        "existing window restored",
    );
    unsafe {
        PostMessageW(window, WM_CLOSE, 0, 0);
    }
    wait(|| unsafe { IsWindowVisible(window) } == 0, "hide again");
    let thread_id = unsafe { GetWindowThreadProcessId(window, ptr::null_mut()) };
    unsafe {
        PostMessageW(window, WM_APP + 2, 0, ((1 << 16) | WM_CONTEXTMENU) as isize);
    }
    wait(
        || {
            let mut info: GUITHREADINFO = unsafe { mem::zeroed() };
            info.cbSize = size_of::<GUITHREADINFO>() as u32;
            (unsafe { GetGUIThreadInfo(thread_id, &mut info) }) != 0 && info.hwndMenuOwner == window
        },
        "tray context menu",
    );
    let popup = find_window_of_class(pid, w!("#32768"));
    assert!(!popup.is_null());
    let menu = unsafe { SendMessageW(popup, MN_GETHMENU, 0, 0) } as HMENU;
    for (command, expected) in [
        (1021, "Open YadClient"),
        (1011, "Open drive"),
        (1025, "About"),
        (1012, "Exit"),
    ] {
        let mut label = [0; 128];
        let length = unsafe {
            GetMenuStringW(
                menu,
                command,
                label.as_mut_ptr(),
                label.len() as i32,
                MF_BYCOMMAND,
            )
        };
        assert_eq!(
            String::from_utf16_lossy(&label[..length as usize]),
            expected
        );
    }
    unsafe {
        SendMessageW(window, WM_CANCELMODE, 0, 0);
    }
    unsafe {
        PostMessageW(window, WM_APP + 2, 0, ((1 << 16) | NIN_SELECT) as isize);
    }
    wait(
        || unsafe { IsWindowVisible(window) } != 0,
        "tray activation",
    );
    unsafe {
        SendDlgItemMessageW(window, 1012, BM_CLICK, 0, 0);
    }
    wait(
        || first.0.try_wait().unwrap().is_some_and(|s| s.success()),
        "exit",
    );
    assert!(find_window(pid).is_null());
    assert!(unsafe { Shell_NotifyIconGetRect(&identifier, &mut area) } < 0);
    let mut restarted = launch_mode(&profile, Some("fixtureclient"), true)?;
    let mut restored = ptr::null_mut();
    wait(
        || {
            restored = find_window(restarted.0.id());
            !restored.is_null() && !field(restored, 1016).is_empty()
        },
        "startup in the notification area",
    );
    assert_eq!(unsafe { IsWindowVisible(restored) }, 0);
    let mut duplicate = launch_mode(&profile, None, true)?;
    assert!(duplicate.0.wait()?.success());
    assert_eq!(unsafe { IsWindowVisible(restored) }, 0);
    let mut show = launch(&profile, None)?;
    assert!(show.0.wait()?.success());
    wait(
        || unsafe { IsWindowVisible(restored) } != 0,
        "show the existing startup window",
    );
    assert_eq!(title(restored), TITLE_EN);
    assert_eq!(field(restored, 1005), "Sign in with Yandex");
    for id in [1003, 1004, 1006] {
        assert_eq!(unsafe { IsWindowVisible(GetDlgItem(restored, id)) }, 0);
    }
    unsafe {
        SendDlgItemMessageW(restored, 1007, BM_CLICK, 0, 0);
    }
    wait(
        || field(restored, 1003) == "Yandex Disk OAuth token",
        "optional token entry",
    );
    assert_ne!(unsafe { IsWindowVisible(GetDlgItem(restored, 1004)) }, 0);
    unsafe {
        SendDlgItemMessageW(restored, 1007, BM_CLICK, 0, 0);
    }
    wait(
        || field(restored, 1005) == "Sign in with Yandex",
        "shared sign-in restored",
    );
    assert_eq!(
        unsafe { SendDlgItemMessageW(restored, 1014, CB_GETCURSEL, 0, 0) },
        2
    );
    select_language(restored, 0);
    wait(
        || {
            let contents = fs::read(config.join("desktop.json")).unwrap();
            let saved: serde_json::Value = serde_json::from_slice(&contents).unwrap();
            saved["language"].is_null()
        },
        "restore Windows language",
    );
    unsafe {
        SendDlgItemMessageW(restored, 1012, BM_CLICK, 0, 0);
    }
    wait(
        || restarted.0.try_wait().unwrap().is_some_and(|s| s.success()),
        "restarted process exited",
    );
    assert_eq!(
        fs::canonicalize(&profile)?.parent(),
        Some(fs::canonicalize(&parent)?.as_path())
    );
    fs::remove_dir_all(&profile)?;
    Ok(())
}

#[test]
#[ignore = "starts temporary background clients in a separate Windows profile"]
fn concurrent_background_commands_start_one_provider() -> io::Result<()> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/gui-tests");
    fs::create_dir_all(&parent)?;
    let profile = parent.join(format!("console-{}-{unique}", std::process::id()));
    fs::create_dir(&profile)?;
    let endpoint = std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?;
    let proxy = format!("http://{endpoint}");
    let command = |action: &str, letter: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yadclient"));
        cmd.env("USERPROFILE", &profile)
            .env("LOCALAPPDATA", &profile)
            .env("YADISK_TOKEN", "test-token")
            .env("HTTPS_PROXY", &proxy)
            .env("HTTP_PROXY", &proxy)
            .env("ALL_PROXY", &proxy)
            .env("NO_PROXY", "")
            .arg(action)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(letter) = letter {
            cmd.arg(letter);
        }
        cmd
    };
    let mut a = command("background", Some("R:")).spawn()?;
    let mut b = command("background", Some("S:")).spawn()?;
    let results = [a.wait()?.success(), b.wait()?.success()];
    // Завершаем тестовый процесс также при ошибке проверки.
    let checks = std::panic::catch_unwind(|| -> io::Result<()> {
        assert_ne!(results[0], results[1]);
        let mut startup = launch_mode(&profile, None, true)?;
        let mut manual = launch(&profile, None)?;
        for app in [&mut startup, &mut manual] {
            wait(
                || app.0.try_wait().unwrap().is_some_and(|s| s.success()),
                "GUI yields to the console provider",
            );
        }
        assert!(!command("run", Some("T:")).status()?.success());
        Ok(())
    });
    assert!(command("stop", None).status()?.success());
    wait(
        || !command("stop", None).status().unwrap().success(),
        "background provider exited",
    );
    checks.unwrap()?;
    assert_eq!(
        fs::canonicalize(&profile)?.parent(),
        Some(fs::canonicalize(&parent)?.as_path())
    );
    fs::remove_dir_all(&profile)?;
    Ok(())
}
