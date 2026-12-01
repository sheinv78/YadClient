use crate::{
    Result,
    disk::{Disk, Identity},
    journal,
};
use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

const BLOCK_SIZE: u64 = 512 * 1024;
const SLOTS: usize = 128;

#[derive(Clone, Eq, Hash, PartialEq)]
struct Block {
    file: Identity,
    size: u64,
    start: u64,
}

#[derive(Default)]
struct Slots {
    data: Option<File>,
    recent: VecDeque<(Block, u64)>,
    loading: HashSet<Block>,
}

impl Slots {
    fn read(&mut self, block: &Block, offset: usize, out: &mut [u8]) -> bool {
        let Some(index) = self.recent.iter().position(|(key, _)| key == block) else {
            return false;
        };
        let (key, slot) = self.recent.remove(index).unwrap();
        let file = self.data.as_mut().unwrap();
        if file
            .seek(SeekFrom::Start(slot * BLOCK_SIZE + offset as u64))
            .and_then(|_| file.read_exact(out))
            .is_err()
        {
            self.clear();
            return false;
        }
        self.recent.push_back((key, slot));
        true
    }

    fn store(&mut self, directory: &Path, block: Block, bytes: &[u8]) -> Result<()> {
        if self.data.is_none() {
            // Файл принадлежит одному подключению. Windows удалит его и при аварийном выходе.
            let path = directory.join(format!("read-{}.tmp", journal::unique_id()?));
            self.data = Some(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                    .open(path)?,
            );
        }
        let slot = if self.recent.len() == SLOTS {
            self.recent.pop_front().unwrap().1
        } else {
            self.recent.len() as u64
        };
        let file = self.data.as_mut().unwrap();
        file.seek(SeekFrom::Start(slot * BLOCK_SIZE))?;
        file.write_all(bytes)?;
        self.recent.push_back((block, slot));
        Ok(())
    }

    fn clear(&mut self) {
        self.recent.clear();
        self.data = None;
    }
}

pub(super) struct ReadCache {
    directory: PathBuf,
    slots: Mutex<Slots>,
    ready: Condvar,
}

impl ReadCache {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.into(),
            slots: Mutex::default(),
            ready: Condvar::new(),
        }
    }

    pub fn read(
        &self,
        disk: &Disk,
        file: &Identity,
        size: u64,
        mut start: u64,
        mut out: &mut [u8],
    ) -> Result<()> {
        while !out.is_empty() {
            let block_start = start / BLOCK_SIZE * BLOCK_SIZE;
            let block = Block {
                file: file.clone(),
                size,
                start: block_start,
            };
            let block_length = (size - block_start).min(BLOCK_SIZE) as usize;
            let offset = (start - block_start) as usize;
            let count = (block_length - offset).min(out.len());
            let (part, rest) = out.split_at_mut(count);
            self.read_block(disk, block, block_length, offset, part)?;
            start += count as u64;
            out = rest;
        }
        Ok(())
    }

    fn read_block(
        &self,
        disk: &Disk,
        block: Block,
        length: usize,
        offset: usize,
        out: &mut [u8],
    ) -> Result<()> {
        let mut slots = self.slots.lock().unwrap();
        loop {
            if slots.read(&block, offset, out) {
                return Ok(());
            }
            if slots.loading.insert(block.clone()) {
                break;
            }
            slots = self.ready.wait(slots).unwrap();
        }
        drop(slots);

        // Запрос одного блока не задерживает чтение других файлов и уже загруженных данных.
        let bytes = (|| -> Result<Vec<u8>> {
            let mut input = disk.open_range(
                &block.file,
                block.size as i64,
                block.start as i64,
                (block.start + length as u64) as i64,
            )?;
            let mut bytes = vec![0; length];
            input.read_exact(&mut bytes)?;
            Ok(bytes)
        })();
        let mut slots = self.slots.lock().unwrap();
        slots.loading.remove(&block);
        self.ready.notify_all();
        let bytes = bytes?;
        out.copy_from_slice(&bytes[offset..offset + out.len()]);
        // При нехватке места успешно прочитанные байты всё равно доходят до приложения.
        if slots.store(&self.directory, block, &bytes).is_err() {
            slots.clear();
        }
        Ok(())
    }
}
