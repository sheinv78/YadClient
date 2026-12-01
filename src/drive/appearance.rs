use crate::{Result, wide};
use serde::{Deserialize, Serialize};
use std::{ffi::OsStr, io, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::*,
    UI::Shell::{SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify, SHDeleteEmptyKeyW},
};

const DRIVES: &str = r"Software\Classes\Applications\Explorer.exe\Drives";

#[derive(Serialize, Deserialize, PartialEq)]
struct Value {
    kind: REG_VALUE_TYPE,
    data: Vec<u8>,
}

impl Value {
    fn string(value: &OsStr) -> Self {
        Self {
            kind: REG_SZ,
            data: wide(value).into_iter().flat_map(u16::to_le_bytes).collect(),
        }
    }

    fn read(path: &[u16], name: &[u16]) -> io::Result<Option<Self>> {
        let mut data = vec![0u8; 512];
        loop {
            let mut size = data.len() as u32;
            let mut kind = REG_NONE;
            let rc = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_ANY | RRF_NOEXPAND,
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match rc {
                ERROR_SUCCESS => {
                    data.truncate(size as usize);
                    return Ok(Some(Self { kind, data }));
                }
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => data.resize(size as usize, 0),
                error => return Err(io::Error::from_raw_os_error(error as i32)),
            }
        }
    }

    fn write(path: &[u16], name: &[u16], value: Option<&Self>) -> io::Result<()> {
        let rc = unsafe {
            match value {
                Some(value) => RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    name.as_ptr(),
                    value.kind,
                    value.data.as_ptr().cast(),
                    value.data.len() as u32,
                ),
                None => RegDeleteKeyValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr()),
            }
        };
        if rc == ERROR_SUCCESS
            || (value.is_none() && matches!(rc, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND))
        {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(rc as i32))
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Override {
    original: Option<Value>,
    applied: Value,
}

// Сохраняем исходное значение до записи и восстанавливаем только свою последнюю правку.
// Маркер остаётся доступен после сбоя процесса и после выхода пользователя из Windows.
fn change(letter: char, property: &str, owner: &str, next: Option<&OsStr>) -> Result<bool> {
    let path = wide(format!(r"{DRIVES}\{letter}\{property}"));
    let marker = wide(owner);
    let stored = Value::read(&path, &marker)?;
    if stored.is_none() && next.is_none() {
        return Ok(false);
    }
    let mut current = Value::read(&path, &[0])?;
    let next = next.map(Value::string);
    let was_managed = stored.is_some();
    if let Some(stored) = stored {
        let backup: Override = serde_json::from_slice(&stored.data)?;
        if current.as_ref() != Some(&backup.applied) {
            // Если пользователь поменял оформление сам, оставляем его выбор до отключения.
            if next.is_none() {
                Value::write(&path, &marker, None)?;
            }
            return Ok(false);
        }
        if next == current {
            return Ok(false);
        }
        Value::write(&path, &[0], backup.original.as_ref())?;
        Value::write(&path, &marker, None)?;
        current = backup.original;
    }
    if let Some(applied) = next {
        if current.as_ref() == Some(&applied) {
            return Ok(was_managed);
        }
        let backup = Override {
            original: current,
            applied,
        };
        let record = Value {
            kind: REG_BINARY,
            data: serde_json::to_vec(&backup)?,
        };
        Value::write(&path, &marker, Some(&record))?;
        Value::write(&path, &[0], Some(&backup.applied))?;
    } else {
        unsafe {
            SHDeleteEmptyKeyW(HKEY_CURRENT_USER, path.as_ptr());
            SHDeleteEmptyKeyW(
                HKEY_CURRENT_USER,
                wide(format!(r"{DRIVES}\{letter}")).as_ptr(),
            );
        }
    }
    Ok(true)
}

fn notify(letter: char) {
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM as i32,
            SHCNF_PATHW,
            wide(format!("{letter}:\\")).as_ptr().cast(),
            ptr::null(),
        );
    }
}

pub(super) fn set(letter: char, owner: &str, label: &str) -> Result<()> {
    if change(letter, "DefaultLabel", owner, Some(label.as_ref()))? {
        notify(letter);
    }
    Ok(())
}

pub(super) fn install(letter: char, owner: &str, label: &str) -> Result<()> {
    let icon = crate::cloud::application_icon()?.to_os_string();
    change(letter, "DefaultIcon", owner, Some(&icon))?;
    set(letter, owner, label)
}

pub(super) fn restore(letter: char, owner: &str) -> Result<()> {
    let label = change(letter, "DefaultLabel", owner, None);
    let icon = change(letter, "DefaultIcon", owner, None);
    if label? | icon? {
        notify(letter);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "uses a temporary registry key in the current Windows profile"]
    fn disconnect_restores_existing_values_and_preserves_a_manual_change() -> Result<()> {
        let letter = crate::drive::preferred();
        let property = format!("YadClient-test-{}", crate::journal::unique_id()?);
        let path = wide(format!(r"{DRIVES}\{letter}\{property}"));
        let owner = "test-installation";
        let original = Value {
            kind: REG_EXPAND_SZ,
            data: Value::string(r"%SystemRoot%\original.ico".as_ref()).data,
        };
        Value::write(&path, &[0], Some(&original))?;
        change(letter, &property, owner, Some("application-icon".as_ref()))?;
        change(letter, &property, owner, None)?;
        assert!(Value::read(&path, &[0])?.as_ref() == Some(&original));
        change(letter, &property, owner, Some("application-icon".as_ref()))?;
        let manual = Value::string("user-icon".as_ref());
        Value::write(&path, &[0], Some(&manual))?;
        change(letter, &property, owner, None)?;
        assert!(Value::read(&path, &[0])?.as_ref() == Some(&manual));
        assert!(Value::read(&path, &wide(owner))?.is_none());
        Value::write(&path, &[0], None)?;
        unsafe {
            SHDeleteEmptyKeyW(HKEY_CURRENT_USER, path.as_ptr());
            SHDeleteEmptyKeyW(
                HKEY_CURRENT_USER,
                wide(format!(r"{DRIVES}\{letter}")).as_ptr(),
            );
        }
        Ok(())
    }
}
