use crate::{Result, disk::Identity, wide};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::Storage::FileSystem::*;

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub identity: Identity,
    pub md5: Option<String>,
    pub file_id: u64,
    pub modified: u64,
    pub size: u64,
    pub dir: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Upload {
    pub key: PathBuf,
    pub target: String,
    pub stage: String,
    pub base: Option<String>,
    pub digest: String,
    pub file_id: u64,
}

#[derive(Serialize, Deserialize)]
struct State {
    account: String,
    files: BTreeMap<PathBuf, Record>,
    upload: Option<Upload>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    detached: BTreeMap<PathBuf, Record>,
}

pub struct Journal {
    directory: PathBuf,
    state: State,
    changed: bool,
}

impl Journal {
    pub fn open(directory: PathBuf, account: &str) -> Result<Self> {
        Self::load(directory, account, true)
    }

    fn load(directory: PathBuf, account: &str, create: bool) -> Result<Self> {
        fs::create_dir_all(&directory)?;
        let mut changed = false;
        let state: State = match File::open(directory.join("catalog.json")) {
            Ok(file) => serde_json::from_reader(io::BufReader::new(file))?,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                changed = true;
                State {
                    account: account.into(),
                    files: BTreeMap::new(),
                    upload: None,
                    detached: BTreeMap::new(),
                }
            }
            Err(error) => return Err(error.into()),
        };
        if state.account != account {
            return Err(crate::i18n::Text::FolderBelongsToOtherAccount.into());
        }
        if state
            .files
            .keys()
            .chain(state.detached.keys())
            .chain(state.upload.iter().map(|u| &u.key))
            .any(|p| {
                p.as_os_str().is_empty()
                    || p.components()
                        .any(|c| !matches!(c, std::path::Component::Normal(_)))
            })
        {
            return Err("Invalid relative path in synchronization journal".into());
        }
        Ok(Self {
            directory,
            state,
            changed,
        })
    }

    pub fn files(&self) -> &BTreeMap<PathBuf, Record> {
        &self.state.files
    }

    pub fn detached(&self) -> &BTreeMap<PathBuf, Record> {
        &self.state.detached
    }

    pub fn base(&self, key: &Path) -> Option<&Record> {
        self.state
            .files
            .get(key)
            .or_else(|| self.state.detached.get(key))
    }

    pub fn recover(directory: PathBuf, account: &str) -> Result<()> {
        let mut journal = Self::load(directory, account, false)?;
        if journal.state.upload.is_some() {
            return Err(crate::i18n::Text::FolderPending.into());
        }
        // Windows удаляет онлайн-файлы при снятии регистрации. Отсутствие такой
        // записи на диске нельзя принимать за команду удалить файл из облака.
        journal.state.detached.append(&mut journal.state.files);
        journal.changed = true;
        journal.save()
    }

    pub fn finish_recovery(&mut self) {
        if !self.state.detached.is_empty() {
            self.state.detached.clear();
            self.changed = true;
        }
    }
    pub fn files_mut(&mut self) -> &mut BTreeMap<PathBuf, Record> {
        self.changed = true;
        &mut self.state.files
    }
    pub fn upload(&self) -> Option<Upload> {
        self.state.upload.clone()
    }
    pub fn set_upload(&mut self, upload: Option<Upload>) {
        self.changed = true;
        self.state.upload = upload;
    }
    pub fn payload(&self) -> PathBuf {
        self.directory.join("pending.bin")
    }

    pub fn save(&mut self) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        let path = self.directory.join("catalog.json");
        let temporary = self.directory.join("catalog.new");
        let mut file = File::create(&temporary)?;
        let mut writer = io::BufWriter::new(&mut file);
        serde_json::to_writer(&mut writer, &self.state)?;
        writer.flush()?;
        drop(writer);
        file.sync_all()?;
        drop(file);
        rename(&temporary, &path, true)?;
        self.changed = false;
        Ok(())
    }
}

pub fn rename(from: &Path, to: &Path, replace: bool) -> Result<()> {
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn check(status: i32) -> Result<()> {
    if status < 0 {
        Err(format!("Windows cryptography error 0x{status:08X}").into())
    } else {
        Ok(())
    }
}

pub fn unique_id() -> Result<String> {
    let mut bytes = [0; 16];
    check(unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            bytes.as_mut_ptr(),
            16,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    })?;
    Ok(hex(&bytes))
}

struct Hash(BCRYPT_HASH_HANDLE);
impl Drop for Hash {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyHash(self.0);
        }
    }
}

// Яндекс использует MD5 для проверки версии при перемещении файла в корзину.
pub fn copy_digest(mut reader: impl Read, mut writer: impl Write) -> Result<String> {
    let mut handle = ptr::null_mut();
    check(unsafe {
        BCryptCreateHash(
            BCRYPT_MD5_ALG_HANDLE,
            &mut handle,
            ptr::null_mut(),
            0,
            ptr::null(),
            0,
            0,
        )
    })?;
    let hash = Hash(handle);
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        check(unsafe { BCryptHashData(hash.0, buffer.as_ptr(), count as u32, 0) })?;
        writer.write_all(&buffer[..count])?;
    }
    let mut digest = [0; 16];
    check(unsafe { BCryptFinishHash(hash.0, digest.as_mut_ptr(), 16, 0) })?;
    Ok(hex(&digest))
}
