//! Read the single-file Ed25519 envelope used for distributing hash data.
use crate::{
    ART_BOXES, CENTER_BOX, HASH_SIZE,
    catalog::{SPECIAL_CIDS, valid_hash},
};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Map, Value, json};
use std::{
    ffi::OsString,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

pub const HEADER: &str = "mdript-hashes-v1";
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_CARDS: usize = 100_000;
const MAX_HASHES: usize = 200_000;
const MAX_HASHES_PER_CARD: usize = 256;
const FORMAT: u64 = 2;
// Add the active and optional offline backup Ed25519 public keys as 64 hex digits.
const TRUSTED_KEYS: &[&str] = &[
    // 常用
    "0b753165cd35f297478b31f54476cfeacf4a9411dbe098ae5a262472d55757fd",
    // 予備（秘密鍵はオフラインで保管する）
    "6be4b107515d3f992446dd672754211aa280916df25f2243b67d66882051cf33",
];

pub fn trusted_keys() -> Result<Vec<[u8; 32]>, String> {
    if TRUSTED_KEYS.len() > 2 {
        return Err("照合データの公開鍵は2本までです".into());
    }
    TRUSTED_KEYS
        .iter()
        .map(|key| {
            decode_hex(key.as_bytes()).ok_or_else(|| "照合データの公開鍵が正しくありません".into())
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    InvalidSignature,
    NewerVersion,
    InvalidData,
    Io(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("照合データが 8 MiB を超えています"),
            Self::InvalidSignature => f.write_str("照合データの署名を確認できませんでした"),
            Self::NewerVersion => f.write_str("この版では新しい照合データを読み込めません"),
            Self::InvalidData => f.write_str("照合データの形式が正しくありません"),
            Self::Io(error) => f.write_str(error),
        }
    }
}

#[derive(Debug)]
pub struct Database {
    pub sequence: u64,
    pub hashes: Map<String, Value>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode_hex<const N: usize>(hex: &[u8]) -> Option<[u8; N]> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    if hex.len() != N * 2 {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(hex.as_chunks::<2>().0) {
        *byte = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(bytes)
}

pub fn read_bounded(
    mut reader: impl Read,
    mut check: impl FnMut() -> Result<(), Error>,
) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        check()?;
        let limit = chunk.len().min(MAX_BYTES + 1 - bytes.len());
        let count = match reader.read(&mut chunk[..limit]) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::Io(error.to_string())),
        };
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len() + count > MAX_BYTES {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

pub fn generation_meta() -> Value {
    json!({"format": FORMAT, "art_boxes": ART_BOXES, "hash_size": HASH_SIZE})
}

pub fn cache_generation() -> String {
    // Increment the revision if decoding or hash calculation changes without changing the boxes.
    let settings = json!({"revision": 1, "meta": generation_meta(), "center": CENTER_BOX, "special": SPECIAL_CIDS});
    hex(ring::digest::digest(&ring::digest::SHA256, settings.to_string().as_bytes()).as_ref())
}

pub fn valid_cid(cid: &str) -> bool {
    !cid.is_empty() && cid.len() <= 20 && cid.bytes().all(|b| b.is_ascii_digit())
}

pub fn validate_hashes(meta: &Value, hashes: &Map<String, Value>) -> Result<(), Error> {
    let expected = generation_meta();
    let format = meta["format"].as_u64().ok_or(Error::InvalidData)?;
    if format > FORMAT {
        return Err(Error::NewerVersion);
    }
    if format != FORMAT || !meta["art_boxes"].is_array() || !meta["hash_size"].is_u64() {
        return Err(Error::InvalidData);
    }
    if meta["art_boxes"] != expected["art_boxes"] || meta["hash_size"] != expected["hash_size"] {
        return Err(Error::NewerVersion);
    }
    if meta.as_object().is_none_or(|meta| meta.len() != 5)
        || hashes.is_empty()
        || hashes.len() > MAX_CARDS
        || meta["cards"].as_u64() != Some(hashes.len() as u64)
    {
        return Err(Error::InvalidData);
    }
    let mut count = 0;
    for (cid, hashes) in hashes {
        let hashes = hashes.as_array().ok_or(Error::InvalidData)?;
        if !valid_cid(cid) || hashes.is_empty() || hashes.len() > MAX_HASHES_PER_CARD {
            return Err(Error::InvalidData);
        }
        count += hashes.len();
        let length = if SPECIAL_CIDS.contains(&cid.as_str()) {
            48
        } else {
            32
        };
        if count > MAX_HASHES
            || hashes
                .iter()
                .any(|hash| valid_hash(hash).is_none_or(|hash| hash.len() != length))
        {
            return Err(Error::InvalidData);
        }
    }
    if meta["images"].as_u64() != Some(count as u64) {
        return Err(Error::InvalidData);
    }
    Ok(())
}

pub fn verify(bytes: &[u8], keys: &[[u8; 32]]) -> Result<Database, Error> {
    if bytes.len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let mut lines = bytes.splitn(3, |&b| b == b'\n');
    let header = lines.next().ok_or(Error::InvalidData)?;
    let version = std::str::from_utf8(header)
        .ok()
        .and_then(|header| header.strip_prefix("mdript-hashes-v"))
        .and_then(|version| version.parse::<u32>().ok())
        .filter(|&version| version > 0)
        .ok_or(Error::InvalidData)?;
    let signature =
        decode_hex::<64>(lines.next().ok_or(Error::InvalidData)?).ok_or(Error::InvalidSignature)?;
    let payload = lines.next().ok_or(Error::InvalidData)?;
    let mut message = Vec::with_capacity(header.len() + 1 + payload.len());
    message.extend_from_slice(header);
    message.push(b'\n');
    message.extend_from_slice(payload);
    if !keys.iter().any(|key| {
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&message, &signature)
            .is_ok()
    }) {
        return Err(Error::InvalidSignature);
    }
    if version > 1 {
        return Err(Error::NewerVersion);
    }
    if header != HEADER.as_bytes() {
        return Err(Error::InvalidData);
    }
    let mut value: Value = serde_json::from_slice(payload).map_err(|_| Error::InvalidData)?;
    let object = value.as_object_mut().ok_or(Error::InvalidData)?;
    if object.len() != 4
        || object
            .get("created")
            .and_then(Value::as_str)
            .is_none_or(|date| {
                date.is_empty() || date.len() > 128 || date.chars().any(char::is_control)
            })
    {
        return Err(Error::InvalidData);
    }
    let sequence = object
        .get("sequence")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or(Error::InvalidData)?;
    let hashes = match object.remove("hashes") {
        Some(Value::Object(hashes)) => hashes,
        _ => return Err(Error::InvalidData),
    };
    validate_hashes(&value["meta"], &hashes)?;
    Ok(Database { sequence, hashes })
}

pub fn read_file(path: &Path, keys: &[[u8; 32]]) -> Result<Option<Database>, Error> {
    match File::open(path) {
        Ok(file) => verify(&read_bounded(file, || Ok(()))?, keys).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Io(error.to_string())),
    }
}

/// Serialize replacements of the same file across processes. Check the current
/// destination while holding the lock, immediately before committing.
pub fn atomic_replace(
    path: &Path,
    bytes: &[u8],
    before_commit: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let filename = path.file_name().ok_or("invalid output path")?;

    // Keep the lock file in place so every writer locks the same file, even
    // after a crash or after replacing the destination.
    let mut lock_name = OsString::from(filename);
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    lock.try_lock()
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;

    let (temporary, mut file) = loop {
        let mut name = OsString::from(filename);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}-{next}.tmp", std::process::id()));
        let temporary = path.with_file_name(name);
        match File::create_new(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("{}: {error}", temporary.display())),
        }
    };
    let staged = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = staged.map_err(|e| e.to_string()).and_then(|()| {
        if !before_commit()? {
            return Ok(false);
        }
        fs::rename(&temporary, path).map_err(|e| e.to_string())?;
        Ok(true)
    });
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(temporary);
    }
    result
}
