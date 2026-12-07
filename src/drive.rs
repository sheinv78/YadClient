mod appearance;

use crate::{Result, i18n::Text, wide};
use std::ffi::{OsStr, OsString};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::{fs, io, ptr};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Registry::*;

fn target(name: &str) -> io::Result<Option<OsString>> {
    let mut buffer = vec![0; 32768];
    let count = unsafe {
        QueryDosDeviceW(
            wide(name).as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    };
    if count == 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(2 | 3) => Ok(None),
            _ => Err(error),
        };
    }
    let end = buffer
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(count as usize);
    Ok(Some(OsString::from_wide(&buffer[..end])))
}

fn define(name: &str, path: &OsStr, flags: u32) -> io::Result<()> {
    if unsafe {
        DefineDosDeviceW(
            DDD_RAW_TARGET_PATH | flags,
            wide(name).as_ptr(),
            wide(path).as_ptr(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove(name: &str, path: &OsStr, flags: u32) -> io::Result<()> {
    define(
        name,
        path,
        flags | DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE,
    )
}

fn remembered_network_drive(letter: char) -> bool {
    let key = wide(format!("Network\\{letter}"));
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            windows_sys::core::w!("RemotePath"),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        ) == ERROR_SUCCESS
    }
}

pub fn available(letter: char) -> bool {
    matches!(letter, 'D'..='Z')
        && !remembered_network_drive(letter)
        && target(&format!("{letter}:")).is_ok_and(|value| value.is_none())
}

pub fn preferred() -> char {
    let first = crate::Provider::Yandex.module().default_letter;
    std::iter::once(first)
        .chain(('D'..='Z').rev())
        .find(|&letter| available(letter))
        .unwrap_or(first)
}

fn owner() -> Result<String> {
    let mut hash = DefaultHasher::new();
    let exe = std::env::current_exe()?;
    let directory = exe.parent().ok_or("Missing executable directory")?;
    directory
        .as_os_str()
        .to_string_lossy()
        .to_uppercase()
        .hash(&mut hash);
    std::env::var_os("LOCALAPPDATA")
        .ok_or("LOCALAPPDATA is missing")?
        .hash(&mut hash);
    Ok(format!("YadClient-{:016x}", hash.finish()))
}

pub(crate) struct Decoration {
    letter: char,
    owner: String,
}
impl Decoration {
    pub fn new(letter: char, label: &str, provider: crate::Provider) -> Result<Self> {
        let decoration = Self {
            letter,
            owner: format!("{}{}-{letter}", owner()?, provider.suffix()),
        };
        appearance::install(letter, &decoration.owner, label)?;
        Ok(decoration)
    }
}
impl Drop for Decoration {
    fn drop(&mut self) {
        if let Err(error) = appearance::restore(self.letter, &self.owner) {
            eprintln!("Cannot restore drive appearance: {error}");
        }
    }
}

pub struct Drive {
    letter: char,
    device: String,
    link: OsString,
    target: OsString,
}

impl Drive {
    pub fn mount(letter: char, folder: &Path, label: &str) -> Result<Self> {
        if !available(letter) {
            return Err(Text::DriveOccupied.into());
        }
        let canonical = fs::canonicalize(folder)?;
        let units: Vec<_> = canonical.as_os_str().encode_wide().collect();
        let prefix: Vec<_> = r"\\?\".encode_utf16().collect();
        let suffix = units
            .strip_prefix(prefix.as_slice())
            .ok_or(Text::SeparateFolder)?;
        let mut path = OsString::from(r"\??\");
        path.push(OsString::from_wide(suffix));
        let device = format!("{}-{letter}", owner()?);
        if target(&device)?.is_some() {
            return Err(Text::DriveOccupied.into());
        }
        define(&device, &path, DDD_NO_BROADCAST_SYSTEM)?;
        let mount = Self {
            letter,
            link: OsString::from(format!(r"\??\{device}")),
            device,
            target: path,
        };
        appearance::install(letter, &mount.device, label)?;
        define(&format!("{letter}:"), &mount.link, 0)?;
        Ok(mount)
    }

    pub fn set_label(&self, label: &str) -> Result<()> {
        appearance::set(self.letter, &self.device, label)
    }

    pub fn path(letter: char) -> PathBuf {
        PathBuf::from(format!("{letter}:\\"))
    }

    pub fn attached(letter: char) -> bool {
        let Ok(owner) = owner() else {
            return false;
        };
        target(&format!("{letter}:")).ok().flatten()
            == Some(format!(r"\??\{owner}-{letter}").into())
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        if let Err(error) = appearance::restore(self.letter, &self.device) {
            eprintln!("Cannot restore drive appearance: {error}");
        }
        let _ = remove(&format!("{}:", self.letter), &self.link, 0);
        let _ = remove(&self.device, &self.target, DDD_NO_BROADCAST_SYSTEM);
    }
}

// Приватная ссылка в пространстве имён сеанса отличает диск клиента от SUBST и сетевых дисков.
pub fn cleanup_for(provider: crate::Provider) -> Result<()> {
    let owner = format!("{}{}", owner()?, provider.suffix());
    for letter in 'D'..='Z' {
        let device = format!("{owner}-{letter}");
        if let Err(error) = appearance::restore(letter, &device) {
            eprintln!("Cannot restore drive appearance for {letter}: {error}");
        }
        let Some(path) = target(&device)? else {
            continue;
        };
        let name = format!("{letter}:");
        let link = OsString::from(format!(r"\??\{device}"));
        if target(&name)?.as_ref() == Some(&link) {
            remove(&name, &link, 0)?;
        }
        remove(&device, &path, DDD_NO_BROADCAST_SYSTEM)?;
    }
    Ok(())
}
