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
        copy_mode: u8,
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
                if volume.disk.provider() != crate::Provider::Yandex {
                    0
                } else if cfg!(test) {
                    2
                } else {
                    1
                },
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
extern "C" fn yad_copy_token(
    v: &Volume,
    file: &OpenFile,
    length: u64,
    ttl_ms: u32,
    token: &mut [u8; 32],
    size: &mut u64,
) -> i32 {
    operation(|| {
        (*token, *size) = v.copy_token(file, length, ttl_ms)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
extern "C" fn yad_write_copy(v: &Volume, file: &OpenFile, token: &[u8; 32], length: u64) -> i32 {
    operation(|| v.write_copy(file, *token, length))
}
#[unsafe(no_mangle)]
extern "C" fn yad_lookup(v: &Volume, name: *const u16, attrs: &mut u32) -> i32 {
    operation(|| {
        let path = path(unsafe { U16CStr::from_ptr_str(name) })?;
        let node = v.lookup(&path)?;
        *attrs = v.info(&node.entry.lock().unwrap())?.attributes;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_open(
    v: &Volume,
    name: *const u16,
    create: u8,
    flags: u32,
    out: &mut *mut OpenFile,
    info: &mut FileInfo,
) -> i32 {
    operation(|| {
        let (node, opened) = v.open(unsafe { U16CStr::from_ptr_str(name) }, create != 0, flags)?;
        *info = opened;
        let mut handle = Box::new(OpenFile::new(node));
        let id = ptr::from_mut(&mut *handle);
        v.open_files.lock().unwrap().insert(id as usize, handle);
        *out = id;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_close(v: &Volume, handle: *mut OpenFile) {
    operation(|| {
        let node = v
            .open_files
            .lock()
            .unwrap()
            .remove(&(handle as usize))
            .ok_or(STATUS_INVALID_HANDLE)?;
        node.entry.lock().unwrap().handles -= 1;
        Ok(())
    });
}
#[unsafe(no_mangle)]
extern "C" fn yad_info(v: &Volume, node: &OpenFile, info: &mut FileInfo) -> i32 {
    operation(|| {
        *info = v.info(&node.entry.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_read(
    v: &Volume,
    node: &OpenFile,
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
    node: &OpenFile,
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
        *info = v.info(&node.entry.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_resize(
    v: &Volume,
    node: &OpenFile,
    size: u64,
    allocation: u8,
    info: &mut FileInfo,
) -> i32 {
    operation(|| {
        v.resize(node, size, allocation != 0)?;
        *info = v.info(&node.entry.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_flush(v: &Volume, node: &OpenFile, info: &mut FileInfo) -> i32 {
    operation(|| {
        v.flush(node)?;
        *info = v.info(&node.entry.lock().unwrap())?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
extern "C" fn yad_can_delete(v: &Volume, node: &OpenFile) -> i32 {
    operation(|| v.can_delete(node))
}
#[unsafe(no_mangle)]
extern "C" fn yad_remove(v: &Volume, node: &OpenFile) -> i32 {
    let result = operation(|| v.remove(node));
    if result < 0 {
        eprintln!("Delete on cleanup failed: {result:#x}");
    }
    result
}
#[unsafe(no_mangle)]
extern "C" fn yad_rename(v: &Volume, node: &OpenFile, dest: *const u16, replace: u8) -> i32 {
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
extern "C" fn yad_find_entry(
    v: &Volume,
    parent: &OpenFile,
    name: *const u16,
    info: &mut FileInfo,
    output: *mut u16,
    length: &mut u16,
) -> i32 {
    operation(|| {
        let name = unsafe { U16CStr::from_ptr_str(name) }
            .to_string()
            .map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        let path = parent.entry.lock().unwrap().key.clone();
        let ns = v.directory(&path, true)?;
        let child = match name.as_str() {
            "." | ".." if path.as_os_str().is_empty() => return Err(STATUS_OBJECT_NAME_NOT_FOUND),
            "." => parent.node.clone(),
            ".." => ns.lookup(path.parent().ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?)?,
            leaf if leaf.is_empty() || leaf.contains(['\\', '/', ':']) => {
                return Err(STATUS_OBJECT_NAME_INVALID);
            }
            leaf => ns.lookup(&path.join(leaf))?,
        };
        drop(ns);
        let entry = child.entry.lock().unwrap();
        if entry.deleted || entry.deleting {
            return Err(STATUS_OBJECT_NAME_NOT_FOUND);
        }
        let canonical = match name.as_str() {
            "." | ".." => name.as_str(),
            _ => entry
                .key
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or(STATUS_OBJECT_NAME_INVALID)?,
        };
        let canonical: Vec<_> = canonical.encode_utf16().collect();
        // The WinFsp callback reserves exactly 255 WCHARs, without a terminator.
        if canonical.len() > 255 {
            return Err(STATUS_NAME_TOO_LONG);
        }
        *info = v.info(&entry)?;
        unsafe { ptr::copy_nonoverlapping(canonical.as_ptr(), output, canonical.len()) };
        *length = canonical.len() as u16;
        Ok(())
    })
}
fn directory_page(
    ns: &Namespace,
    parent: &Path,
    directory: &Node,
    prefix: &str,
    after: &str,
    limit: usize,
) -> OperationResult<Vec<(String, Node)>> {
    use std::ops::Bound::{Excluded, Unbounded};

    let mut entries = Vec::new();
    let mut range = ns
        .nodes
        .range((Excluded(format!("{prefix}{after}")), Unbounded));
    while entries.len() < limit {
        let Some((index, child)) = range.next() else {
            break;
        };
        let Some(name) = index.strip_prefix(prefix) else {
            break;
        };
        if let Some((folder, _)) = name.split_once('\\') {
            // Сразу за всеми ключами «папка\…» расположен ключ «папка]».
            range = ns.nodes.range(format!("{prefix}{folder}]")..);
        } else {
            entries.push((name.to_owned(), child.clone()));
        }
    }
    if let Some(up) = parent.parent() {
        for name in [".", ".."] {
            if name > after {
                let position = entries.partition_point(|(key, _)| key.as_str() < name);
                if position < limit {
                    let node = if name == "." {
                        directory.clone()
                    } else {
                        ns.lookup(up)?
                    };
                    entries.insert(position, (name.to_owned(), node));
                    entries.truncate(limit);
                }
            }
        }
    }
    Ok(entries)
}

#[unsafe(no_mangle)]
extern "C" fn yad_directory(
    v: &Volume,
    node: &OpenFile,
    marker: *const u16,
    page: *mut c_void,
    limit: u32,
) -> i32 {
    operation(|| {
        let parent = node.entry.lock().unwrap().key.clone();
        let mut prefix = key(&parent);
        if !prefix.is_empty() {
            prefix.push('\\');
        }
        let mut after = if marker.is_null() {
            String::new()
        } else {
            unsafe { U16CStr::from_ptr_str(marker) }
                .to_string_lossy()
                .to_uppercase()
        };
        loop {
            let ns = v.directory(&parent, true)?;
            let entries = directory_page(&ns, &parent, node, &prefix, &after, limit as usize)?;
            drop(ns);
            let last_page = entries.len() < limit as usize;
            for (index, child) in entries {
                let entry = child.entry.lock().unwrap();
                after = index;
                if entry.deleted || entry.deleting {
                    continue;
                }
                let name = if after == "." || after == ".." {
                    after.as_str()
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
            if last_page {
                return Ok(());
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TestRoot, fixture::Server};

    #[test]
    fn directory_pages_resume_in_name_order_after_changes_and_skip_nested_paths() -> Result<()> {
        let server = Server::new();
        let storage = TestRoot::new();
        let volume = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        let mut ns = volume.namespace.lock().unwrap();
        let folder = Path::new("Folder");
        let dir = Entry::new(
            folder.into(),
            make_resource("disk:/Folder".into(), Kind::Dir),
        )
        .into_node();
        ns.nodes.insert(key(folder), dir.clone());
        for name in ["!first", ".hidden", "A", "A.txt", "a]", "MiXeD", "ß"] {
            ns.nodes.insert(key(&folder.join(name)), dir.clone());
        }
        for i in 0..4096 {
            ns.nodes
                .insert(format!("FOLDER\\A\\NESTED{i:04}"), dir.clone());
            ns.nodes
                .insert(format!("FOLDER2\\OTHER{i:04}"), dir.clone());
        }
        let root = ns.lookup(Path::new("")).unwrap();
        let names =
            |page: Vec<(String, Node)>| page.into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(
            names(directory_page(&ns, Path::new(""), &root, "", "", 2).unwrap()),
            ["FOLDER"]
        );
        let page = |ns: &Namespace, marker: &str| {
            directory_page(ns, folder, &dir, "FOLDER\\", marker, 2).unwrap()
        };
        assert_eq!(names(page(&ns, "")), ["!FIRST", "."]);
        let second = page(&ns, ".");
        assert!(Arc::ptr_eq(&second[0].1, &root));
        assert_eq!(names(second), ["..", ".HIDDEN"]);
        assert_eq!(names(page(&ns, ".HIDDEN")), ["A", "A.TXT"]);
        ns.nodes.remove("FOLDER\\A.TXT");
        ns.nodes.insert("FOLDER\\A0".into(), dir.clone());
        assert_eq!(names(page(&ns, "A.TXT")), ["A0", "A]"]);
        assert_eq!(names(page(&ns, "A]")), ["MIXED", "SS"]);
        assert!(page(&ns, "SS").is_empty());
        Ok(())
    }

    #[test]
    fn exact_directory_queries_return_the_display_name_and_existing_file_index() -> Result<()> {
        let server = Server::new();
        server
            .state
            .lock()
            .unwrap()
            .files
            .insert("disk:/Архив/A:🦔.txt".into(), Some(Vec::new()));
        let storage = TestRoot::new();
        let v = Volume::new(server.disk(), "fixture", "Test", &storage.0)?;
        let root = v.lookup(Path::new("")).unwrap();
        let folder = v.lookup(Path::new("Архив")).unwrap();
        let alias = v.lookup(&Path::new("Архив").join("A%3A🦔.txt")).unwrap();
        let requests = server.state.lock().unwrap().requests;
        let find = |dir: &Node, name: &str| {
            let mut output = [0; 255];
            let mut length = 0;
            let mut info = FileInfo::default();
            let code = yad_find_entry(
                &v,
                &OpenFile::new(dir.clone()),
                crate::wide(name).as_ptr(),
                &mut info,
                output.as_mut_ptr(),
                &mut length,
            );
            if code != STATUS_SUCCESS {
                return Err(code);
            }
            Ok((
                String::from_utf16(&output[..usize::from(length)]).unwrap(),
                info.index,
            ))
        };
        assert_eq!(
            find(&folder, "a%3a🦔.TXT").unwrap(),
            ("A%3A🦔.txt".into(), alias.entry.lock().unwrap().id)
        );
        assert_eq!(
            find(&folder, ".").unwrap(),
            (".".into(), folder.entry.lock().unwrap().id)
        );
        assert_eq!(
            find(&folder, "..").unwrap(),
            ("..".into(), root.entry.lock().unwrap().id)
        );
        assert_eq!(find(&root, "."), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        assert_eq!(find(&root, ".."), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        assert_eq!(find(&root, "absent.txt"), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        assert_eq!(server.state.lock().unwrap().requests, requests);
        Ok(())
    }
}
