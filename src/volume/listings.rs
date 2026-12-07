use crate::{Result, journal, provider::Resource};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::Read,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 4096;
const MAX_FOLDERS: usize = 64;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Clone, Deserialize, Serialize)]
struct Snapshot {
    key: String,
    remote: String,
    saved: SystemTime,
    items: Vec<Resource>,
}

impl Snapshot {
    fn valid(&self) -> bool {
        let mut names = HashSet::new();
        self.saved.elapsed().is_ok_and(|age| age < MAX_AGE)
            && self.items.iter().all(|item| {
                !item.name.is_empty()
                    && !item.name.contains('/')
                    && item
                        .path
                        .strip_prefix(self.remote.trim_end_matches('/'))
                        .and_then(|tail| tail.strip_prefix('/'))
                        == Some(item.name.as_str())
                    && item.length().is_ok()
                    && names.insert(&item.name)
            })
    }
}

pub(super) struct Listings {
    file: PathBuf,
    folders: VecDeque<Arc<Snapshot>>,
    dirty: bool,
}

impl Listings {
    pub fn load(file: PathBuf) -> Self {
        let mut folders = VecDeque::new();
        if let Ok(input) = File::open(&file)
            && let Ok(decoded) =
                serde_json::from_reader::<_, Vec<Snapshot>>(input.take(MAX_BYTES + 1))
        {
            for snapshot in decoded.into_iter().filter(Snapshot::valid) {
                folders.push_back(Arc::new(snapshot));
            }
        }
        let mut cache = Self {
            file,
            folders,
            dirty: false,
        };
        cache.trim();
        cache
    }

    fn trim(&mut self) {
        let mut files: usize = self.folders.iter().map(|folder| folder.items.len()).sum();
        while self.folders.len() > MAX_FOLDERS || files > MAX_FILES {
            files -= self.folders.pop_front().unwrap().items.len();
        }
    }

    pub fn get(&self, key: &str, remote: &str) -> Option<Vec<Resource>> {
        self.folders
            .iter()
            .find(|folder| {
                folder.key == key
                    && folder.remote == remote
                    && folder.saved.elapsed().is_ok_and(|age| age < MAX_AGE)
            })
            .map(|folder| folder.items.clone())
    }

    pub fn remember(&mut self, key: &str, remote: &str, items: &[Resource]) {
        self.invalidate(|index| index == key);
        if items.len() <= MAX_FILES {
            self.folders.push_back(Arc::new(Snapshot {
                key: key.to_owned(),
                remote: remote.to_owned(),
                saved: SystemTime::now(),
                items: items.to_vec(),
            }));
            self.trim();
            self.dirty = true;
        }
    }

    pub fn invalidate(&mut self, mut matches: impl FnMut(&str) -> bool) {
        let previous = self.folders.len();
        self.folders.retain(|folder| !matches(&folder.key));
        self.dirty |= self.folders.len() != previous;
    }

    pub fn pending_save(&mut self) -> Option<impl FnOnce() -> Result<()> + use<>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let file = self.file.clone();
        let folders = self.folders.clone();
        Some(move || {
            let mut bytes = Vec::new();
            let mut size = 2;
            // Сохраняем последние снимки, которые помещаются в предел кэша.
            for folder in folders.iter().rev() {
                let json = serde_json::to_vec(folder.as_ref())?;
                size += json.len() as u64 + 1;
                if size > MAX_BYTES {
                    break;
                }
                bytes.push(json);
            }
            let mut data = Vec::with_capacity(size.min(MAX_BYTES) as usize);
            data.push(b'[');
            for (index, item) in bytes.iter().rev().enumerate() {
                if index > 0 {
                    data.push(b',');
                }
                data.extend_from_slice(item);
            }
            data.push(b']');
            fs::create_dir_all(file.parent().unwrap())?;
            let temp = file.with_extension("new");
            fs::write(&temp, data)?;
            journal::rename(&temp, &file, true)
        })
    }
}
