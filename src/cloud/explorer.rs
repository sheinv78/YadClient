use super::location_id;
use crate::{Result, wide};
use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr;
use std::sync::Mutex;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Provider::{
    StorageProviderHydrationPolicy, StorageProviderInSyncPolicy, StorageProviderPopulationPolicy,
    StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
};
use windows::Storage::StorageFolder;
use windows::core::{GUID, HSTRING};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    RegGetValueW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const PROVIDER: GUID = GUID::from_u128(0xa734d8db_26e6_42da_ae99_a46d07a81a7c);
// Проводник меняет общий список корней процесса даже при регистрации разных папок.
static REGISTRATION: Mutex<()> = Mutex::new(());

fn user_sid() -> io::Result<String> {
    let mut raw = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut data = [0usize;
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
    let mut used = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut used,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let value = unsafe {
        String::from_utf16_lossy(std::slice::from_raw_parts(sid, lstrlenW(sid) as usize))
    };
    unsafe { LocalFree(sid.cast()) };
    Ok(value)
}

fn root_id(path: &Path, sid: &str) -> Result<String> {
    let (file, volume) = location_id(path)?;
    Ok(format!("YadClient!{sid}!{volume:08x}-{file:016x}"))
}

// Проводник использует обычный путь DOS или UNC, в том числе после canonicalize.
fn shell_path(path: &Path) -> HSTRING {
    let mut components = path.components();
    let prefix = match components.next() {
        Some(Component::Prefix(prefix)) => prefix.kind(),
        _ => return path.as_os_str().into(),
    };
    let mut name = match prefix {
        Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", letter as char)),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            unc
        }
        _ => return path.as_os_str().into(),
    };
    name.push(components.as_path());
    name.as_os_str().into()
}

fn lookup(id: &HSTRING) -> Result<Option<StorageProviderSyncRootInfo>> {
    let roots = StorageProviderSyncRootManager::GetCurrentSyncRoots()?;
    for index in 0..roots.Size()? {
        let root = roots.GetAt(index)?;
        if root.Id()? == *id {
            return Ok(Some(root));
        }
    }
    Ok(None)
}

fn registered_value_matches(key: &str, name: &str, expected: &[u16]) -> bool {
    let mut buffer = vec![0u16; expected.len() + 1];
    let capacity = size_of_val(buffer.as_slice()) as u32;
    let mut length = capacity;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND | RRF_SUBKEY_WOW6464KEY,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut length,
        )
    };
    result == ERROR_SUCCESS && length == capacity && buffer.strip_suffix(&[0]) == Some(expected)
}

pub(crate) fn application_icon() -> Result<HSTRING> {
    let executable = std::env::current_exe()?;
    let gui = executable.with_file_name("yadclient-gui.exe");
    let executable = if gui.is_file() { gui } else { executable };
    let mut icon = shell_path(&executable).to_os_string();
    icon.push(",-102");
    Ok(HSTRING::from(icon.as_os_str()))
}

pub(crate) fn installed_registration(path: &Path) -> Result<bool> {
    let id = root_id(path, &user_sid()?)?;
    let key = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\{id}");
    Ok(registered_value_matches(
        &key,
        "IconResource",
        &application_icon()?,
    ))
}

pub(super) fn register(path: &Path, identity: &[u8], existing_root: bool) -> Result<()> {
    let _guard = REGISTRATION.lock().unwrap_or_else(|e| e.into_inner());
    let sid = user_sid()?;
    let id = root_id(path, &sid)?;
    let folder_path = shell_path(path);
    let icon = application_icon()?;
    // У подключённой папки Cloud Files уже проверил владельца и идентификатор.
    // Загружаем службы регистрации Проводника только при расхождении записей.
    if existing_root && let Some(name) = path.file_name() {
        let key =
            format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\{id}");
        if registered_value_matches(&key, "DisplayNameResource", &HSTRING::from(name))
            && registered_value_matches(&key, "IconResource", &icon)
            && registered_value_matches(&format!(r"{key}\UserSyncRoots"), &sid, &folder_path)
        {
            return Ok(());
        }
    }
    let id = HSTRING::from(id);
    let folder = StorageFolder::GetFolderFromPathAsync(&folder_path)?.join()?;
    let name = folder.Name()?;
    let context = CryptographicBuffer::CreateFromByteArray(identity)?;
    if let Some(previous) = lookup(&id)?
        && previous.Path()?.Path()? == folder.Path()?
        && previous.DisplayNameResource()? == name
        && previous.IconResource()? == icon
        && CryptographicBuffer::Compare(&previous.Context()?, &context)?
    {
        return Ok(());
    }
    let info = StorageProviderSyncRootInfo::new()?;
    info.SetId(&id)?;
    info.SetPath(&folder)?;
    info.SetDisplayNameResource(&name)?;
    info.SetIconResource(&icon)?;
    info.SetVersion(&env!("CARGO_PKG_VERSION").into())?;
    info.SetHydrationPolicy(StorageProviderHydrationPolicy::Full)?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
    info.SetInSyncPolicy(
        StorageProviderInSyncPolicy::FileLastWriteTime
            | StorageProviderInSyncPolicy::FileReadOnlyAttribute,
    )?;
    info.SetShowSiblingsAsGroup(false)?;
    // У Windows 10 версии 1709 ещё нет свойства ProviderId.
    if let Err(error) = info.SetProviderId(PROVIDER)
        && error.code().0 != windows_sys::Win32::Foundation::E_NOINTERFACE
    {
        return Err(error.into());
    }
    info.SetContext(&context)?;
    StorageProviderSyncRootManager::Register(&info)?;
    Ok(())
}

pub(super) fn unregister(path: &Path) -> Result<bool> {
    let _guard = REGISTRATION.lock().unwrap_or_else(|e| e.into_inner());
    let id = HSTRING::from(root_id(path, &user_sid()?)?);
    if lookup(&id)?.is_none() {
        return Ok(false);
    }
    StorageProviderSyncRootManager::Unregister(&id)?;
    Ok(true)
}

pub(crate) fn restore_presentation(root: &Path) -> Result<()> {
    let _guard = REGISTRATION.lock().unwrap_or_else(|e| e.into_inner());
    let sid = user_sid()?;
    let id = root_id(root, &sid)?;
    let key = format!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\{id}\UserSyncRoots"
    );
    let path = shell_path(root);
    if registered_value_matches(&key, &sid, &path) {
        return Ok(());
    }
    let Some(info) = lookup(&id.into())? else {
        return Ok(());
    };
    let folder = StorageFolder::GetFolderFromPathAsync(&path)?.join()?;
    info.SetPath(&folder)?;
    StorageProviderSyncRootManager::Register(&info)?;
    Ok(())
}
