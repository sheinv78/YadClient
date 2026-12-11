mod about;
mod tray;
mod updates;

use crate::{
    Error, Provider, Result, credentials, drive,
    i18n::{Language, Text},
    runtime,
    settings::Settings,
    wide,
};
use std::ffi::{OsStr, OsString};
use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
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
    Controls::{
        EM_SETLIMITTEXT, EM_SETPASSWORDCHAR, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX,
        InitCommonControlsEx, NMHDR, TCN_SELCHANGE,
    },
    Input::KeyboardAndMouse::{EnableWindow, SetFocus},
    Shell::*,
    WindowsAndMessaging::*,
};
use windows_sys::core::w;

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
const LETTER_LABEL: i32 = 1016;
const LETTER: i32 = 1017;
const AUTOSTART: i32 = 1018;
const HIDE: i32 = 1020;
const SHOW: i32 = 1021;
const MENU: i32 = 1022;
const RESET_TRAY: i32 = 1023;
const ABOUT: i32 = 1025;
const CHECK_UPDATES: i32 = 1031;
const CLOUD: i32 = 1026;
const PASSWORD_HINT: i32 = 1029;
const FOOTER_LINE: i32 = 1030;
const SELECT_PROVIDER: u32 = WM_APP + 4;
const EMAIL_LABEL: i32 = 1027;
const EMAIL: i32 = 1028;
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

struct CloudPane {
    provider: Provider,
    window: HWND,
    active: bool,
    input: OsString,
    email: OsString,
    letter: char,
    settings: Settings,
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

impl CloudPane {
    fn new(window: HWND, provider: Provider, settings: Settings) -> Result<Self> {
        let (sender, events) = mpsc::channel();
        let signed = (provider.module().signed_in)();
        let bound = false;
        let status = if signed {
            Text::Stopped
        } else {
            provider.module().sign_in
        };
        let language = settings.language.unwrap_or_else(Language::system);
        Ok(Self {
            provider,
            window,
            active: false,
            input: OsString::new(),
            email: OsString::new(),
            letter: settings.letter,
            settings,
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

    fn hide_form(&mut self) {
        self.input = text(self.window, INPUT);
        label(self.window, INPUT, "");
        self.email = text(self.window, EMAIL);
        self.letter = self.selected_letter();
        self.active = false;
    }

    fn selected_letter(&self) -> char {
        if self.active {
            text(self.window, LETTER)
                .to_string_lossy()
                .chars()
                .next()
                .unwrap_or(self.letter)
        } else {
            self.letter
        }
    }

    fn show_form(&mut self) {
        self.active = true;
        let window = self.window;
        unsafe {
            SendDlgItemMessageW(window, LETTER, CB_RESETCONTENT, 0, 0);
        }
        let mut index = 0;
        for letter in 'D'..='Z' {
            if letter == self.letter || drive::available(letter) {
                unsafe {
                    SendDlgItemMessageW(
                        window,
                        LETTER,
                        CB_ADDSTRING,
                        0,
                        wide(format!("{letter}:")).as_ptr() as isize,
                    );
                    if letter == self.letter {
                        SendDlgItemMessageW(window, LETTER, CB_SETCURSEL, index, 0);
                    }
                }
                index += 1;
            }
        }
        self.apply_language();
        label(window, INPUT, &self.input);
        label(window, EMAIL, &self.email);
    }

    fn stopping(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    }

    fn can_open(&self) -> bool {
        self.bound && !self.stopping() && !self.quitting
    }

    fn can_toggle(&self) -> bool {
        self.signed && !self.stopping() && !self.quitting
    }

    fn action_label(&self) -> &'static str {
        self.language.text(if self.cancel.is_some() {
            Text::Pause
        } else if self.settings.drive_label.is_some() {
            Text::Resume
        } else {
            Text::Connect
        })
    }

    fn apply_language(&mut self) {
        let language = self.language;
        let title = format!(
            "{} ({})",
            language.text(self.provider.module().title),
            env!("CARGO_PKG_VERSION")
        );
        unsafe {
            SetWindowTextW(self.window, wide(title).as_ptr());
        }
        for (id, message) in [
            (PASSWORD_HINT, Text::MailPasswordHint),
            (LETTER_LABEL, Text::DriveLetter),
            (
                REGISTER,
                if self.provider.module().password.is_some() {
                    Text::CreateMailPassword
                } else {
                    Text::CreateApp
                },
            ),
            (EMAIL_LABEL, Text::MailEmail),
            (STATUS_LABEL, Text::Status),
            (OPEN, Text::OpenDrive),
        ] {
            label(self.window, id, language.text(message));
        }
        self.layout();
        self.refresh_status();
    }

    fn layout(&self) {
        if !self.active {
            return;
        }
        let window = self.window;
        let project_login = self.project_login();
        let password_login = self.provider.module().password.is_some();
        let password_form = password_login && !self.signed;
        position(window, EMAIL_LABEL, 12, 79, 205, 11);
        position(window, EMAIL, 12, 92, 214, 15);
        let account_y = if password_form { 113 } else { 79 };
        position(window, LABEL, 12, account_y + 2, 205, 11);
        position(window, INPUT, 12, account_y + 15, 214, 15);
        position(
            window,
            REGISTER,
            12,
            account_y + 36,
            if password_form { 132 } else { 102 },
            16,
        );
        visible(window, PASSWORD_HINT, password_form);
        let (status_y, switch_x, switch_y) = if self.signed {
            (account_y + 22, 220, account_y)
        } else if project_login {
            (account_y + 24, 155, account_y + 1)
        } else if password_form {
            (account_y + 67, 119, account_y + 36)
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
        position(window, STATUS_LABEL, 12, status_y + 3, 302, 10);
        position(window, STATUS, 12, status_y + 15, 302, 21);
        position(window, TOGGLE, 12, status_y + 38, 80, 17);
        position(window, OPEN, 96, status_y + 38, 80, 17);
        let footer_y = status_y + if self.signed { 64 } else { 39 };
        position(window, FOOTER_LINE, 12, footer_y, 302, 1);
        position(window, ABOUT, 180, footer_y + 8, 72, 17);
        position(window, EXIT, 256, footer_y + 8, 58, 17);
        let mut size = RECT {
            left: 0,
            top: 0,
            right: 326,
            bottom: footer_y + 32,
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
            (_, false) if password_login => (Text::MailPassword, Text::SignIn, Text::SignInAgain),
            (_, true) => (
                self.provider.module().connected,
                Text::SignIn,
                Text::SignInAgain,
            ),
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
        visible(window, EMAIL_LABEL, password_form);
        visible(window, EMAIL, password_form);
        visible(window, SWITCH, !password_form);
        visible(window, LOGIN, !self.signed);
        visible(
            window,
            REGISTER,
            !self.signed && !project_login && matches!(self.mode, LoginMode::Client),
        );
        visible(window, TOGGLE, self.signed);
        visible(window, OPEN, self.signed);
        let mask = if !password_login && matches!(self.mode, LoginMode::Client) {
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
        self.provider.module().password.is_none()
            && !self.signed
            && matches!(self.mode, LoginMode::Client)
            && self.project_client_id.is_some()
    }

    fn refresh_controls(&self) {
        if !self.active {
            return;
        }
        let window = self.window;
        let idle = self.cancel.is_none() && !self.signing && !self.quitting;
        for id in [LETTER, EMAIL, INPUT, LOGIN, REGISTER, SWITCH] {
            enable(window, id, idle);
        }
        if let Some(cancelled) = &self.browser_cancel {
            enable(
                window,
                SWITCH,
                !self.quitting && !cancelled.load(Ordering::Relaxed),
            );
        }
        label(window, TOGGLE, self.action_label());
        enable(window, TOGGLE, self.can_toggle());
        enable(window, OPEN, self.can_open());
    }

    fn status_text(&self) -> String {
        let summary = self.language.text(self.status);
        match &self.detail {
            Some(detail) => format!("{summary} {}", self.language.describe(detail.as_ref())),
            None => summary.into(),
        }
    }

    fn refresh_status(&mut self) {
        if self.active {
            label(self.window, STATUS, self.status_text());
        }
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
        let mut requested = self.settings.clone();
        requested.letter = self.selected_letter();
        self.letter = requested.letter;
        let cancel = Arc::new(AtomicBool::new(false));
        let provider = self.provider;
        let notices = self.notices.clone();
        let running = cancel.clone();
        thread::Builder::new()
            .name("disk-sync".into())
            .spawn(move || {
                let result = runtime::run_desktop(
                    provider,
                    requested,
                    &running,
                    || notices.send(Event::Connected),
                    |progress| notices.send(Event::Progress(progress)),
                );
                notices.send(Event::Finished(result));
            })?;
        self.cancel = Some(cancel);
        self.connecting = true;
        self.set_status(self.provider.module().connecting);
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
        if let Some(auth) = &self.provider.module().password {
            let email = text(self.window, EMAIL).to_string_lossy().into_owned();
            if email.trim().is_empty() || input.is_empty() {
                return Err(Text::MailCredentials.into());
            }
            let notices = self.notices.clone();
            thread::Builder::new()
                .name("mail-login".into())
                .spawn(move || {
                    notices.send(Event::Signed((auth.save)(&email, &input)));
                })?;
            label(self.window, INPUT, "");
            self.signing = true;
            self.set_status(Text::MailChecking);
            self.refresh_controls();
            return Ok(());
        }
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
        self.input.clear();
        if self.active {
            label(self.window, INPUT, "");
        }
        self.signing = true;
        self.set_status(Text::CheckingAccess);
        self.refresh_controls();
        Ok(())
    }

    fn action(&mut self, action: i32) -> Result<()> {
        match action {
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
            OPEN if self.can_open() => {
                shell_open(
                    self.window,
                    w!("explore"),
                    drive::Drive::path(self.settings.letter).as_os_str(),
                )?;
            }
            TOGGLE if self.can_toggle() => {
                if self.cancel.is_some() {
                    self.pause()?;
                } else {
                    self.start()?;
                }
            }
            REGISTER
                if !self.signed && !self.signing && self.provider.module().password.is_some() =>
            {
                shell_open(
                    self.window,
                    w!("open"),
                    OsStr::new(
                        self.provider
                            .module()
                            .password
                            .as_ref()
                            .unwrap()
                            .settings_url,
                    ),
                )?;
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
                    self.set_status(self.provider.module().sign_in);
                    unsafe {
                        SetFocus(GetDlgItem(
                            self.window,
                            if self.provider.module().password.is_some() {
                                EMAIL
                            } else if self.project_login() {
                                LOGIN
                            } else {
                                INPUT
                            },
                        ));
                    }
                }
            }
            LOGIN => self.login()?,
            _ => {}
        }
        Ok(())
    }

    fn notifications(&mut self) -> Result<bool> {
        let mut handled = false;
        while let Ok(event) = self.events.try_recv() {
            handled = true;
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
                    self.settings = Settings::load_for(self.provider)?;
                    self.bound = true;
                    self.connecting = false;
                    self.refresh_controls();
                }
                Event::Progress(progress) if !self.stopping() => match progress {
                    runtime::Progress::Connecting => {
                        self.set_status(self.provider.module().connecting)
                    }
                    runtime::Progress::Syncing => self.set_status(Text::Syncing),
                    runtime::Progress::Current => self.set_status(Text::Current),
                    runtime::Progress::DeleteFailed(error) => {
                        self.set_error(Text::DeleteFailed, error.into())
                    }
                    runtime::Progress::Retrying(error) => {
                        self.set_error(Text::Retrying, error.into())
                    }
                },
                Event::Finished(result) => {
                    let paused = self.stopping() && !self.quitting;
                    self.cancel = None;
                    self.connecting = false;
                    self.settings = Settings::load_for(self.provider)?;
                    self.bound = false;
                    if paused {
                        self.settings =
                            Settings::update(self.provider, |settings| settings.resume = false)?;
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
        Ok(handled)
    }
}

mod desktop;
use desktop::Desktop;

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
        WM_NOTIFY
            if wp == CLOUD as usize
                && lp != 0
                && unsafe { (*(lp as *const NMHDR)).code } == TCN_SELCHANGE =>
        {
            CLOUD
        }
        WM_COMMAND
            if wp >> 16 == CBN_SELCHANGE as usize
                && matches!((wp & 0xffff) as i32, LANGUAGE | LETTER) =>
        {
            (wp & 0xffff) as i32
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

fn existing_window(instance: &crate::instance::Instance) -> Option<HWND> {
    let mut window = ptr::null_mut();
    loop {
        window = unsafe { FindWindowExW(ptr::null_mut(), window, w!("#32770"), ptr::null()) };
        if window.is_null() {
            return None;
        }
        if !unsafe { GetPropW(window, instance.window.as_ptr()) }.is_null() {
            return Some(window);
        }
    }
}

pub(crate) fn stop_installed() -> Result<()> {
    let expected = std::env::current_exe()?.with_file_name("yadclient-gui.exe");
    stop_installed_at(&expected).map(|_| ())
}

pub(crate) fn stop_installed_at(expected: &std::path::Path) -> Result<bool> {
    let mut desktop_was_running = false;
    for provider in Provider::ALL {
        desktop_was_running |= stop_profile_at(expected, provider)?;
    }
    Ok(desktop_was_running)
}

fn stop_profile_at(expected: &std::path::Path, provider: Provider) -> Result<bool> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::*;
    let instance = crate::instance::Instance::profile(provider)?;
    if let Some(window) = existing_window(&instance) {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
        }
        let raw =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | 0x00100000, FALSE, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut path = vec![0u16; 32768];
        let mut length = path.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut length)
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let actual = std::path::PathBuf::from(OsString::from_wide(&path[..length as usize]));
        if actual != expected {
            return Ok(false);
        }
        if unsafe { PostMessageW(window, ACTION, EXIT as usize, 0) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let queue_size = || -> Option<usize> {
            let mut total = 0;
            for provider in Provider::ALL {
                if let Some(user) = Settings::load_for(provider).ok()?.drive_label {
                    total +=
                        crate::volume::pending_count(&provider.directory().ok()?, &user.account)
                            .ok()?;
                }
            }
            Some(total)
        };
        // Старые версии перед выходом отправляют всю очередь. Пока она уменьшается,
        // даём клиенту закончить, сохраняя тайм-аут для действительно зависшего процесса.
        let mut remaining = queue_size();
        let mut last_progress = std::time::Instant::now();
        loop {
            match unsafe { WaitForSingleObject(process.as_raw_handle(), 2000) } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error().into()),
            }
            if let Some(count) = queue_size()
                && remaining.is_none_or(|old| count < old)
            {
                remaining = Some(count);
                last_progress = std::time::Instant::now();
            }
            if last_progress.elapsed() >= Duration::from_secs(90) {
                return Err("The desktop client is still closing".into());
            }
        }
        return Ok(true);
    } else if instance.console_running()? {
        runtime::stop_volume(provider)?;
        for _ in 0..900 {
            if !instance.console_running()? {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(100));
        }
        return Err("The console client is still closing".into());
    }
    Ok(false)
}

fn run() -> Result<()> {
    let startup = std::env::args_os().skip(1).any(|arg| arg == "--startup");
    let requested = std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(Provider::from_command);
    let instance = crate::instance::Instance::profile(Provider::Yandex)?;
    let Some(mutex) = instance.claim()? else {
        if startup {
            return Ok(());
        }
        for _ in 0..40 {
            if let Some(window) = existing_window(&instance) {
                if let Some(index) = Provider::ALL.iter().position(|p| Some(*p) == requested) {
                    unsafe {
                        PostMessageW(window, SELECT_PROVIDER, index, 0);
                    }
                } else {
                    post_action(window, SHOW);
                }
                return Ok(());
            }
            if instance.console_running()? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        return Ok(());
    };
    let mut guards = Vec::new();
    for provider in Provider::ALL {
        if provider != Provider::Yandex {
            guards.push(
                crate::instance::Instance::profile(provider)?
                    .claim()?
                    .ok_or(Text::AppRunning)?,
            );
        }
        drive::cleanup_for(provider)?;
    }
    let window = unsafe {
        if InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_TAB_CLASSES,
        }) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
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
    let mut app = Desktop::new(window, requested)?;
    unsafe {
        SendDlgItemMessageW(window, INPUT, EM_SETLIMITTEXT, 4096, 0);
    }
    if !startup {
        tray::show(window);
    }
    let mut pending_driver = runtime::pending_driver_at_logon();
    app.resume_drives(pending_driver.is_some())?;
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
        let result = if msg.hwnd == window && msg.message == WM_TIMER && msg.wParam == 1 {
            if !app.clouds.iter().any(|pane| pane.quitting) {
                app.updates.tick(app.current().language);
            }
            if !app.tray.added {
                app.update_tray();
            }
            // Keep the window and Connect usable while automatic mounts wait.
            if pending_driver
                .as_ref()
                .is_some_and(|marker| !marker.is_file())
            {
                pending_driver = None;
                app.resume_drives(false)
            } else {
                Ok(())
            }
        } else if msg.hwnd == window && msg.message == ACTION {
            app.action(msg.wParam as i32)
        } else if msg.hwnd == window && msg.message == SELECT_PROVIDER {
            if let Some(provider) = Provider::ALL.get(msg.wParam) {
                app.select(*provider);
                tray::show(window);
            }
            Ok(())
        } else {
            if msg.message != WAKE && unsafe { IsDialogMessageW(window, &msg) } == 0 {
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
                    &app.current().language.describe(error.as_ref()),
                    MB_ICONWARNING,
                );
            }
            let index = app.selected;
            app.clouds[index].set_error(Text::ActionFailed, error);
            app.update_tray();
        }
        if app
            .clouds
            .iter()
            .all(|pane| pane.quitting && !pane.signing && pane.cancel.is_none())
        {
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
