use super::{EXIT, OPEN, SHOW, TOGGLE, TRAY_CALLBACK};
use crate::{
    Result,
    i18n::{Language, Text},
    wide,
};
use std::{io, mem, ptr};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::{Shell::*, WindowsAndMessaging::*};
use windows_sys::core::w;

pub struct Tray {
    data: NOTIFYICONDATAW,
    owns_icon: bool,
    pub added: bool,
}

impl Tray {
    pub fn new(window: HWND) -> Self {
        let mut stock: SHSTOCKICONINFO = unsafe { mem::zeroed() };
        stock.cbSize = size_of::<SHSTOCKICONINFO>() as u32;
        let owns_icon =
            unsafe { SHGetStockIconInfo(SIID_DRIVENET, SHGSI_ICON | SHGSI_SMALLICON, &mut stock) }
                >= 0;
        let icon = if owns_icon {
            stock.hIcon
        } else {
            unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
        };
        let mut data: NOTIFYICONDATAW = unsafe { mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = window;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = icon;
        data.uCallbackMessage = TRAY_CALLBACK;
        unsafe {
            SendMessageW(window, WM_SETICON, ICON_SMALL as usize, icon as isize);
        }
        Self {
            data,
            owns_icon,
            added: false,
        }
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
        open: bool,
    ) -> Result<i32> {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let toggle_flags = if enabled { MF_STRING } else { MF_GRAYED };
        let open_flags = if open { MF_STRING } else { MF_GRAYED };
        let summary = status.lines().next().unwrap_or(status).replace('&', "&&");
        let items = [
            (MF_GRAYED, 0, summary.as_str()),
            (MF_SEPARATOR, 0, ""),
            (MF_STRING, SHOW, language.text(Text::OpenApp)),
            (open_flags, OPEN, language.text(Text::OpenFolder)),
            (toggle_flags, TOGGLE, action),
            (MF_SEPARATOR, 0, ""),
            (MF_STRING, EXIT, language.text(Text::Exit)),
        ];
        let mut position = POINT { x: 0, y: 0 };
        unsafe {
            for (flags, id, label) in items {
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
            if self.owns_icon {
                DestroyIcon(self.data.hIcon);
            }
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
