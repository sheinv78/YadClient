use super::location_id;
use crate::Result;
use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Provider::{
    StorageProviderHydrationPolicy, StorageProviderInSyncPolicy, StorageProviderPopulationPolicy,
    StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
};
use windows::Storage::StorageFolder;
use windows::core::{GUID, HSTRING};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const PROVIDER: GUID = GUID::from_u128(0xa734d8db_26e6_42da_ae99_a46d07a81a7c);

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

fn root_id(path: &Path) -> Result<HSTRING> {
    let (file, volume) = location_id(path)?;
    Ok(format!("YadClient!{}!{volume:08x}-{file:016x}", user_sid()?).into())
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

pub(super) fn register(path: &Path, identity: &[u8]) -> Result<()> {
    let id = root_id(path)?;
    let folder = StorageFolder::GetFolderFromPathAsync(&shell_path(path))?.join()?;
    let name = folder.Name()?;
    let executable = std::env::current_exe()?;
    let gui = executable.with_file_name("yadclient-gui.exe");
    let executable = if gui.is_file() { gui } else { executable };
    let mut icon = shell_path(&executable).to_os_string();
    icon.push(",-102");
    let icon = HSTRING::from(icon.as_os_str());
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
    let id = root_id(path)?;
    if lookup(&id)?.is_none() {
        return Ok(false);
    }
    StorageProviderSyncRootManager::Unregister(&id)?;
    Ok(true)
}
