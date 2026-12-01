use super::*;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::{ptr, slice};

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct FileInfo {
    pub attributes: u32,
    pub reparse_tag: u32,
    pub allocation: u64,
    pub size: u64,
    pub created: u64,
    pub accessed: u64,
    pub written: u64,
    pub changed: u64,
    pub index: u64,
    pub links: u32,
    pub ea_size: u32,
}
const _: () = assert!(size_of::<FileInfo>() == 72);

unsafe extern "C" {
    fn yad_mount(
        volume: *const c_void,
        letter: u16,
        label: *const u16,
        serial: u32,
        fs: *mut *mut c_void,
    ) -> i32;
    fn yad_unmount(fs: *mut c_void);
    fn yad_fill(page: *mut c_void, name: *const u16, length: u16, info: &FileInfo) -> u8;
}
pub(super) struct Mount<'a>(*mut c_void, PhantomData<&'a Volume>);
impl<'a> Mount<'a> {
    pub fn start(volume: &'a Volume, letter: char) -> Result<Self> {
        super::library::load()?;
        let mut fs = ptr::null_mut();
        let status = unsafe {
            yad_mount(
                ptr::from_ref(volume).cast(),
                letter as u16,
                volume.label.as_ptr(),
                volume.serial,
                &mut fs,
            )
        };
        if status < 0 {
            return Err(format!("WinFsp mount {letter}: NTSTATUS {status:#010x}").into());
        }
        Ok(Self(fs, PhantomData))
    }
}
impl Drop for Mount<'_> {
    fn drop(&mut self) {
        unsafe { yad_unmount(self.0) };
    }
}
pub(super) fn os_status(error: u32) -> i32 {
    match error {
        ERROR_FILE_NOT_FOUND => STATUS_OBJECT_NAME_NOT_FOUND,
        ERROR_PATH_NOT_FOUND => STATUS_OBJECT_PATH_NOT_FOUND,
        ERROR_ACCESS_DENIED => STATUS_ACCESS_DENIED,
        ERROR_DISK_FULL => STATUS_DISK_FULL,
        ERROR_SHARING_VIOLATION => STATUS_SHARING_VIOLATION,
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

// Диспетчер WinFsp владеет дескриптором до Close. Остановка диспетчера предшествует освобождению Volume.
fn operation(f: impl FnOnce() -> OperationResult<()>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => STATUS_SUCCESS,
        Ok(Err(status)) => status,
        Err(_) => STATUS_INTERNAL_ERROR,
    }
}
#[unsafe(no_mangle)]
extern "C" fn yad_lookup(v: &Volume, name: *const u16, attrs: &mut u32) -> i32 {
    operation(|| {
        let path = path(unsafe { U16CStr::from_ptr_str(name) })?;
        let node = v.lookup(&path)?;
        *attrs = v.info(&node.lock().unwrap())?.attributes;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_open(
    v: &Volume,
    name: *const u16,
    create: u8,
    flags: u32,
    out: &mut *mut Node,
    info: &mut FileInfo,
) -> i32 {
    operation(|| {
        let (node, opened) = v.open(unsafe { U16CStr::from_ptr_str(name) }, create != 0, flags)?;
        *info = opened;
        let mut handle = Box::new(node);
        let id = ptr::from_mut(&mut *handle);
        v.open_files.lock().unwrap().insert(id as usize, handle);
        *out = id;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_close(v: &Volume, handle: *mut Node) {
    operation(|| {
        let node = v
            .open_files
            .lock()
            .unwrap()
            .remove(&(handle as usize))
            .ok_or(STATUS_INVALID_HANDLE)?;
        node.lock().unwrap().handles -= 1;
        Ok(())
    });
}
#[unsafe(no_mangle)]
extern "C" fn yad_info(v: &Volume, node: &Node, info: &mut FileInfo) -> i32 {
    operation(|| {
        *info = v.info(&node.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_read(
    v: &Volume,
    node: &Node,
    buffer: *mut u8,
    offset: u64,
    length: u32,
    count: &mut u32,
) -> i32 {
    operation(|| {
        *count = 0;
        if length == 0 {
            return Ok(());
        }
        let offset = i64::try_from(offset).map_err(|_| STATUS_INVALID_PARAMETER)?;
        *count = v.read(node, offset, unsafe {
            slice::from_raw_parts_mut(buffer, length as usize)
        })?;
        if *count == 0 {
            Err(STATUS_END_OF_FILE)
        } else {
            Ok(())
        }
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_write(
    v: &Volume,
    node: &Node,
    buffer: *const u8,
    offset: u64,
    len: u32,
    append: u8,
    constrained: u8,
    count: &mut u32,
    info: &mut FileInfo,
) -> i32 {
    operation(|| {
        let bytes = if len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(buffer, len as usize) }
        };
        *count = v.write(node, offset, bytes, append != 0, constrained != 0)?;
        *info = v.info(&node.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_resize(
    v: &Volume,
    node: &Node,
    size: u64,
    allocation: u8,
    info: &mut FileInfo,
) -> i32 {
    operation(|| {
        v.resize(node, size, allocation != 0)?;
        *info = v.info(&node.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_flush(v: &Volume, node: &Node, info: &mut FileInfo) -> i32 {
    operation(|| {
        v.flush(node)?;
        *info = v.info(&node.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_can_delete(v: &Volume, node: &Node) -> i32 {
    operation(|| v.can_delete(node))
}
#[unsafe(no_mangle)]
extern "C" fn yad_remove(v: &Volume, node: &Node) -> i32 {
    let result = operation(|| v.remove(&mut v.namespace.lock().unwrap(), node));
    if result < 0 {
        eprintln!("Delete on cleanup failed: {result:#x}");
    }
    result
}
#[unsafe(no_mangle)]
extern "C" fn yad_rename(v: &Volume, node: &Node, dest: *const u16, replace: u8) -> i32 {
    operation(|| v.rename(node, unsafe { U16CStr::from_ptr_str(dest) }, replace != 0))
}
#[unsafe(no_mangle)]
extern "C" fn yad_space(v: &Volume, total: &mut u64, free: &mut u64) -> i32 {
    operation(|| {
        (*total, *free) = v.space().map_err(status)?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_directory(v: &Volume, node: &Node, marker: *const u16, page: *mut c_void) -> i32 {
    operation(|| {
        let parent = node.lock().unwrap().key.clone();
        let ns = v.directory(&parent, true)?;
        let mut entries = std::collections::BTreeMap::new();
        if let Some(up) = parent.parent() {
            entries.insert(".".to_owned(), node.clone());
            entries.insert("..".to_owned(), ns.lookup(up)?);
        }
        let parent_index = key(&parent);
        for (index, child) in &ns.nodes {
            if Path::new(index).parent() != Some(Path::new(&parent_index)) {
                continue;
            }
            let name = Path::new(index)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            entries.insert(name, child.clone());
        }
        drop(ns);
        let after = if marker.is_null() {
            String::new()
        } else {
            unsafe { U16CStr::from_ptr_str(marker) }
                .to_string_lossy()
                .to_uppercase()
        };
        for (index, child) in
            entries.range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
        {
            let entry = child.lock().unwrap();
            if entry.deleted {
                continue;
            }
            let name = if index == "." || index == ".." {
                index.as_str()
            } else {
                entry
                    .key
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or(STATUS_OBJECT_NAME_INVALID)?
            };
            let name: Vec<_> = name.encode_utf16().collect();
            let info = v.info(&entry)?;
            if unsafe { yad_fill(page, name.as_ptr(), name.len() as u16, &info) } == 0 {
                return Err(STATUS_BUFFER_OVERFLOW);
            }
        }
        Ok(())
    })
}
