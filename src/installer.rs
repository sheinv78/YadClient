use crate::{Result, gui};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::{
    Foundation::{ERROR_INSTALL_FAILURE, ERROR_SUCCESS},
    System::ApplicationInstallationAndServicing::{MsiGetPropertyW, MsiSetPropertyW},
};
use windows_sys::core::w;

fn prepare(session: u32) -> Result<()> {
    let mut buffer = vec![0u16; 32768];
    let mut length = buffer.len() as u32;
    let result = unsafe {
        MsiGetPropertyW(
            session,
            w!("INSTALLFOLDER"),
            buffer.as_mut_ptr(),
            &mut length,
        )
    };
    if result != ERROR_SUCCESS || length == 0 {
        return Err("Missing installer target directory".into());
    }
    let expected =
        PathBuf::from(OsString::from_wide(&buffer[..length as usize])).join("yadclient-gui.exe");
    if gui::stop_installed_at(&expected)?
        && unsafe { MsiSetPropertyW(session, w!("YadDesktopWasRunning"), w!("1")) } != ERROR_SUCCESS
    {
        return Err("Could not record desktop restart".into());
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn PrepareYadClient(session: u32) -> u32 {
    match std::panic::catch_unwind(|| prepare(session)) {
        Ok(Ok(())) => ERROR_SUCCESS,
        _ => ERROR_INSTALL_FAILURE,
    }
}
