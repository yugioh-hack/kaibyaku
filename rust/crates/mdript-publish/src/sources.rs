use chrono::NaiveDate;
use mdript_core::{
    artwork_hash,
    catalog::SPECIAL_CIDS,
    decode::load_rgb,
    signed_hashes::{cache_generation, valid_cid},
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    fs::{self, Metadata},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::UNIX_EPOCH,
};

use crate::Options;

pub fn read_json(path: &Path) -> Result<Value, String> {
    fs::read(path)
        .map_err(|e| format!("{}: {e}", path.display()))
        .and_then(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
        })
}

pub fn file_state(metadata: &Metadata) -> Result<String, String> {
    if !metadata.is_file() {
        return Err("Not a regular file".into());
    }
    let modified = metadata.modified().map_err(|e| e.to_string())?;
    let ns = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Ok(format!("{}:{ns}", metadata.len()))
}

fn state(path: &Path) -> Result<String, String> {
    fs::symlink_metadata(path)
        .map_err(|e| e.to_string())
        .and_then(|m| file_state(&m))
}

fn cards(path: &Path) -> Result<HashSet<String>, String> {
    let data = read_json(path)?;
    let list = data
        .as_array()
        .ok_or_else(|| format!("{}: expected a list of cards", path.display()))?;
    let mut ids = HashSet::new();
    for card in list {
        let cid = match &card["id"] {
            Value::Number(number) => number.to_string(),
            Value::String(string) => string.clone(),
            _ => continue,
        };
        if valid_cid(&cid) {
            ids.insert(cid);
        }
    }
    if ids.is_empty() {
        return Err(format!("{}: no card IDs", path.display()));
    }
    Ok(ids)
}

fn image_name(name: &str) -> bool {
    let path = Path::new(name);
    let mut parts = path.components();
    matches!(parts.next(), Some(Component::Normal(part)) if part == name)
        && parts.next().is_none()
        && !name.contains(['/', '\\', ':'])
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ["jpg", "jpeg", "png", "webp"].contains(&ext.to_ascii_lowercase().as_str())
            })
}

pub struct Source {
    pub cid: String,
    pub path: PathBuf,
    pub state: String,
    pub english: bool,
}

impl Source {
    fn cache_key(&self) -> String {
        // Hashes depend on file bytes and generation settings, not on the card ID.
        self.path.to_string_lossy().into_owned()
    }

    pub fn label(&self) -> String {
        format!("{} ({})", self.path.display(), self.cid)
    }

    pub fn hash(&self) -> Result<String, String> {
        let result = (|| {
            let image = load_rgb(&self.path)?;
            let bounds = [0, 0, image.width() as i64, image.height() as i64];
            let hash = artwork_hash(&image, bounds, false, true)?;
            if state(&self.path)? != self.state {
                return Err("Image changed during hashing".into());
            }
            Ok(hash)
        })();
        result.map_err(|e: String| format!("{}: {e}", self.label()))
    }

    pub fn for_card<'a>(&self, hash: &'a str) -> &'a str {
        if SPECIAL_CIDS.contains(&self.cid.as_str()) {
            hash
        } else {
            &hash[..32]
        }
    }
}

pub fn collect(options: &Options) -> Result<Vec<Source>, String> {
    let ja_cards = cards(&options.cards)?;
    let images = options
        .images
        .canonicalize()
        .map_err(|e| format!("{}: {e}", options.images.display()))?;
    let history = read_json(&options.history)?;
    let history = history
        .as_object()
        .ok_or("Expected history keyed by card ID")?;
    let mut sources = Vec::new();
    let mut skipped = 0;
    for cid in &ja_cards {
        let Some(entry) = history.get(cid) else {
            skipped += 1;
            continue;
        };
        let files = (|| {
            if entry.get("incomplete").is_some_and(|value| value != false) {
                return None;
            }
            // 'verified' is the last full verification date, not the last fetch date.
            NaiveDate::parse_from_str(entry["verified"].as_str()?, "%Y-%m-%d").ok()?;
            let files = entry["files"].as_object()?;
            let count = entry["image_count"].as_u64()?;
            if count == 0 || count != files.len() as u64 {
                return None;
            }
            files
                .iter()
                .map(|(name, recorded)| {
                    if !image_name(name) {
                        return None;
                    }
                    let path = images.join(name);
                    let state = state(&path).ok()?;
                    (state == recorded.as_str()?).then(|| Source {
                        cid: cid.clone(),
                        path,
                        state,
                        english: false,
                    })
                })
                .collect::<Option<Vec<_>>>()
        })();
        if let Some(files) = files {
            sources.extend(files);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        println!("Skipped {skipped} Japanese cards with missing or incomplete image records");
    }

    if let Some((cards_path, directory)) = &options.english {
        let listed = cards(cards_path)?;
        let mut seen = HashSet::new();
        let directory = directory
            .canonicalize()
            .map_err(|e| format!("{}: {e}", directory.display()))?;
        let suffix = Regex::new(r"(?:_alt[0-9]+|_[0-9]+| \([0-9]+\))+$").unwrap();
        for entry in fs::read_dir(directory).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| image_name(name)) else {
                continue;
            };
            let stem = Path::new(name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap();
            let cid = suffix.replace(stem, "");
            if !valid_cid(&cid) {
                continue;
            }
            let cid = cid.into_owned();
            seen.insert(cid.clone());
            let path = entry.path();
            let state = state(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            sources.push(Source {
                cid,
                path,
                state,
                english: true,
            });
        }
        let lacking = listed.difference(&seen).count();
        if lacking > 0 {
            println!("English cards with no image: {lacking}");
        }
    }
    sources.sort_by(|a, b| (a.english, &a.cid, &a.path).cmp(&(b.english, &b.cid, &b.path)));
    Ok(sources)
}

pub fn hash_all(sources: &[Source], cache: &Path) -> Result<(Vec<String>, Value), String> {
    let generation = cache_generation();
    let previous = read_json(cache)
        .ok()
        .filter(|cache| cache["generation"] == generation);
    let previous = previous
        .as_ref()
        .and_then(|cache| cache["files"].as_object());
    let next = AtomicUsize::new(0);
    let workers = thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    let mut hashes = vec![String::new(); sources.len()];
    thread::scope(|scope| {
        let work: Vec<_> = (0..workers.min(sources.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut computed = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(source) = sources.get(index) else {
                            break;
                        };
                        let cached = previous
                            .and_then(|files| files.get(&source.cache_key()))
                            .filter(|entry| entry["state"] == source.state)
                            .and_then(|entry| entry["hash"].as_str())
                            .filter(|hash| {
                                hash.len() == 48
                                    && hash
                                        .bytes()
                                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                            });
                        let hash = match cached {
                            Some(hash) => {
                                if state(&source.path).ok().as_ref() != Some(&source.state) {
                                    return Err(format!(
                                        "Image changed during hashing: {}",
                                        source.label()
                                    ));
                                }
                                hash.to_owned()
                            }
                            None => source.hash()?,
                        };
                        computed.push((index, hash));
                    }
                    Ok::<_, String>(computed)
                })
            })
            .collect();
        for worker in work {
            for (index, hash) in worker.join().map_err(|_| "Hash worker panicked")?? {
                hashes[index] = hash;
            }
        }
        Ok::<(), String>(())
    })?;
    let files: Map<_, _> = sources
        .iter()
        .zip(&hashes)
        .map(|(source, hash)| {
            (
                source.cache_key(),
                json!({"state": source.state, "hash": hash}),
            )
        })
        .collect();
    Ok((hashes, json!({"generation": generation, "files": files})))
}
