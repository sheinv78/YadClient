mod tray;

use crate::{
    Error, Result, cloud, credentials, drive,
    i18n::{Language, Text},
    runtime,
    settings::{MountMode, Settings},
    wide,
};
use std::ffi::{OsStr, OsString};
use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
    mpsc,
};
use std::{io, mem, ptr, thread, time::Duration};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::{Com::*, LibraryLoader::GetModuleHandleW};
use windows_sys::Win32::UI::{
    Controls::{EM_SETLIMITTEXT, EM_SETPASSWORDCHAR},
    Input::KeyboardAndMouse::{EnableWindow, SetFocus},
    Shell::*,
    WindowsAndMessaging::*,
};
use windows_sys::core::w;

const FOLDER: i32 = 1001;
const BROWSE: i32 = 1002;
const LABEL: i32 = 1003;
const INPUT: i32 = 1004;
const LOGIN: i32 = 1005;
const REGISTER: i32 = 1006;
const SWITCH: i32 = 1007;
const STATUS_LABEL: i32 = 1008;
const STATUS: i32 = 1009;
const TOGGLE: i32 = 1010;
const OPEN: i32 = 1011;
const EXIT: i32 = 1012;
const LANGUAGE_LABEL: i32 = 1013;
const LANGUAGE: i32 = 1014;
const FOLDER_LABEL: i32 = 1015;
const AS_DRIVE: i32 = 1016;
const LETTER: i32 = 1017;
const AUTOSTART: i32 = 1018;
const FOLDER_OPTIONS: i32 = 1019;
const HIDE: i32 = 1020;
const SHOW: i32 = 1021;
const MENU: i32 = 1022;
const RESET_TRAY: i32 = 1023;
const FILE_STATUS: i32 = 1024;
const ACTION: u32 = WM_APP + 1;
const TRAY_CALLBACK: u32 = WM_APP + 2;
const WAKE: u32 = WM_APP + 3;
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

enum LoginMode {
    Client,
    Code(Arc<credentials::Authorization>),
    Token,
}
enum Event {
    BrowserCode(Result<(credentials::Authorization, String)>),
    Signed(Result<()>),
    Connected,
    Progress(runtime::Progress),
    Finished(Result<()>),
}

#[derive(Clone)]
struct Notifications {
    window: usize,
    sender: mpsc::Sender<Event>,
}

impl Notifications {
    fn send(&self, event: Event) {
        if self.sender.send(event).is_ok() {
            unsafe {
                PostMessageW(self.window as HWND, WAKE, 0, 0);
            }
        }
    }
}

fn text(window: HWND, id: i32) -> OsString {
    let control = unsafe { GetDlgItem(window, id) };
    let mut buffer = vec![0; unsafe { GetWindowTextLengthW(control) } as usize + 1];
    let count = unsafe { GetWindowTextW(control, buffer.as_mut_ptr(), buffer.len() as i32) };
    OsString::from_wide(&buffer[..count as usize])
}

fn label(window: HWND, id: i32, value: impl AsRef<OsStr>) {
    unsafe {
        SetDlgItemTextW(window, id, wide(value).as_ptr());
    }
}

fn enable(window: HWND, id: i32, on: bool) {
    unsafe {
        EnableWindow(GetDlgItem(window, id), i32::from(on));
    }
}

fn checked(window: HWND, id: i32) -> bool {
    unsafe { SendDlgItemMessageW(window, id, BM_GETCHECK, 0, 0) == 1 }
}

fn check(window: HWND, id: i32, state: bool) {
    unsafe {
        SendDlgItemMessageW(window, id, BM_SETCHECK, usize::from(state), 0);
    }
}

fn visible(window: HWND, id: i32, show: bool) {
    unsafe {
        ShowWindow(GetDlgItem(window, id), if show { SW_SHOW } else { SW_HIDE });
    }
}

fn shell_open(window: HWND, verb: *const u16, target: &OsStr) -> Result<()> {
    let result = unsafe {
        ShellExecuteW(
            window,
            verb,
            wide(target).as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(format!("Windows could not open this item ({})", result as isize).into());
    }
    Ok(())
}

fn message(window: HWND, value: &str, flags: u32) {
    unsafe {
        MessageBoxW(window, wide(value).as_ptr(), w!("YadClient"), MB_OK | flags);
    }
}

fn browse(window: HWND, language: Language) -> Option<PathBuf> {
    let mut display = [0; 260];
    let mut info: BROWSEINFOW = unsafe { mem::zeroed() };
    info.hwndOwner = window;
    let title = wide(language.text(Text::PickFolder));
    info.lpszTitle = title.as_ptr();
    info.pszDisplayName = display.as_mut_ptr();
    info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    let item = unsafe { SHBrowseForFolderW(&info) };
    if item.is_null() {
        return None;
    }
    let mut path = vec![0; 32768];
    let ok = unsafe {
        SHGetPathFromIDListEx(item, path.as_mut_ptr(), path.len() as u32, GPFIDL_DEFAULT)
    };
    unsafe {
        CoTaskMemFree(item.cast());
    }
    let end = path.iter().position(|&ch| ch == 0)?;
    (ok != 0 && end > 0).then(|| PathBuf::from(OsString::from_wide(&path[..end])))
}

fn position(window: HWND, id: i32, x: i32, y: i32, width: i32, height: i32) {
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    };
    unsafe {
        MapDialogRect(window, &mut rect);
        SetWindowPos(
            GetDlgItem(window, id),
            ptr::null_mut(),
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

struct App {
    window: HWND,
    tray: tray::Tray,
    settings: Settings,
    folder_expanded: bool,
    notices: Notifications,
    events: mpsc::Receiver<Event>,
    signed: bool,
    project_client_id: Option<String>,
    mode: LoginMode,
    signing: bool,
    browser_cancel: Option<Arc<AtomicBool>>,
    bound: bool,
    connecting: bool,
    cancel: Option<Arc<AtomicBool>>,
    quitting: bool,
    language: Language,
    status: Text,
    detail: Option<Error>,
}

impl App {
    fn new(window: HWND, settings: Settings) -> Result<Self> {
        let (sender, events) = mpsc::channel();
        let signed = credentials::read().is_ok_and(|token| !token.is_empty());
        let bound = cloud::binding(&settings.folder).ok().flatten().is_some();
        let status = if signed {
            Text::Stopped
        } else {
            Text::SignInToConnect
        };
        let language = settings.language.unwrap_or_else(Language::system);
        check(window, AS_DRIVE, settings.mode == MountMode::Drive);
        check(window, AUTOSTART, runtime::gui_startup_enabled()?);
        let mut index = 0;
        for letter in 'D'..='Z' {
            if letter == settings.letter || drive::available(letter) {
                unsafe {
                    SendDlgItemMessageW(
                        window,
                        LETTER,
                        CB_ADDSTRING,
                        0,
                        wide(format!("{letter}:")).as_ptr() as isize,
                    );
                    if letter == settings.letter {
                        SendDlgItemMessageW(window, LETTER, CB_SETCURSEL, index, 0);
                    }
                }
                index += 1;
            }
        }
        Ok(Self {
            window,
            tray: tray::Tray::new(window)?,
            settings,
            folder_expanded: false,
            notices: Notifications {
                window: window as usize,
                sender,
            },
            events,
            signed,
            project_client_id: credentials::project_client_id(),
            mode: LoginMode::Client,
            signing: false,
            browser_cancel: None,
            bound,
            connecting: false,
            cancel: None,
            quitting: false,
            language,
            status,
            detail: None,
        })
    }

    fn stopping(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    }

    fn action_label(&self) -> &'static str {
        self.language.text(if self.cancel.is_some() {
            Text::Pause
        } else if self.bound {
            Text::Resume
        } else {
            Text::Connect
        })
    }

    fn apply_language(&mut self) {
        let language = self.language;
        language.apply_to_ui_thread();
        unsafe {
            SetWindowTextW(self.window, wide(language.text(Text::Title)).as_ptr());
            SendDlgItemMessageW(self.window, LANGUAGE, CB_RESETCONTENT, 0, 0);
            for name in [language.text(Text::SystemLanguage), "Русский", "English"] {
                SendDlgItemMessageW(
                    self.window,
                    LANGUAGE,
                    CB_ADDSTRING,
                    0,
                    wide(name).as_ptr() as isize,
                );
            }
            let index = match self.settings.language {
                None => 0,
                Some(Language::Ru) => 1,
                Some(Language::En) => 2,
            };
            SendDlgItemMessageW(self.window, LANGUAGE, CB_SETCURSEL, index, 0);
        }
        for (id, message) in [
            (LANGUAGE_LABEL, Text::LanguageLabel),
            (AS_DRIVE, Text::AsDrive),
            (AUTOSTART, Text::AtLogon),
            (BROWSE, Text::Browse),
            (REGISTER, Text::CreateApp),
            (STATUS_LABEL, Text::Status),
            (OPEN, Text::OpenFolder),
            (EXIT, Text::Exit),
        ] {
            label(self.window, id, language.text(message));
        }
        self.layout();
        self.refresh_status();
    }

    fn change_language(&mut self) -> Result<()> {
        let preference =
            match unsafe { SendDlgItemMessageW(self.window, LANGUAGE, CB_GETCURSEL, 0, 0) } {
                0 => None,
                1 => Some(Language::Ru),
                2 => Some(Language::En),
                _ => return Ok(()),
            };
        self.settings.language = preference;
        self.language = preference.unwrap_or_else(Language::system);
        self.apply_language();
        self.settings.save()
    }

    fn layout(&self) {
        let window = self.window;
        let project_login = self.project_login();
        let as_drive = checked(window, AS_DRIVE);
        let show_path = !as_drive || self.folder_expanded;
        visible(window, LETTER, as_drive);
        for id in [FOLDER_LABEL, FOLDER, BROWSE] {
            visible(window, id, show_path);
        }
        label(
            window,
            FOLDER_LABEL,
            self.language.text(if as_drive {
                Text::WorkingFolder
            } else {
                Text::Folder
            }),
        );
        label(
            window,
            FOLDER_OPTIONS,
            self.language.text(if self.folder_expanded {
                Text::HideFolderPath
            } else {
                Text::ShowFolderPath
            }),
        );
        let account_y = if show_path { 59 } else { 25 };
        position(window, LABEL, 12, account_y + 2, 205, 11);
        position(window, INPUT, 12, account_y + 15, 214, 15);
        position(window, REGISTER, 12, account_y + 36, 102, 16);
        let (options_y, switch_x, switch_y) = if self.signed {
            (account_y + 22, 220, account_y)
        } else if project_login {
            (account_y + 24, 155, account_y + 1)
        } else {
            (account_y + 57, 119, account_y + 36)
        };
        if project_login {
            position(window, LOGIN, 12, account_y, 134, 18);
        } else {
            position(window, LOGIN, 231, account_y + 14, 83, 17);
        }
        position(
            window,
            SWITCH,
            switch_x,
            switch_y,
            if self.signed { 94 } else { 100 },
            16,
        );
        position(window, AUTOSTART, 12, options_y, 170, 16);
        position(window, FOLDER_OPTIONS, 203, options_y, 111, 17);
        position(window, STATUS_LABEL, 12, options_y + 24, 302, 10);
        position(window, STATUS, 12, options_y + 36, 302, 21);
        position(window, TOGGLE, 12, options_y + 59, 95, 17);
        position(window, OPEN, 112, options_y + 59, 94, 17);
        position(window, EXIT, 256, options_y + 59, 58, 17);
        let mut size = RECT {
            left: 0,
            top: 0,
            right: 326,
            bottom: options_y + 83,
        };
        unsafe {
            let mut outer: RECT = mem::zeroed();
            let mut inner: RECT = mem::zeroed();
            MapDialogRect(window, &mut size);
            GetWindowRect(window, &mut outer);
            GetClientRect(window, &mut inner);
            SetWindowPos(
                window,
                ptr::null_mut(),
                0,
                0,
                outer.right - outer.left,
                size.bottom + outer.bottom - outer.top - inner.bottom,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        let (prompt, button, switch) = match (&self.mode, self.signed) {
            (_, true) => (Text::ConnectedAccount, Text::SignIn, Text::SignInAgain),
            (LoginMode::Client, false) if project_login => (
                Text::ClientId,
                Text::YandexSignIn,
                if self.browser_cancel.is_some() {
                    Text::Cancel
                } else {
                    Text::EnterToken
                },
            ),
            (LoginMode::Client, false) => (Text::ClientId, Text::SignIn, Text::EnterToken),
            (LoginMode::Code(_), false) => (Text::BrowserCode, Text::Confirm, Text::StartOver),
            (LoginMode::Token, false) => (Text::Token, Text::Confirm, Text::BrowserSignIn),
        };
        label(window, LABEL, self.language.text(prompt));
        label(window, LOGIN, self.language.text(button));
        label(window, SWITCH, self.language.text(switch));
        visible(window, LABEL, !project_login);
        visible(window, INPUT, !self.signed && !project_login);
        visible(window, LOGIN, !self.signed);
        visible(
            window,
            REGISTER,
            !self.signed && !project_login && matches!(self.mode, LoginMode::Client),
        );
        visible(window, TOGGLE, self.signed);
        visible(window, OPEN, self.signed);
        let mask = if matches!(self.mode, LoginMode::Client) {
            0
        } else {
            '●' as usize
        };
        unsafe {
            SendDlgItemMessageW(window, INPUT, EM_SETPASSWORDCHAR, mask, 0);
            SendMessageW(
                window,
                DM_SETDEFID,
                if self.signed { TOGGLE } else { LOGIN } as usize,
                0,
            );
        }
        self.refresh_controls();
    }

    fn project_login(&self) -> bool {
        !self.signed && matches!(self.mode, LoginMode::Client) && self.project_client_id.is_some()
    }

    fn refresh_controls(&self) {
        let window = self.window;
        let idle = self.cancel.is_none() && !self.signing && !self.quitting;
        visible(window, FOLDER_OPTIONS, checked(window, AS_DRIVE) && idle);
        for id in [FOLDER, BROWSE, AS_DRIVE, INPUT, LOGIN, REGISTER, SWITCH] {
            enable(window, id, idle);
        }
        enable(window, LETTER, idle && checked(window, AS_DRIVE));
        enable(window, LANGUAGE, !self.connecting);
        if let Some(cancelled) = &self.browser_cancel {
            enable(
                window,
                SWITCH,
                !self.quitting && !cancelled.load(Ordering::Relaxed),
            );
        }
        label(window, TOGGLE, self.action_label());
        enable(
            window,
            TOGGLE,
            self.signed && !self.stopping() && !self.quitting,
        );
        enable(window, OPEN, self.bound);
        label(window, OPEN, self.language.text(self.open_label()));
    }

    fn open_label(&self) -> Text {
        if self.settings.mode == MountMode::Drive && drive::Drive::attached(self.settings.letter) {
            Text::OpenDrive
        } else {
            Text::OpenFolder
        }
    }

    fn status_text(&self) -> String {
        let summary = self.language.text(self.status);
        match &self.detail {
            Some(detail) => format!("{summary} {}", self.language.describe(detail.as_ref())),
            None => summary.into(),
        }
    }

    fn refresh_status(&mut self) {
        let text = self.status_text();
        label(self.window, STATUS, &text);
        self.tray.update(&text);
    }

    fn set_status(&mut self, status: Text) {
        self.status = status;
        self.detail = None;
        self.refresh_status();
    }

    fn set_error(&mut self, status: Text, error: Error) {
        self.status = status;
        self.detail = Some(error);
        self.refresh_status();
    }

    fn start(&mut self) -> Result<()> {
        if self.cancel.is_some() || !self.signed || self.quitting {
            return Ok(());
        }
        let path = PathBuf::from(text(self.window, FOLDER));
        if !path.is_absolute() {
            self.folder_expanded = checked(self.window, AS_DRIVE);
            self.layout();
            unsafe {
                SetFocus(GetDlgItem(self.window, FOLDER));
            }
            return Err(Text::FolderRequired.into());
        }
        let previous = self.settings.clone();
        let mut requested = previous.clone();
        requested.folder = path;
        requested.mode = if checked(self.window, AS_DRIVE) {
            MountMode::Drive
        } else {
            MountMode::Folder
        };
        if let Some(letter) = text(self.window, LETTER).to_string_lossy().chars().next() {
            requested.letter = letter;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let notices = self.notices.clone();
        let running = cancel.clone();
        thread::Builder::new()
            .name("disk-sync".into())
            .spawn(move || {
                let result = runtime::run_desktop(
                    &previous,
                    requested,
                    &running,
                    || notices.send(Event::Connected),
                    |progress| notices.send(Event::Progress(progress)),
                );
                notices.send(Event::Finished(result));
            })?;
        self.cancel = Some(cancel);
        self.connecting = true;
        self.set_status(Text::Connecting);
        self.folder_expanded = false;
        self.layout();
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            self.set_status(Text::Finishing);
            self.refresh_controls();
        }
        Ok(())
    }

    fn login(&mut self) -> Result<()> {
        if self.signing || self.signed || self.quitting {
            return Ok(());
        }
        let input = text(self.window, INPUT).to_string_lossy().trim().to_owned();
        if matches!(self.mode, LoginMode::Client) {
            let client_id = self.project_client_id.as_deref().unwrap_or(&input);
            if self.project_client_id.is_some() && credentials::uses_browser_callback()? {
                let login = credentials::BrowserLogin::new(client_id)?;
                shell_open(
                    self.window,
                    w!("open"),
                    OsStr::new(login.request.url.as_str()),
                )?;
                let cancelled = Arc::new(AtomicBool::new(false));
                let running = cancelled.clone();
                let notices = self.notices.clone();
                let language = self.language;
                thread::Builder::new()
                    .name("browser-sign-in".into())
                    .spawn(move || {
                        notices.send(Event::BrowserCode(login.receive(&running, language)));
                    })?;
                self.browser_cancel = Some(cancelled);
                self.signing = true;
                self.layout();
                self.set_status(Text::ApproveInBrowser);
                return Ok(());
            }
            let request = credentials::authorization(client_id)?;
            shell_open(self.window, w!("open"), OsStr::new(request.url.as_str()))?;
            self.mode = LoginMode::Code(Arc::new(request));
            label(self.window, INPUT, "");
            self.layout();
            self.set_status(Text::GrantAccess);
            unsafe {
                SetFocus(GetDlgItem(self.window, INPUT));
            }
            return Ok(());
        }
        if input.is_empty() {
            return Err(Text::SignInRequired.into());
        }
        let request = match &self.mode {
            LoginMode::Code(value) => Some(value.clone()),
            _ => None,
        };
        self.finish_login(request, input)
    }

    fn finish_login(
        &mut self,
        request: Option<Arc<credentials::Authorization>>,
        input: String,
    ) -> Result<()> {
        let notices = self.notices.clone();
        thread::Builder::new()
            .name("disk-login".into())
            .spawn(move || {
                let result = match request {
                    Some(request) => credentials::exchange(&request, &input)
                        .and_then(|token| credentials::save(&token)),
                    None => credentials::save(&input),
                };
                notices.send(Event::Signed(result));
            })?;
        label(self.window, INPUT, "");
        self.signing = true;
        self.set_status(Text::CheckingAccess);
        self.refresh_controls();
        Ok(())
    }

    fn action(&mut self, action: i32) -> Result<()> {
        match action {
            SHOW => tray::show(self.window),
            HIDE => tray::hide(self.window, self.tray.added, self.language),
            LANGUAGE => self.change_language()?,
            AS_DRIVE => {
                self.folder_expanded = false;
                self.layout();
            }
            FOLDER_OPTIONS
                if checked(self.window, AS_DRIVE)
                    && self.cancel.is_none()
                    && !self.signing
                    && !self.quitting =>
            {
                self.folder_expanded = !self.folder_expanded;
                self.layout();
                if self.folder_expanded {
                    unsafe {
                        SetFocus(GetDlgItem(self.window, FOLDER));
                    }
                }
            }
            AUTOSTART => {
                if let Err(error) = runtime::gui_startup(checked(self.window, AUTOSTART)) {
                    check(self.window, AUTOSTART, runtime::gui_startup_enabled()?);
                    return Err(error);
                }
            }
            RESET_TRAY => {
                self.tray.added = false;
                self.refresh_status();
            }
            MENU => {
                let selected = self.tray.menu(
                    self.language,
                    &self.status_text(),
                    self.action_label(),
                    self.signed && !self.stopping() && !self.quitting,
                    self.bound.then(|| self.open_label()),
                )?;
                if selected != 0 {
                    post_action(self.window, selected);
                }
            }
            EXIT => {
                self.quitting = true;
                if let Some(cancelled) = &self.browser_cancel {
                    cancelled.store(true, Ordering::Relaxed);
                }
                self.pause()?;
                if self.signing {
                    self.set_status(Text::FinishingSignIn);
                }
            }
            OPEN if self.bound => {
                let path = if matches!(self.open_label(), Text::OpenDrive) {
                    drive::Drive::path(self.settings.letter)
                } else {
                    self.settings.folder.clone()
                };
                shell_open(self.window, w!("explore"), path.as_os_str())?
            }
            FILE_STATUS if self.bound => {
                shell_open(self.window, w!("explore"), self.settings.folder.as_os_str())?
            }
            TOGGLE if self.signed && !self.stopping() && !self.quitting => {
                if self.cancel.is_some() {
                    self.pause()?;
                } else {
                    self.start()?;
                }
            }
            BROWSE if self.cancel.is_none() && !self.signing => {
                if let Some(path) = browse(self.window, self.language) {
                    label(self.window, FOLDER, path);
                }
            }
            REGISTER if !self.signed && !self.signing && self.project_client_id.is_none() => {
                message(
                    self.window,
                    self.language.text(Text::Registration),
                    MB_ICONINFORMATION,
                );
                shell_open(
                    self.window,
                    w!("open"),
                    OsStr::new("https://oauth.yandex.ru/client/new"),
                )?;
            }
            SWITCH => {
                if let Some(cancelled) = &self.browser_cancel {
                    cancelled.store(true, Ordering::Relaxed);
                    self.set_status(Text::FinishingSignIn);
                    self.refresh_controls();
                } else if self.cancel.is_none() && !self.signing && !self.quitting {
                    self.mode = if !self.signed && matches!(self.mode, LoginMode::Client) {
                        LoginMode::Token
                    } else {
                        LoginMode::Client
                    };
                    self.signed = false;
                    label(self.window, INPUT, "");
                    self.layout();
                    self.set_status(Text::SignInToConnect);
                    unsafe {
                        SetFocus(GetDlgItem(
                            self.window,
                            if self.project_login() { LOGIN } else { INPUT },
                        ));
                    }
                }
            }
            LOGIN => self.login()?,
            _ => {}
        }
        Ok(())
    }

    fn notifications(&mut self) -> Result<()> {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::BrowserCode(result) => {
                    let cancelled = self
                        .browser_cancel
                        .take()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed));
                    self.signing = false;
                    self.layout();
                    if cancelled || self.quitting {
                        self.set_status(Text::LoginCancelled);
                    } else {
                        match result {
                            Ok((request, code)) => {
                                self.finish_login(Some(Arc::new(request)), code)?
                            }
                            Err(error) => self.set_error(Text::SignInFailed, error),
                        }
                    }
                }
                Event::Signed(result) => {
                    self.signing = false;
                    if let Err(error) = result {
                        self.set_error(Text::SignInFailed, error);
                    } else {
                        self.signed = true;
                        self.mode = LoginMode::Client;
                        self.set_status(Text::ChooseAndConnect);
                    }
                    self.layout();
                }
                Event::Connected => {
                    self.settings = Settings::load()?;
                    self.bound = true;
                    self.connecting = false;
                    self.refresh_controls();
                }
                Event::Progress(progress) if !self.stopping() => match progress {
                    runtime::Progress::Connecting => self.set_status(Text::Connecting),
                    runtime::Progress::Syncing => self.set_status(Text::Syncing),
                    runtime::Progress::Current => self.set_status(Text::Current),
                    runtime::Progress::Retrying(error) => {
                        self.set_error(Text::Retrying, error.into())
                    }
                },
                Event::Finished(result) => {
                    let paused = self.stopping() && !self.quitting;
                    self.cancel = None;
                    self.connecting = false;
                    self.settings = Settings::load()?;
                    self.bound = cloud::binding(&self.settings.folder)
                        .ok()
                        .flatten()
                        .is_some();
                    if paused {
                        self.settings.resume = false;
                        self.settings.save()?;
                    }
                    match result {
                        Ok(()) => self.set_status(Text::Stopped),
                        Err(error) => self.set_error(Text::ConnectFailed, error),
                    }
                    self.refresh_controls();
                }
                Event::Progress(_) => {}
            }
        }
        Ok(())
    }
}

fn post_action(window: HWND, action: i32) {
    unsafe {
        PostMessageW(window, ACTION, action as usize, 0);
    }
}

unsafe extern "system" fn dialog(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    let action = match msg {
        WM_INITDIALOG => return 1,
        WM_CLOSE => HIDE,
        WM_SIZE if wp == SIZE_MINIMIZED as usize => HIDE,
        WM_COMMAND if (wp & 0xffff) == LANGUAGE as usize && wp >> 16 == CBN_SELCHANGE as usize => {
            LANGUAGE
        }
        WM_COMMAND if wp >> 16 == BN_CLICKED as usize => match wp as i32 {
            IDCANCEL => HIDE,
            id => id,
        },
        TRAY_CALLBACK => match tray::on_click(lp as u32 & 0xffff) {
            Some(action) => action,
            None => return 0,
        },
        id if id != 0 && id == TASKBAR_CREATED.load(Ordering::Relaxed) => RESET_TRAY,
        _ => return 0,
    };
    post_action(window, action);
    1
}

fn run() -> Result<()> {
    let startup = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--startup");
    let instance = crate::instance::Instance::profile()?;
    let Some(mutex) = instance.claim()? else {
        if startup {
            return Ok(());
        }
        for _ in 0..40 {
            let mut window = ptr::null_mut();
            loop {
                window =
                    unsafe { FindWindowExW(ptr::null_mut(), window, w!("#32770"), ptr::null()) };
                if window.is_null() {
                    break;
                }
                if !unsafe { GetPropW(window, instance.window.as_ptr()) }.is_null() {
                    post_action(window, SHOW);
                    return Ok(());
                }
            }
            if instance.console_running()? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        return Ok(());
    };
    drive::cleanup()?;
    let settings = Settings::load()?;
    let window = unsafe {
        SetProcessDPIAware();
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        CreateDialogParamW(
            GetModuleHandleW(ptr::null()),
            101usize as *const u16,
            ptr::null_mut(),
            Some(dialog),
            0,
        )
    };
    if window.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    if unsafe { SetPropW(window, instance.window.as_ptr(), mutex.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut app = App::new(window, settings)?;
    label(window, FOLDER, &app.settings.folder);
    unsafe {
        SendDlgItemMessageW(window, INPUT, EM_SETLIMITTEXT, 4096, 0);
    }
    app.apply_language();
    if !startup {
        tray::show(window);
    }
    if app.signed && app.settings.resume {
        app.start()?;
    }
    // Если Проводник ещё запускается, повторяем добавление значка по таймеру.
    unsafe {
        SetTimer(window, 1, 5000, None);
    }
    let mut msg: MSG = unsafe { mem::zeroed() };
    loop {
        let got = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if got == -1 {
            return Err(io::Error::last_os_error().into());
        }
        if got == 0 {
            break;
        }
        let result = if msg.hwnd == window && msg.message == ACTION {
            app.action(msg.wParam as i32)
        } else {
            if msg.hwnd == window && msg.message == WM_TIMER && !app.tray.added {
                app.refresh_status();
            } else if msg.message != WAKE && unsafe { IsDialogMessageW(window, &msg) } == 0 {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        };
        if let Err(error) = result.and_then(|_| app.notifications()) {
            if unsafe { IsWindowVisible(window) } != 0 {
                message(
                    window,
                    &app.language.describe(error.as_ref()),
                    MB_ICONWARNING,
                );
            }
            app.set_error(Text::ActionFailed, error);
        }
        if app.quitting && !app.signing && app.cancel.is_none() {
            break;
        }
    }
    drop(app);
    unsafe {
        KillTimer(window, 1);
        RemovePropW(window, instance.window.as_ptr());
        DestroyWindow(window);
    }
    Ok(())
}

pub fn desktop() -> ExitCode {
    let com = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let result = run();
    if com >= 0 {
        unsafe {
            CoUninitialize();
        }
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            message(
                ptr::null_mut(),
                &Language::preferred().describe(error.as_ref()),
                MB_ICONERROR,
            );
            ExitCode::FAILURE
        }
    }
}
