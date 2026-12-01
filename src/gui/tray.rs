use super::{EXIT, FILE_STATUS, OPEN, SHOW, TOGGLE, TRAY_CALLBACK};
use crate::{
    Result,
    i18n::{Language, Text},
    wide,
};
use std::{io, mem, ptr};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::{Shell::*, WindowsAndMessaging::*};
use windows_sys::core::w;

const APP_ICON: *const u16 = 102usize as *const u16;

pub struct Tray {
    data: NOTIFYICONDATAW,
    pub added: bool,
}

impl Tray {
    pub fn new(window: HWND) -> io::Result<Self> {
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        let large_icon = unsafe { LoadIconW(instance, APP_ICON) };
        if large_icon.is_null() {
            return Err(io::Error::last_os_error());
        }
        let small_icon = unsafe {
            LoadImageW(
                instance,
                APP_ICON,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            )
        };
        if small_icon.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut data: NOTIFYICONDATAW = unsafe { mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = window;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = small_icon;
        data.uCallbackMessage = TRAY_CALLBACK;
        unsafe {
            SendMessageW(window, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
            SendMessageW(window, WM_SETICON, ICON_BIG as usize, large_icon as isize);
        }
        Ok(Self { data, added: false })
    }

    pub fn update(&mut self, status: &str) {
        let mut tip = [0; 128];
        for (slot, unit) in tip[..127]
            .iter_mut()
            .zip(format!("YadClient — {status}").encode_utf16())
        {
            *slot = unit;
        }
        self.data.szTip = tip;
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) } != 0 {
            self.added = true;
            return;
        }
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &self.data) } != 0;
        if self.added {
            self.data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            unsafe {
                Shell_NotifyIconW(NIM_SETVERSION, &self.data);
            }
        }
    }

    pub fn menu(
        &self,
        language: Language,
        status: &str,
        action: &str,
        enabled: bool,
        open: Option<Text>,
    ) -> Result<i32> {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let toggle_flags = if enabled { MF_STRING } else { MF_GRAYED };
        let open_flags = if open.is_some() { MF_STRING } else { MF_GRAYED };
        let summary = status.lines().next().unwrap_or(status).replace('&', "&&");
        let items = [
            (MF_GRAYED, 0, summary.as_str()),
            (MF_SEPARATOR, 0, ""),
            (MF_STRING, SHOW, language.text(Text::OpenApp)),
            (
                open_flags,
                OPEN,
                language.text(open.unwrap_or(Text::OpenFolder)),
            ),
            (MF_STRING, FILE_STATUS, language.text(Text::FileStatus)),
            (toggle_flags, TOGGLE, action),
            (MF_SEPARATOR, 0, ""),
            (MF_STRING, EXIT, language.text(Text::Exit)),
        ];
        let mut position = POINT { x: 0, y: 0 };
        unsafe {
            for (flags, id, label) in items {
                if id == FILE_STATUS && !matches!(open, Some(Text::OpenDrive)) {
                    continue;
                }
                AppendMenuW(menu, flags, id as usize, wide(label).as_ptr());
            }
            SetMenuDefaultItem(menu, SHOW as u32, 0);
            GetCursorPos(&mut position);
            SetForegroundWindow(self.data.hWnd);
            let choice = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                position.x,
                position.y,
                0,
                self.data.hWnd,
                ptr::null(),
            );
            DestroyMenu(menu);
            PostMessageW(self.data.hWnd, WM_NULL, 0, 0);
            Ok(choice)
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if self.added {
                Shell_NotifyIconW(NIM_DELETE, &self.data);
            }
            SendMessageW(self.data.hWnd, WM_SETICON, ICON_SMALL as usize, 0);
            DestroyIcon(self.data.hIcon);
        }
    }
}

pub fn show(window: HWND) {
    unsafe {
        ShowWindow(window, SW_RESTORE);
        SetForegroundWindow(window);
    }
}

pub fn on_click(event: u32) -> Option<i32> {
    match event {
        WM_CONTEXTMENU | WM_RBUTTONUP => Some(super::MENU),
        NIN_SELECT | WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(SHOW),
        key if key == NIN_SELECT + 1 => Some(SHOW),
        _ => None,
    }
}

pub fn hide(window: HWND, added: bool, language: Language) {
    if added {
        unsafe {
            ShowWindow(window, SW_HIDE);
        }
    } else {
        unsafe {
            MessageBoxW(
                window,
                wide(language.text(Text::TrayUnavailable)).as_ptr(),
                w!("YadClient"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
}
