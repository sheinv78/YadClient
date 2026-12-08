use crate::provider::CloudStorage;
use crate::{Result, journal, provider::Identity};
use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

pub(super) const BLOCK_SIZE: u64 = 512 * 1024;
const INITIAL_BLOCK_SIZE: u64 = 64 * 1024;
const SEQUENTIAL_BLOCKS: usize = 8;
const SLOTS: usize = 128;

#[derive(Clone, Eq, Hash, PartialEq)]
struct Block {
    scope: Option<(u64, u64)>,
    file: Identity,
    size: u64,
    start: u64,
}

impl Block {
    fn end(&self) -> u64 {
        let end = if self.start == 0 {
            INITIAL_BLOCK_SIZE
        } else {
            (self.start / BLOCK_SIZE + 1) * BLOCK_SIZE
        };
        end.min(self.size)
    }

    fn length(&self) -> usize {
        (self.end() - self.start) as usize
    }
}

#[derive(Default)]
struct Slots {
    data: Option<File>,
    recent: VecDeque<(Block, u64)>,
    loading: HashSet<Block>,
}

impl Slots {
    fn reserve(&mut self, first: Block, requested: usize) -> Vec<Block> {
        let sequential = self.recent.back().is_some_and(|(previous, _)| {
            previous.scope == first.scope
                && previous.file == first.file
                && previous.size == first.size
                && previous.end() == first.start
        });
        let limit = if first.start == 0 && requested >= INITIAL_BLOCK_SIZE as usize {
            2
        } else if sequential && first.start >= BLOCK_SIZE {
            SEQUENTIAL_BLOCKS
        } else {
            1
        };
        let mut blocks = vec![first];
        for _ in 1..limit {
            let last = blocks.last().unwrap();
            if last.end() == last.size {
                break;
            }
            let next = Block {
                start: last.end(),
                ..last.clone()
            };
            if self.loading.contains(&next) || self.recent.iter().any(|(key, _)| *key == next) {
                break;
            }
            blocks.push(next);
        }
        self.loading.extend(blocks.iter().cloned());
        blocks
    }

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

    pub fn contains_entire_file(&self, file: &Identity, size: u64) -> bool {
        let needed = size.div_ceil(BLOCK_SIZE) + u64::from(size > INITIAL_BLOCK_SIZE);
        if needed == 0 || needed > SLOTS as u64 {
            return false;
        }
        let slots = self.slots.lock().unwrap();
        slots
            .recent
            .iter()
            .filter(|(block, _)| block.scope.is_none() && block.size == size && block.file == *file)
            .count() as u64
            == needed
    }

    pub fn read(
        &self,
        disk: &dyn CloudStorage,
        file: &Identity,
        size: u64,
        scope: Option<(u64, u64)>,
        mut start: u64,
        mut out: &mut [u8],
    ) -> Result<()> {
        while !out.is_empty() {
            let block_start = if (INITIAL_BLOCK_SIZE..BLOCK_SIZE).contains(&start) {
                INITIAL_BLOCK_SIZE
            } else {
                start / BLOCK_SIZE * BLOCK_SIZE
            };
            let block = Block {
                scope,
                file: file.clone(),
                size,
                start: block_start,
            };
            let offset = (start - block_start) as usize;
            let count = (block.length() - offset).min(out.len());
            let (part, rest) = out.split_at_mut(count);
            self.read_block(disk, block, offset, part)?;
            start += count as u64;
            out = rest;
        }
        Ok(())
    }

    fn read_block(
        &self,
        disk: &dyn CloudStorage,
        block: Block,
        offset: usize,
        out: &mut [u8],
    ) -> Result<()> {
        let mut slots = self.slots.lock().unwrap();
        loop {
            if slots.read(&block, offset, out) {
                return Ok(());
            }
            if !slots.loading.contains(&block) {
                break;
            }
            slots = self.ready.wait(slots).unwrap();
        }
        let blocks = slots.reserve(block, out.len());
        drop(slots);
        let result = self.fetch(disk, &blocks, offset, out);
        let mut slots = self.slots.lock().unwrap();
        for block in blocks {
            slots.loading.remove(&block);
        }
        self.ready.notify_all();
        result
    }

    fn fetch(
        &self,
        disk: &dyn CloudStorage,
        blocks: &[Block],
        offset: usize,
        out: &mut [u8],
    ) -> Result<()> {
        let first = &blocks[0];
        let size = first.size as i64;
        let start = first.start as i64;
        let end = blocks.last().unwrap().end() as i64;
        let mut input = if first.scope.is_some() {
            disk.open_range(&first.file, size, start, end)?
        } else {
            disk.open_listed_range(&first.file, size, start, end)?
        };
        // Даже при упреждающем чтении в памяти находится только один блок ответа.
        let mut buffer = vec![0; blocks.iter().map(Block::length).max().unwrap()];
        for (index, block) in blocks.iter().enumerate() {
            let bytes = &mut buffer[..block.length()];
            if let Err(error) = input.read_exact(bytes) {
                if index == 0 {
                    return Err(error.into());
                }
                break;
            }
            if index == 0 {
                out.copy_from_slice(&bytes[offset..offset + out.len()]);
            }
            let mut slots = self.slots.lock().unwrap();
            if slots.store(&self.directory, block.clone(), bytes).is_err() {
                // Даже при нехватке места запрошенные приложением байты уже в out.
                slots.clear();
                break;
            }
            self.ready.notify_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_the_least_recently_read_slot_and_removes_the_scratch_file() -> Result<()> {
        let directory = crate::tests::TestRoot::new();
        let key = |n: usize| Block {
            scope: None,
            file: Identity {
                path: "disk:/sample".into(),
                version: "one".into(),
            },
            size: (SLOTS + 1) as u64 * BLOCK_SIZE,
            start: n as u64 * BLOCK_SIZE,
        };
        let mut slots = Slots::default();
        for i in 0..SLOTS {
            slots.store(&directory.0, key(i), &[i as u8])?;
        }
        let mut byte = [0];
        assert!(slots.read(&key(0), 0, &mut byte));
        slots.store(&directory.0, key(SLOTS), &[255])?;
        assert!(!slots.read(&key(1), 0, &mut byte));
        assert!(slots.read(&key(0), 0, &mut byte));
        assert_eq!(byte, [0]);
        assert!(slots.read(&key(SLOTS), 0, &mut byte));
        assert_eq!(byte, [255]);
        assert!(slots.data.as_ref().unwrap().metadata()?.len() <= 64 * 1024 * 1024);
        drop(slots);
        assert_eq!(std::fs::read_dir(&directory.0)?.count(), 0);
        Ok(())
    }
}
