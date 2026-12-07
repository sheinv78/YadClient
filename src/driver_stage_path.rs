use std::{io, path::PathBuf, ptr};
use windows_sys::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFilesX64, SHGetKnownFolderPath},
};

pub fn directory() -> io::Result<PathBuf> {
    let mut path = ptr::null_mut();
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFilesX64, 0, ptr::null_mut(), &mut path) };
    if result < 0 {
        unsafe { CoTaskMemFree(path.cast()) };
        return Err(io::Error::other(format!(
            "Cannot locate 64-bit Program Files (HRESULT {result:#x})"
        )));
    }
    let directory = unsafe { widestring::U16CStr::from_ptr_str(path) }.to_os_string();
    unsafe { CoTaskMemFree(path.cast()) };
    Ok(PathBuf::from(directory).join("YadClient Driver Setup"))
}
