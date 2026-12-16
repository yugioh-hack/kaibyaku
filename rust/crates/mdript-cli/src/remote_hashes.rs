use crate::updater::{self, check_cancelled, redirect_url_for};
use mdript_core::signed_hashes::{self, Database, Error};
use std::{fs, path::Path, time::Duration};

const URL: &str = "https://yugioh-hack.github.io/kaibyaku-data/card_hashes.signed";
const FILE_NAME: &str = "card_hashes_remote.signed";

#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    Disabled,
    Unchanged,
    Updated,
}

pub(crate) fn load(user_dir: &Path) -> Option<Database> {
    let keys = signed_hashes::trusted_keys().ok()?;
    load_with_keys(user_dir, &keys)
}

pub(crate) fn load_with_keys(user_dir: &Path, keys: &[[u8; 32]]) -> Option<Database> {
    if keys.is_empty() {
        return None;
    }
    signed_hashes::read_file(&user_dir.join(FILE_NAME), keys)
        .ok()
        .flatten()
}

fn error_message(error: Error) -> String {
    if error == Error::NewerVersion {
        format!("{error}。\n{}", updater::UPDATE_HINT)
    } else {
        error.to_string()
    }
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let uri: ureq::http::Uri = url.parse().map_err(|_| "invalid URL")?;
    let authority = uri.authority().ok_or("invalid URL")?.as_str();
    updater::allowed_url_for(url, authority)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into();
    let mut current = url.to_owned();
    for _ in 0..=10 {
        check_cancelled()?;
        let response = agent.get(&current).header("Accept-Encoding", "gzip").call();
        check_cancelled()?;
        let mut response = response.map_err(|e| e.to_string())?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
                .ok_or("リダイレクト先が見つかりません")?;
            current = redirect_url_for(&current, location, authority)?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let result = signed_hashes::read_bounded(response.body_mut().as_reader(), || {
            check_cancelled().map_err(Error::Io)
        });
        check_cancelled()?;
        return result.map_err(error_message);
    }
    Err("リダイレクト回数が多すぎます".into())
}

pub fn update(user_dir: &Path) -> Result<Update, String> {
    update_with(user_dir, &signed_hashes::trusted_keys()?, URL, |url| {
        updater::report("照合データを取得中...");
        fetch(url)
    })
}

fn update_with(
    user_dir: &Path,
    keys: &[[u8; 32]],
    url: &str,
    fetch: impl FnOnce(&str) -> Result<Vec<u8>, String>,
) -> Result<Update, String> {
    if keys.is_empty() {
        return Ok(Update::Disabled);
    }
    let user_dir = crate::paths::validate_user_data(user_dir)?;
    check_cancelled()?;
    let bytes = fetch(url)?;
    let incoming = signed_hashes::verify(&bytes, keys).map_err(error_message)?;
    let path = user_dir.join(FILE_NAME);
    let is_new = || {
        check_cancelled()?;
        let current = match signed_hashes::read_file(&path, keys) {
            Ok(Some(saved)) => saved.sequence,
            Err(error @ (Error::NewerVersion | Error::Io(_))) => return Err(error_message(error)),
            _ => 0,
        };
        match incoming.sequence.cmp(&current) {
            std::cmp::Ordering::Less => Err("保存済みより古い照合データです".into()),
            std::cmp::Ordering::Equal => Ok(false),
            std::cmp::Ordering::Greater => Ok(true),
        }
    };
    if !is_new()? {
        return Ok(Update::Unchanged);
    }
    fs::create_dir_all(&user_dir).map_err(|e| e.to_string())?;
    if signed_hashes::atomic_replace(&path, &bytes, is_new)? {
        Ok(Update::Updated)
    } else {
        Ok(Update::Unchanged)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::{Value, json};
    use std::{
        io::{self, Read},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    pub(crate) struct Temp(pub(crate) PathBuf);

    impl Temp {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
            fs::create_dir_all(&root).unwrap();
            let path = root.canonicalize().unwrap().join(format!(
                "remote-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .canonicalize()
                .unwrap();
            if let Ok(path) = self.0.canonicalize()
                && path.parent() == Some(root.as_path())
            {
                let _ = fs::remove_dir_all(path);
            }
        }
    }

    pub(crate) fn key() -> Ed25519KeyPair {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    pub(crate) fn public(key: &Ed25519KeyPair) -> [u8; 32] {
        key.public_key().as_ref().try_into().unwrap()
    }

    pub(crate) fn payload(sequence: u64) -> Value {
        let mut meta = signed_hashes::generation_meta();
        meta["cards"] = json!(1);
        meta["images"] = json!(1);
        json!({"sequence": sequence, "created": "2026-12-16T00:00:00Z", "meta": meta,
            "hashes": {"900001": ["00000000000000000000000000000000"]}})
    }

    pub(crate) fn signed(key: &Ed25519KeyPair, header: &str, value: &Value) -> Vec<u8> {
        let payload = serde_json::to_vec(value).unwrap();
        let mut message = format!("{header}\n").into_bytes();
        message.extend(&payload);
        let mut bytes = format!(
            "{header}\n{}\n",
            signed_hashes::hex(key.sign(&message).as_ref())
        )
        .into_bytes();
        bytes.extend(payload);
        bytes
    }

    #[test]
    fn no_public_key_means_no_fetch_or_save() {
        let temp = Temp::new();
        let path = temp.0.join("missing");
        assert_eq!(
            update_with(&path, &[], "invalid-url", |_| panic!("unexpected fetch")).unwrap(),
            Update::Disabled
        );
        assert!(!path.exists());
    }

    #[test]
    fn rejects_tampering_and_unknown_keys() {
        let key = key();
        let correct = public(&key);
        let wrong = public(&self::key());
        let mut bytes = signed(&key, signed_hashes::HEADER, &payload(1));
        assert!(signed_hashes::verify(&bytes, &[wrong, correct]).is_ok());
        assert_eq!(
            signed_hashes::verify(&bytes, &[wrong]).unwrap_err(),
            Error::InvalidSignature
        );
        bytes.push(b' ');
        assert_eq!(
            signed_hashes::verify(&bytes, &[correct]).unwrap_err(),
            Error::InvalidSignature
        );
    }

    #[test]
    fn rejects_malformed_payload_and_flags_authenticated_newer_formats() {
        let key = key();
        let keys = [public(&key)];
        let verify =
            |value| signed_hashes::verify(&signed(&key, signed_hashes::HEADER, &value), &keys);
        let mut data = payload(1);
        data["hashes"]["900001"] = json!(["0".repeat(48)]);
        assert_eq!(verify(data).unwrap_err(), Error::InvalidData);
        let mut data = payload(1);
        data["hashes"] = json!({"../1":["0".repeat(32)]});
        assert_eq!(verify(data).unwrap_err(), Error::InvalidData);
        let mut data = payload(0);
        assert_eq!(verify(data.clone()).unwrap_err(), Error::InvalidData);
        data["sequence"] = json!(1);
        data["meta"]["hash_size"] = json!(16);
        assert_eq!(verify(data).unwrap_err(), Error::NewerVersion);
        let next = signed(&key, "mdript-hashes-v2", &payload(2));
        let error = signed_hashes::verify(&next, &keys).unwrap_err();
        assert_eq!(error, Error::NewerVersion);
        assert!(error_message(error).contains(updater::LATEST_HINT));
    }

    #[test]
    fn stops_reading_before_consuming_an_oversize_stream() {
        let mut reader = io::repeat(b'x').take((signed_hashes::MAX_BYTES + 300) as u64);
        assert_eq!(
            signed_hashes::read_bounded(&mut reader, || Ok(())).unwrap_err(),
            Error::TooLarge
        );
        assert_eq!(reader.limit(), 299);
    }

    #[test]
    fn rejects_rollbacks_and_loads_only_verified_saved_data() {
        let key = key();
        let keys = [public(&key)];
        let temp = Temp::new();
        let test_url = "https://test.example/hashes";
        let set = |sequence| {
            update_with(&temp.0, &keys, test_url, |url| {
                assert_eq!(url, test_url);
                Ok(signed(&key, signed_hashes::HEADER, &payload(sequence)))
            })
        };
        assert_eq!(set(2).unwrap(), Update::Updated);
        assert_eq!(set(2).unwrap(), Update::Unchanged);
        assert!(set(1).unwrap_err().contains("保存済みより古い"));
        assert_eq!(load_with_keys(&temp.0, &keys).unwrap().sequence, 2);
        assert_eq!(set(3).unwrap(), Update::Updated);
        assert_eq!(load_with_keys(&temp.0, &keys).unwrap().sequence, 3);
        fs::write(temp.0.join(FILE_NAME), b"corrupted").unwrap();
        assert!(load_with_keys(&temp.0, &keys).is_none());
    }

    #[test]
    fn requires_https_and_refuses_cross_origin_redirects() {
        let authority = "test.example";
        let url = "https://test.example/folder/hashes";
        assert!(updater::allowed_url_for("http://test.example/hashes", authority).is_err());
        for target in [
            "https://other.example/hashes",
            "//other.example/hashes",
            "https://test.example:8080/",
        ] {
            assert!(redirect_url_for(url, target, authority).is_err());
        }
        assert_eq!(
            redirect_url_for(url, "next", authority).unwrap(),
            "https://test.example/folder/next"
        );
    }
}
