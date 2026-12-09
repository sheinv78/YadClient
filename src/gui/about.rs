use super::{shell_open, wide};
use crate::{
    Result,
    i18n::{Language, Text},
};
use std::{ffi::OsStr, mem, ptr};
use windows_sys::{
    Win32::{Foundation::*, System::LibraryLoader::GetModuleHandleW, UI::Controls::*},
    core::w,
};

const SOURCE: &str = "https://github.com/sheinv78/YadClient";
const LICENSE: &str = "https://github.com/sheinv78/YadClient/blob/main/LICENSE";
const WINFSP: &str = "https://github.com/winfsp/winfsp";

unsafe extern "system" fn clicked(
    window: HWND,
    event: i32,
    _: WPARAM,
    link: LPARAM,
    _: isize,
) -> i32 {
    if event == TDN_HYPERLINK_CLICKED && link != 0 {
        let target = unsafe { widestring::U16CStr::from_ptr_str(link as *const u16) };
        if let Ok(value) = target.to_string()
            && [SOURCE, LICENSE, WINFSP].contains(&value.as_str())
            && let Err(error) = shell_open(window, w!("open"), OsStr::new(&value))
        {
            super::message(
                window,
                &error.to_string(),
                windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
            );
        }
    }
    0
}

pub(super) fn show(window: HWND, language: Language) -> Result<bool> {
    let title = wide(language.text(Text::About));
    let heading = wide(concat!("YadClient ", env!("CARGO_PKG_VERSION")));
    let content = wide(format!(
        "© 2026 Vladimir Shein\n\n<a href=\"{SOURCE}\">{}</a>  ·  <a href=\"{LICENSE}\">MIT</a>\n\n{}: <a href=\"{WINFSP}\">WinFsp</a>\nWinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos",
        language.text(Text::SourceCode),
        language.text(Text::VirtualFilesystem)
    ));
    let check = wide(language.text(Text::CheckUpdates));
    let button = TASKDIALOG_BUTTON {
        nButtonID: super::CHECK_UPDATES,
        pszButtonText: check.as_ptr(),
    };
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: window,
        hInstance: unsafe { GetModuleHandleW(ptr::null()) },
        dwFlags: TDF_ENABLE_HYPERLINKS
            | TDF_POSITION_RELATIVE_TO_WINDOW
            | TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_OK_BUTTON,
        cButtons: 1,
        pButtons: &button,
        nDefaultButton: 1,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: heading.as_ptr(),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: 102usize as *const u16,
        },
        pszContent: content.as_ptr(),
        pfCallback: Some(clicked),
        ..unsafe { mem::zeroed() }
    };
    let mut selected = 0;
    let hr =
        unsafe { TaskDialogIndirect(&config, &mut selected, ptr::null_mut(), ptr::null_mut()) };
    if hr < 0 {
        return Err(format!("Cannot open About dialog: {hr:#x}").into());
    }
    Ok(selected == super::CHECK_UPDATES)
}
