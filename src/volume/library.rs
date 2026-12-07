use crate::{Result, journal, wide};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStringExt;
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

struct MsiHandle(u32);
impl Drop for MsiHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::ApplicationInstallationAndServicing::MsiCloseHandle(self.0);
        }
    }
}

fn msi_result(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

// Читаем архив из неизменённого пакета WinFsp как данные. Установочные действия не выполняются.
fn extract_library(package: &Path, stage: &Path) -> Result<PathBuf> {
    use windows_sys::Win32::System::ApplicationInstallationAndServicing::*;
    const MEMBER: &str = "FILE.winfsp_x64.dll.x64";
    let mut db = MsiHandle(0);
    let mut view = MsiHandle(0);
    let mut row = MsiHandle(0);
    let query = wide("SELECT `Data` FROM `_Streams` WHERE `Name`='WinFsp.cab'");
    unsafe {
        msi_result(MsiOpenDatabaseW(
            wide(package).as_ptr(),
            std::ptr::null(),
            &mut db.0,
        ))?;
        msi_result(MsiDatabaseOpenViewW(db.0, query.as_ptr(), &mut view.0))?;
        msi_result(MsiViewExecute(view.0, 0))?;
        msi_result(MsiViewFetch(view.0, &mut row.0))?;
    }
    let cabinet = stage.join("runtime.cab");
    let mut file = File::create_new(&cabinet)?;
    let mut buffer = vec![0u8; 65536];
    loop {
        let mut size = buffer.len() as u32;
        msi_result(unsafe { MsiRecordReadStream(row.0, 1, buffer.as_mut_ptr(), &mut size) })?;
        if size == 0 {
            break;
        }
        file.write_all(&buffer[..size as usize])?;
    }
    drop(file);
    let expand = PathBuf::from(std::env::var_os("SystemRoot").ok_or("Missing Windows directory")?)
        .join("System32/expand.exe");
    let output = Command::new(expand)
        .arg(&cabinet)
        .arg(format!("-F:{MEMBER}"))
        .arg(stage)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if !output.status.success() {
        return Err(format!("Cannot extract WinFsp library: {}", output.status).into());
    }
    Ok(stage.join(MEMBER))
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
            extract_library(&msi, &stage)?
        };
        let temp = stage.join(DLL);
        fs::copy(&source, &temp)?;
        verified(&temp)?;
        journal::rename(&temp, dest, true)
    })();
    let _ = fs::remove_dir_all(&stage);
    result
}

fn installed_runtime() -> Result<Option<PathBuf>> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::*,
    };
    use windows_sys::core::w;
    let mut buffer = vec![0u16; 32768];
    let mut bytes = (buffer.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\WinFsp"),
            w!("SxsDir"),
            RRF_SUBKEY_WOW6432KEY | RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32).into());
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .ok_or("Invalid WinFsp installation directory")?;
    let directory = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..end]));
    if !directory.is_absolute() {
        return Err("Invalid WinFsp installation directory".into());
    }
    Ok(Some(directory.join("bin").join(DLL)))
}

pub(super) fn load() -> Result<()> {
    let mut loaded = LOADED.lock().unwrap();
    if *loaded {
        return Ok(());
    }
    // По каталогу SxS библиотека находит парный драйвер, даже если у Диск-О есть свой WinFsp.
    let dll = match installed_runtime()? {
        Some(path) => path,
        None => {
            let cache =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("Missing user profile")?)
                    .join("YadClient/runtime")
                    .join(VERSION);
            let dll = cache.join(DLL);
            if verified(&dll).is_err() {
                prepare(&cache, &dll)?;
            }
            dll
        }
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an installed side-by-side WinFsp driver"]
    fn installed_library_selects_its_matching_driver() -> Result<()> {
        unsafe extern "system" {
            fn FspSxsIdent() -> *const u16;
        }
        let dll = installed_runtime()?.ok_or("Missing side-by-side WinFsp installation")?;
        let expected = dll
            .ancestors()
            .nth(2)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("sxs."))
            .ok_or("Invalid WinFsp side-by-side directory")?;
        load()?;
        let actual = unsafe { widestring::U16CStr::from_ptr_str(FspSxsIdent()) }.to_string()?;
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    #[ignore = "requires the original WinFsp package in YADCLIENT_TEST_MSI"]
    fn bundled_dll_is_extracted_in_a_path_with_spaces() -> Result<()> {
        let package = std::env::var_os("YADCLIENT_TEST_MSI").ok_or("Missing test package")?;
        let stage =
            std::env::temp_dir().join(format!("YadClient runtime {}", journal::unique_id()?));
        fs::create_dir(&stage)?;
        let result = extract_library(Path::new(&package), &stage).and_then(|path| verified(&path));
        let result = result.map(drop);
        fs::remove_dir_all(&stage)?;
        result
    }
}
