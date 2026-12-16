use mdript_core::{
    catalog::{BUNDLED, Catalog, merge_hashes, valid_hash},
    decode::load_rgb,
    identify::identify_trusted,
    signed_hashes::{self, Database},
};
use serde_json::{Map, Value, json};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub(crate) fn read_object(path: &Path) -> Option<Value> {
    let value = serde_json::from_str::<Value>(&fs::read_to_string(path).ok()?).ok()?;
    value.is_object().then_some(value)
}

fn within_distance(existing: &str, candidate: &str, min_distance: u32) -> bool {
    existing
        .get(..32)
        .and_then(|hash| u128::from_str_radix(hash, 16).ok())
        .zip(u128::from_str_radix(candidate, 16).ok())
        .is_some_and(|(a, b)| (a ^ b).count_ones() < min_distance)
}

pub(crate) fn baseline(remote: Option<Database>) -> Map<String, Value> {
    let base: Value = serde_json::from_str(BUNDLED).expect("valid bundled hashes");
    let mut hashes = base["hashes"]
        .as_object()
        .expect("bundled hash table")
        .clone();
    if let Some(remote) = remote {
        merge_hashes(&mut hashes, &remote.hashes);
    }
    hashes
}

pub(crate) fn loaded_hashes(
    mut hashes: Map<String, Value>,
    user: Option<&Value>,
) -> (Map<String, Value>, Vec<String>) {
    let mut packs = Vec::new();
    if let Some(user) = user.filter(|value| value["meta"]["format"] == 2) {
        if let Some(list) = user["meta"]["packs"].as_array() {
            packs = list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            packs.sort();
            packs.dedup();
        }
        if let Some(extra) = user["hashes"].as_object() {
            merge_hashes(&mut hashes, extra);
        }
    }
    (hashes, packs)
}

pub fn load_catalog(user_dir: &Path) -> Catalog {
    let user = read_object(&user_dir.join("card_hashes_user.json"));
    let names = fs::read_to_string(user_dir.join("card_names.json")).ok();
    let (hashes, _) = loaded_hashes(
        baseline(crate::remote_hashes::load(user_dir)),
        user.as_ref(),
    );
    Catalog::from_hashes(&hashes, names.as_deref())
}

/// 照合用ハッシュを持っているカードID（learn で登録できるカード）。
pub fn known_card_ids(user_dir: &Path) -> std::collections::HashSet<String> {
    let user = read_object(&user_dir.join("card_hashes_user.json"));
    let (hashes, _) = loaded_hashes(
        baseline(crate::remote_hashes::load(user_dir)),
        user.as_ref(),
    );
    hashes.into_iter().map(|(cid, _)| cid).collect()
}

/// 照合データの件数（カード種類数・ハッシュ数・カード名の件数と取得日時）。画面の表示用。
pub fn data_summary(user_dir: &Path) -> Value {
    let user = read_object(&user_dir.join("card_hashes_user.json"));
    let (map, _) = loaded_hashes(
        baseline(crate::remote_hashes::load(user_dir)),
        user.as_ref(),
    );
    let cards = map.len();
    let hashes: usize = map
        .values()
        .filter_map(Value::as_array)
        .map(|list| list.iter().filter(|h| valid_hash(h).is_some()).count())
        .sum();
    let names = read_object(&user_dir.join("card_names.json"));
    let name_count = names
        .as_ref()
        .and_then(|n| n["cards"].as_object())
        .map_or(0, |c| c.len());
    let fetched = names
        .as_ref()
        .and_then(|n| n["meta"]["fetched"].as_str())
        .unwrap_or("")
        .to_owned();
    let english_names = names
        .as_ref()
        .and_then(|n| n["cards"].as_object())
        .map_or(0, |cards| {
            cards
                .values()
                .filter(|card| {
                    card["e"].as_str().is_some_and(|s| !s.is_empty())
                        || (card["l"] == "en" && card["n"].as_str().is_some_and(|s| !s.is_empty()))
                })
                .count()
        });
    json!({"cards":cards,"hashes":hashes,"names":name_count,"english_names":english_names,"names_fetched":fetched})
}

pub(crate) fn save_hashes_checked(
    path: &Path,
    base: &Map<String, Value>,
    hashes: &Map<String, Value>,
    packs: &[String],
    check: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let mut extra = Map::new();
    for (cid, values) in hashes {
        if let Some(values) = values.as_array() {
            let originals = base.get(cid).and_then(Value::as_array);
            let diff: Vec<_> = values
                .iter()
                .filter(|value| !originals.is_some_and(|values| values.contains(value)))
                .cloned()
                .collect();
            if !diff.is_empty() {
                extra.insert(cid.clone(), Value::Array(diff));
            }
        }
    }
    let data = json!({"meta":{"format":2,"cards":extra.len(),"packs":packs},"hashes":extra});
    let bytes = serde_json::to_vec(&data).map_err(|e| e.to_string())?;
    fs::create_dir_all(path.parent().ok_or("invalid user-data path")?)
        .map_err(|e| e.to_string())?;
    signed_hashes::atomic_replace(path, &bytes, || check().map(|()| true)).map(|_| ())
}

/// 画像1枚のハッシュをカードIDの照合用に追加する（Python 版 cli.learn と同じ判定）。
pub fn learn_image(cid: &str, image: &Path, user_dir: &Path) -> Result<Value, String> {
    let user_dir = crate::paths::validate_user_data(user_dir)?;
    learn(cid, image, &user_dir)
}

fn learn(cid: &str, image: &Path, user_dir: &Path) -> Result<Value, String> {
    learn_with_remote(cid, image, user_dir, crate::remote_hashes::load)
}

fn learn_with_remote(
    cid: &str,
    image: &Path,
    user_dir: &Path,
    remote: impl FnOnce(&Path) -> Option<Database>,
) -> Result<Value, String> {
    let guard = WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let user_path = user_dir.join("card_hashes_user.json");
    let user = read_object(&user_path);
    let names = fs::read_to_string(user_dir.join("card_names.json")).ok();
    let base = baseline(remote(user_dir));
    let (mut hashes, packs) = loaded_hashes(base.clone(), user.as_ref());
    let catalog = Catalog::from_hashes(&hashes, names.as_deref());
    if !hashes.contains_key(cid) {
        return Err(format!("カードID {cid} は照合用データにありません"));
    }
    let image = load_rgb(image)?;
    let found = identify_trusted(&image, &catalog).ok_or(
        "カードの位置を決められませんでした（カードの拡大画面か詳細画面を全画面で撮った画像を使ってください）",
    )?;
    let current = format!(
        "{}（{}）  現在の照合: {}（{}）距離 {}",
        catalog.display_name(cid, false),
        cid,
        catalog.display_name(&found.card_id, false),
        found.card_id,
        found.distance
    );
    let message = if found.card_id == cid && found.confirmed() {
        "すでに確定できるので、追加しません"
    } else {
        let present = hashes
            .get(cid)
            .and_then(Value::as_array)
            .is_some_and(|list| {
                list.iter()
                    .filter_map(valid_hash)
                    .any(|known| within_distance(known, &found.hash, 1))
            });
        if present {
            "近いハッシュがすでにあるので、追加しません"
        } else {
            hashes
                .get_mut(cid)
                .and_then(Value::as_array_mut)
                .ok_or("invalid hashes for card")?
                .push(json!(found.hash));
            save_hashes_checked(&user_path, &base, &hashes, &packs, || Ok(()))?;
            "照合用ハッシュを追加しました"
        }
    };
    drop(guard);
    Ok(json!({"current":current,"message":message}))
}

pub fn run(args: Vec<OsString>) -> Result<(), String> {
    if args.len() == 1 && args[0] == "--help" {
        println!("mdript-cli learn CID IMAGE --user-data ABS_DIR");
        return Ok(());
    }
    if args.len() != 4 || args[2] != "--user-data" {
        return Err("usage: mdript-cli learn CID IMAGE --user-data ABS_DIR".into());
    }
    let cid = args[0].to_str().ok_or("CID must be Unicode")?;
    let image = PathBuf::from(&args[1]);
    let user_dir = PathBuf::from(&args[3]);
    let user_dir = crate::paths::validate_user_data(&user_dir)?;
    println!("{}", learn(cid, &image, &user_dir)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use std::thread;

    #[test]
    fn concurrent_learns_keep_the_user_file_valid() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../local-results")
            .join(format!("learn-concurrent-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let image_path = root.join("input.png");
        let image = RgbImage::from_fn(400, 600, |x, y| {
            Rgb([
                (x * 7 + y * 3) as u8,
                (x * y / 17) as u8,
                ((x * 11) ^ (y * 5)) as u8,
            ])
        });
        image.save(&image_path).unwrap();
        let user_data = root.join("isolated-user-data");
        let outputs: Vec<_> = thread::scope(|scope| {
            let tasks: Vec<_> = (0..2)
                .map(|_| scope.spawn(|| learn("4138", &image_path, &user_data)))
                .collect();
            tasks.into_iter().map(|task| task.join().unwrap()).collect()
        });
        assert!(outputs.iter().all(Result::is_ok), "{outputs:?}");
        let saved = read_object(&user_data.join("card_hashes_user.json")).unwrap();
        assert_eq!(saved["meta"]["format"], 2);
        assert_eq!(saved["meta"]["cards"], 1);
        assert_eq!(saved["hashes"]["4138"].as_array().unwrap().len(), 1);
        assert!(!user_data.join("card_hashes_user.json.tmp").exists());
    }

    #[test]
    fn learning_does_not_copy_remote_hashes_to_the_user_file() {
        use crate::remote_hashes::{
            load_with_keys,
            tests::{Temp, key, payload, public, signed},
        };
        let temp = Temp::new();
        let key = key();
        let file = temp.0.join("card_hashes_remote.signed");
        let bytes = signed(&key, signed_hashes::HEADER, &payload(1));
        fs::write(file, bytes).unwrap();
        let image_path = temp.0.join("input.png");
        RgbImage::from_fn(400, 600, |x, y| {
            Rgb([
                (x * 7 + y * 3) as u8,
                (x * y / 17) as u8,
                ((x * 11) ^ (y * 5)) as u8,
            ])
        })
        .save(&image_path)
        .unwrap();
        let outcome = learn_with_remote("4138", &image_path, &temp.0, |dir| {
            load_with_keys(dir, &[public(&key)])
        })
        .unwrap();
        assert_eq!(outcome["message"], "照合用ハッシュを追加しました");
        let saved = read_object(&temp.0.join("card_hashes_user.json")).unwrap();
        assert_eq!(saved["meta"]["cards"], 1);
        assert!(saved["hashes"].get("4138").is_some());
        assert!(saved["hashes"].get("900001").is_none());
    }

    #[test]
    fn distance_threshold_is_strict() {
        let zero = "00000000000000000000000000000000";
        let one = "00000000000000000000000000000001";
        assert!(within_distance(zero, zero, 1));
        assert!(!within_distance(zero, one, 1));
        assert!(within_distance(zero, one, 2));
        assert!(within_distance(&format!("{zero}{zero}"), one, 2));
    }

    #[test]
    fn save_ignores_stale_temporary_files() {
        use crate::remote_hashes::tests::Temp;

        let temp = Temp::new();
        let path = temp.0.join("card_hashes_user.json");
        let stale = temp.0.join("card_hashes_user.json.tmp");
        fs::write(&path, b"previous").unwrap();
        fs::write(&stale, b"partial write").unwrap();

        let base = baseline(None);
        let mut hashes = base.clone();
        hashes.insert("900001".into(), json!(["0".repeat(32)]));
        save_hashes_checked(&path, &base, &hashes, &[], || Ok(())).unwrap();

        let saved = read_object(&path).unwrap();
        assert_eq!(saved["hashes"]["900001"], json!(["0".repeat(32)]));
        assert_eq!(fs::read(&stale).unwrap(), b"partial write");
    }

    #[test]
    fn interrupted_save_keeps_previous_file_and_removes_temporary() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../local-results")
            .join(format!("learn-interrupt-{}", std::process::id()))
            .join("isolated-user-data");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("card_hashes_user.json");
        fs::write(&path, b"previous").unwrap();
        let base = baseline(None);
        let (hashes, packs) = loaded_hashes(base.clone(), None);
        let result = save_hashes_checked(&path, &base, &hashes, &packs, || Err("cancelled".into()));
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert!(!root.join("card_hashes_user.json.tmp").exists());
    }
}
