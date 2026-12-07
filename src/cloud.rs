use crate::provider::CloudStorage;
mod explorer;
pub(crate) use explorer::{application_icon, installed_registration, restore_presentation};

use crate::disk::{Disk, Identity, Kind, Resource};
use crate::{Result, i18n::Text, wide};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::mem::{offset_of, size_of, zeroed};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::{ptr, slice};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::{CloudFilters::*, FileSystem::*};

const OWNER: &[u8] = b"YadClient/1/";
const MAX_IDENTITY: usize = 4096;

fn checked(hr: i32, operation: &str) -> Result<()> {
    if hr >= 0 {
        return Ok(());
    }
    let message = io::Error::from_raw_os_error(if (hr as u32 >> 16) == 0x8007 {
        hr & 0xffff
    } else {
        hr
    });
    Err(format!("{operation}: {message} (0x{hr:08X})").into())
}

fn open_attributes(path: &Path, access: u32, sharing: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access | FILE_READ_ATTRIBUTES)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub fn open_entry(path: &Path) -> io::Result<File> {
    open_attributes(path, 0, SHARE_ALL)
}

fn tag_info(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut tag = unsafe { zeroed::<FILE_ATTRIBUTE_TAG_INFO>() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(tag)
}

fn not_cloud_file(hr: i32) -> bool {
    hr == windows::core::HRESULT::from_win32(ERROR_NOT_A_CLOUD_FILE).0
        || hr == windows::core::HRESULT::from_win32(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT).0
}

fn root_identity(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = open_entry(path)?;
    let tag = tag_info(&file)?;
    if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(Text::DirectoryRequired.into());
    }
    // Буфер выровнен для структуры Win32 с переменным хвостом.
    let mut buffer = vec![0u64; (size_of::<CF_SYNC_ROOT_STANDARD_INFO>() + 65536).div_ceil(8)];
    let mut used = 0;
    let hr = unsafe {
        CfGetSyncRootInfoByHandle(
            file.as_raw_handle(),
            CF_SYNC_ROOT_INFO_STANDARD,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut used,
        )
    };
    if not_cloud_file(hr) {
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(Text::SeparateFolder.into());
        }
        return Ok(None);
    }
    checked(hr, "Read sync root")?;
    let info = unsafe { &*buffer.as_ptr().cast::<CF_SYNC_ROOT_STANDARD_INFO>() };
    if file_info(&file)?.0 != info.SyncRootFileId as u64 {
        return Err(Text::InsideCloudFolder.into());
    }
    let start = offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity);
    let end = start + info.SyncRootIdentityLength as usize;
    if end > used as usize || end > buffer.len() * 8 {
        return Err("Invalid sync root identity".into());
    }
    let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), end) };
    Ok(Some(bytes[start..].to_vec()))
}

pub struct Binding {
    pub account: String,
    pub generation: String,
}

impl Binding {
    fn parse(existing: &[u8]) -> Result<Self> {
        let bytes = existing
            .strip_prefix(OWNER)
            .ok_or(Text::FolderBelongsToOtherProvider)?;
        let value = std::str::from_utf8(bytes)?;
        let (account, generation) = value.split_once('\0').unwrap_or((value, ""));
        if account.is_empty() || !generation.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid cloud folder registration".into());
        }
        Ok(Self {
            account: account.into(),
            generation: generation.into(),
        })
    }
}

pub fn binding(path: &Path) -> Result<Option<Binding>> {
    root_identity(path)?
        .as_deref()
        .map(Binding::parse)
        .transpose()
}

fn register(
    path: &Path,
    account: &str,
    recover: impl FnOnce() -> Result<String>,
) -> Result<Binding> {
    if let Some(identity) = root_identity(path)? {
        let existing = Binding::parse(&identity)?;
        if existing.account != account {
            return Err(Text::FolderBelongsToOtherAccount.into());
        }
        // Сохраняем идентификатор NTFS и поколение журнала при обновлении старого клиента.
        explorer::register(path, &identity, true)?;
        return Ok(existing);
    }
    // У пустой папки новая история. Для непустой сначала проверяем журнал прежней регистрации.
    let binding = Binding {
        account: account.into(),
        generation: if fs::read_dir(path)?.next().transpose()?.is_some() {
            recover()?
        } else {
            crate::journal::unique_id()?
        },
    };
    let identity = [
        OWNER,
        account.as_bytes(),
        &[0u8],
        binding.generation.as_bytes(),
    ]
    .concat();
    explorer::register(path, &identity, false)?;
    Ok(binding)
}

pub fn detach(path: &Path) -> Result<()> {
    if !root_identity(path)?.is_some_and(|id| id.starts_with(OWNER)) {
        return Err("This is not a YadClient root".into());
    }
    if explorer::unregister(path)? {
        return Ok(());
    }
    checked(
        unsafe { CfUnregisterSyncRoot(wide(path).as_ptr()) },
        "Unregister cloud folder",
    )
}

pub struct Connection {
    key: CF_CONNECTION_KEY,
    disk: Box<Disk>,
    pub binding: Binding,
}

impl Connection {
    #[cfg(test)]
    pub fn open(path: &Path, disk: Disk, account: &str) -> Result<Self> {
        Self::open_with_recovery(
            path,
            disk,
            account,
            || Err(Text::EmptyFolderRequired.into()),
        )
    }

    pub fn open_with_recovery(
        path: &Path,
        disk: Disk,
        account: &str,
        recover: impl FnOnce() -> Result<String>,
    ) -> Result<Self> {
        let binding = register(path, account, recover)?;
        let disk = Box::new(disk);
        let callbacks = [
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_FETCH_DATA,
                Callback: Some(fetch_data),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NONE,
                Callback: None,
            },
        ];
        let mut key = 0;
        checked(
            unsafe {
                CfConnectSyncRoot(
                    wide(path).as_ptr(),
                    callbacks.as_ptr(),
                    (&raw const *disk).cast(),
                    CF_CONNECT_FLAG_NONE,
                    &mut key,
                )
            },
            "Connect cloud folder",
        )?;
        Ok(Self { key, disk, binding })
    }

    pub fn disk(&self) -> &Disk {
        &self.disk
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Windows завершает обратные вызовы до освобождения их контекста.
        unsafe {
            CfDisconnectSyncRoot(self.key);
        }
    }
}

fn operation(
    info: &CF_CALLBACK_INFO,
    kind: CF_OPERATION_TYPE,
    params: CF_OPERATION_PARAMETERS_0,
    member_size: usize,
) -> Result<()> {
    let op = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: kind,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        RequestKey: info.RequestKey,
        CorrelationVector: info.CorrelationVector,
        SyncStatus: ptr::null(),
    };
    let mut args = CF_OPERATION_PARAMETERS {
        ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + member_size) as u32,
        Anonymous: params,
    };
    checked(
        unsafe { CfExecute(&op, &mut args) },
        "Complete Cloud Files request",
    )
}

fn transfer(
    info: &CF_CALLBACK_INFO,
    offset: i64,
    length: i64,
    data: *const u8,
    status: NTSTATUS,
) -> Result<()> {
    let args = CF_OPERATION_PARAMETERS_0_6 {
        Flags: 0,
        CompletionStatus: status,
        Buffer: data.cast(),
        Offset: offset,
        Length: length,
    };
    operation(
        info,
        CF_OPERATION_TYPE_TRANSFER_DATA,
        CF_OPERATION_PARAMETERS_0 { TransferData: args },
        size_of_val(&args),
    )
}

unsafe extern "system" fn fetch_data(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    let info = unsafe { &*info };
    let fetch = unsafe { (*params).Anonymous.FetchData };
    let start = fetch.RequiredFileOffset;
    let end = if fetch.RequiredLength == -1 {
        info.FileSize
    } else {
        start
            .saturating_add(fetch.RequiredLength)
            .min(info.FileSize)
    };
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        if info.FileIdentity.is_null() || info.FileIdentityLength as usize > MAX_IDENTITY {
            return Err("Invalid placeholder identity".into());
        }
        let bytes = unsafe {
            slice::from_raw_parts(info.FileIdentity.cast(), info.FileIdentityLength as usize)
        };
        let identity: Identity = serde_json::from_slice(bytes)?;
        let disk = unsafe { &*info.CallbackContext.cast::<Disk>() };
        let mut response = disk.open_range(&identity, info.FileSize, start, end)?;
        let mut buffer = vec![0; 256 * 1024];
        let mut offset = start;
        while offset < end {
            let count = (end - offset).min(buffer.len() as i64) as usize;
            response.read_exact(&mut buffer[..count])?;
            transfer(info, offset, count as i64, buffer.as_ptr(), STATUS_SUCCESS)?;
            offset += count as i64;
        }
        Ok(())
    }));
    let error = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error.to_string(),
        Err(_) => String::from("Unexpected provider failure"),
    };
    eprintln!("Download failed: {error}");
    let _ = transfer(
        info,
        start,
        fetch.RequiredLength,
        ptr::null(),
        STATUS_CLOUD_FILE_UNSUCCESSFUL,
    );
}

fn file_time(value: &str) -> Result<i64> {
    let instant = OffsetDateTime::parse(value, &Rfc3339)?;
    Ok((instant.unix_timestamp_nanos() / 100 + 116_444_736_000_000_000).try_into()?)
}

fn metadata(resource: &Resource) -> Result<CF_FS_METADATA> {
    let modified = file_time(&resource.modified)?;
    Ok(CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: file_time(&resource.created)?,
            LastAccessTime: modified,
            LastWriteTime: modified,
            ChangeTime: modified,
            FileAttributes: match resource.kind {
                Kind::Dir => FILE_ATTRIBUTE_DIRECTORY,
                Kind::File => FILE_ATTRIBUTE_ARCHIVE,
            },
        },
        FileSize: resource.length()?,
    })
}

#[derive(Clone)]
pub struct LocalEntry {
    pub identity: Identity,
    pub in_sync: bool,
}

pub fn read_entry(file: &File) -> Result<Option<LocalEntry>> {
    // В другом процессе Windows может скрывать облачный тег в атрибутах файла.
    let mut buffer = [0u64; (size_of::<CF_PLACEHOLDER_BASIC_INFO>() + MAX_IDENTITY).div_ceil(8)];
    let mut used = 0;
    let hr = unsafe {
        CfGetPlaceholderInfo(
            file.as_raw_handle(),
            CF_PLACEHOLDER_INFO_BASIC,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut used,
        )
    };
    if not_cloud_file(hr) {
        return Ok(None);
    }
    checked(hr, "Read placeholder")?;
    let info = unsafe { &*buffer.as_ptr().cast::<CF_PLACEHOLDER_BASIC_INFO>() };
    if info.FileId == info.SyncRootFileId {
        return Ok(None);
    }
    let start = offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity);
    let end = start + info.FileIdentityLength as usize;
    if end > used as usize || end > size_of_val(&buffer) {
        return Err("Invalid placeholder identity length".into());
    }
    let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), end) };
    Ok(Some(LocalEntry {
        identity: serde_json::from_slice(&bytes[start..])?,
        in_sync: info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CacheRequest {
    KeepLocal,
    FreeSpace,
}

impl CacheRequest {
    pub fn from_attributes(attributes: u32) -> Option<Self> {
        if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return None;
        }
        let online_only =
            attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0;
        match (
            attributes & (FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED),
            online_only,
        ) {
            (FILE_ATTRIBUTE_PINNED, true) => Some(Self::KeepLocal),
            (FILE_ATTRIBUTE_UNPINNED, false) => Some(Self::FreeSpace),
            _ => None,
        }
    }

    pub fn apply(self, path: &Path, expected: &Identity) -> Result<()> {
        // Редактор может изменить файл или пользователь может снять закрепление после обхода.
        let file = match self {
            Self::KeepLocal => open_attributes(path, WRITE_DAC, SHARE_ALL)?,
            Self::FreeSpace => exclusive(path, FILE_WRITE_ATTRIBUTES, expected)?,
        };
        if Self::from_attributes(tag_info(&file)?.FileAttributes) != Some(self) {
            return Ok(());
        }
        let handle = file.as_raw_handle();
        match self {
            Self::KeepLocal => checked(
                unsafe {
                    CfHydratePlaceholder(handle, 0, -1, CF_HYDRATE_FLAG_NONE, ptr::null_mut())
                },
                "Keep cloud file on this device",
            ),
            Self::FreeSpace => checked(
                unsafe {
                    CfUpdatePlaceholder(
                        handle,
                        ptr::null(),
                        ptr::null(),
                        0,
                        ptr::null(),
                        0,
                        CF_UPDATE_FLAG_VERIFY_IN_SYNC | CF_UPDATE_FLAG_DEHYDRATE,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                },
                "Free local space for synchronized file",
            ),
        }
    }
}

pub fn file_info(file: &File) -> io::Result<(u64, u32)> {
    let mut info = unsafe { zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        info.dwVolumeSerialNumber,
    ))
}

pub fn location_id(path: &Path) -> Result<(u64, u32)> {
    Ok(file_info(&open_entry(path)?)?)
}

pub fn stable_file(path: &Path, directory: bool) -> io::Result<File> {
    let access = if directory {
        FILE_READ_ATTRIBUTES
    } else {
        FILE_GENERIC_READ
    };
    OpenOptions::new()
        .access_mode(access | WRITE_DAC | FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

pub fn acknowledge(file: &File, resource: &Resource) -> Result<()> {
    acknowledge_identity(file, &resource.identity())
}

pub fn acknowledge_identity(file: &File, identity: &Identity) -> Result<()> {
    let bytes = serde_json::to_vec(identity)?;
    if bytes.len() > MAX_IDENTITY {
        return Err("Cloud identity is too long".into());
    }
    let hr = unsafe {
        if read_entry(file)?.is_some() {
            CfUpdatePlaceholder(
                file.as_raw_handle(),
                ptr::null(),
                bytes.as_ptr().cast(),
                bytes.len() as u32,
                ptr::null(),
                0,
                CF_UPDATE_FLAG_MARK_IN_SYNC,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } else {
            CfConvertToPlaceholder(
                file.as_raw_handle(),
                bytes.as_ptr().cast(),
                bytes.len() as u32,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        }
    };
    checked(hr, "Acknowledge synchronized entry")
}

pub fn retag(path: &Path, resource: &Resource) -> Result<()> {
    acknowledge(
        &open_attributes(path, WRITE_DAC | FILE_WRITE_ATTRIBUTES, FILE_SHARE_READ)?,
        resource,
    )
}

pub fn create(parent: &Path, name: &str, resource: &Resource) -> Result<()> {
    let name = wide(name);
    let identity = serde_json::to_vec(&resource.identity())?;
    if identity.len() > MAX_IDENTITY {
        return Err("Remote path exceeds the Cloud Files identity limit".into());
    }
    let mut info = CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: name.as_ptr(),
        FsMetadata: metadata(resource)?,
        FileIdentity: identity.as_ptr().cast(),
        FileIdentityLength: identity.len() as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
            | if resource.kind == Kind::Dir {
                CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION
            } else {
                0
            },
        Result: 0,
        CreateUsn: 0,
    };
    checked(
        unsafe {
            CfCreatePlaceholders(
                wide(parent).as_ptr(),
                &mut info,
                1,
                CF_CREATE_FLAG_NONE,
                ptr::null_mut(),
            )
        },
        "Create placeholder",
    )?;
    checked(info.Result, "Create directory entry")
}

fn exclusive(path: &Path, extra: u32, expected: &Identity) -> Result<File> {
    let file = open_attributes(path, WRITE_DAC | extra, 0)?;
    if !read_entry(&file)?.is_some_and(|entry| entry.in_sync && entry.identity == *expected) {
        return Err("Local file changed; keeping local contents".into());
    }
    Ok(file)
}

pub fn update(path: &Path, previous: &Identity, resource: &Resource) -> Result<()> {
    let file = exclusive(path, FILE_WRITE_ATTRIBUTES, previous)?;
    let identity = serde_json::to_vec(&resource.identity())?;
    let metadata = metadata(resource)?;
    checked(
        unsafe {
            CfUpdatePlaceholder(
                file.as_raw_handle(),
                &metadata,
                identity.as_ptr().cast(),
                identity.len() as u32,
                ptr::null(),
                0,
                CF_UPDATE_FLAG_VERIFY_IN_SYNC
                    | CF_UPDATE_FLAG_DEHYDRATE
                    | CF_UPDATE_FLAG_MARK_IN_SYNC,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        },
        "Update cloud file",
    )
}

pub fn remove(path: &Path, expected: &Identity) -> Result<()> {
    let file = exclusive(path, DELETE, expected)?;
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size_of_val(&disposition) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}
