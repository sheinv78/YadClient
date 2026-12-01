use crate::{Result, journal, wide};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::{fs::OpenOptionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use windows_sys::Win32::{
    Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash},
    Storage::FileSystem::FILE_SHARE_READ,
    System::{LibraryLoader::*, Threading::CREATE_NO_WINDOW},
};

const DLL: &str = "winfsp-x64.dll";
const DIGEST: &str = "91d033a687cfa43504c2a8d399e241929f754856668842ded8815fad2e3b00d7";
const VERSION: &str = "2.2.26323";
static LOADED: Mutex<bool> = Mutex::new(false);

// Открытый файл запрещает запись и замену между проверкой и загрузкой библиотеки.
fn verified(path: &Path) -> Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    if file.metadata()?.len() > 4 * 1024 * 1024 {
        return Err("Unexpected WinFsp DLL size".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut hash = [0; 32];
    let rc = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null_mut(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            hash.as_mut_ptr(),
            32,
        )
    };
    let digest: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    if rc < 0 || digest != DIGEST {
        return Err("WinFsp DLL verification failed".into());
    }
    Ok(file)
}

fn prepare(cache: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(cache)?;
    let stage = cache.join(journal::unique_id()?);
    fs::create_dir(&stage)?;
    let result = (|| -> Result<()> {
        // Штатный SDK также позволяет запускать тесты и клиент из дерева сборки.
        let system =
            PathBuf::from(std::env::var_os("ProgramFiles(x86)").ok_or("Missing Program Files")?)
                .join("WinFsp/bin")
                .join(DLL);
        let source = if verified(&system).is_ok() {
            system
        } else {
            let msi = std::env::current_exe()?.with_file_name("WinFsp.msi");
            let installer =
                PathBuf::from(std::env::var_os("SystemRoot").ok_or("Missing Windows directory")?)
                    .join("System32/msiexec.exe");
            let mut target = std::ffi::OsString::from("TARGETDIR=");
            target.push(&stage);
            let result = Command::new(installer)
                .args(["/a"])
                .arg(msi)
                .args(["/qn", "/norestart"])
                .arg(target)
                .creation_flags(CREATE_NO_WINDOW)
                .status()?;
            if !result.success() {
                return Err(format!("Cannot extract bundled WinFsp: {result}").into());
            }
            stage.join("DYNAMIC/SxS/DYNAMIC/bin").join(DLL)
        };
        let temp = stage.join(DLL);
        fs::copy(&source, &temp)?;
        verified(&temp)?;
        journal::rename(&temp, dest, true)
    })();
    let _ = fs::remove_dir_all(&stage);
    result
}

pub(super) fn load() -> Result<()> {
    let mut loaded = LOADED.lock().unwrap();
    if *loaded {
        return Ok(());
    }
    let cache = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("Missing user profile")?)
        .join("YadClient/runtime")
        .join(VERSION);
    let dll = cache.join(DLL);
    if verified(&dll).is_err() {
        prepare(&cache, &dll)?;
    }
    let _verified = verified(&dll)?;
    let module = unsafe {
        LoadLibraryExW(
            wide(&dll).as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    *loaded = true;
    Ok(())
}
