use crate::{Result, i18n::Text, wide};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::{io, ptr};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Threading::*;

pub struct Instance {
    pub window: Vec<u16>,
    console: Vec<u16>,
}

fn acquire(name: &[u16]) -> Result<Option<OwnedHandle>> {
    let raw = unsafe { CreateMutexW(ptr::null(), FALSE, name.as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    Ok((!existing).then_some(handle))
}

fn exists(name: &[u16]) -> Result<bool> {
    let raw = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(false);
        }
        return Err(error.into());
    }
    drop(unsafe { OwnedHandle::from_raw_handle(raw) });
    Ok(true)
}

impl Instance {
    pub fn profile(provider: crate::Provider) -> Result<Self> {
        let profile = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
        let mut hash = DefaultHasher::new();
        profile.to_string_lossy().to_uppercase().hash(&mut hash);
        let id = hash.finish();
        // Старые графические клиенты используют то же имя независимо от папки установки.
        Ok(Self {
            window: wide(format!(
                "Local\\YadClient.Desktop.{id:016x}{}",
                provider.suffix()
            )),
            console: wide(format!(
                "Local\\YadClient.Console.{id:016x}{}",
                provider.suffix()
            )),
        })
    }

    pub fn claim(&self) -> Result<Option<OwnedHandle>> {
        acquire(&self.window)
    }
    pub fn running(&self) -> Result<bool> {
        exists(&self.window)
    }
    pub fn console_running(&self) -> Result<bool> {
        exists(&self.console)
    }

    pub fn claim_console(&self) -> Result<(OwnedHandle, OwnedHandle)> {
        let primary = self.claim()?.ok_or(Text::AppRunning)?;
        let console = acquire(&self.console)?.ok_or(Text::AppRunning)?;
        Ok((console, primary))
    }
}
