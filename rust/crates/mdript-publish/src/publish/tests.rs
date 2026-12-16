use super::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture {
    root: PathBuf,
    options: Options,
    old: String,
    new: String,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .canonicalize()
            .unwrap();
        let root = parent.join(format!(
            "publish-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let options = Options {
            cards: root.join("cards.json"),
            images: root.join("images"),
            history: root.join("history.json"),
            english: None,
            base: root.join("base.json"),
            out: root.join("hashes.signed"),
            key: root.join("keys/ed25519.pk8"),
            cache: root.join("cache.json"),
            max_new_cards: 300,
            max_new_hashes_existing: 200,
            initial: true,
            allow_large: false,
            dry_run: false,
        };
        crate::keygen(options.key.parent().unwrap()).unwrap();
        fs::create_dir(&options.images).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../mdript-core/tests/fixtures");
        let mut paths = Vec::new();
        for (name, original) in [("one.png", "0_full.png"), ("two_alt1.png", "6_full.png")] {
            let path = options.images.join(name);
            fs::copy(fixtures.join(original), &path).unwrap();
            let metadata = path.metadata().unwrap();
            paths.push(Source {
                cid: "1".into(),
                path,
                state: sources::file_state(&metadata).unwrap(),
                english: false,
            });
        }
        let old = paths[0].hash().unwrap()[..32].to_owned();
        let new = paths[1].hash().unwrap()[..32].to_owned();
        assert!((art_bits(&old) ^ art_bits(&new)).count_ones() >= EN_MIN_OTHER_DISTANCE);
        write_json(&options.cards, &json!([{"id":1},{"id":"2"}]));
        write_json(
            &options.history,
            &json!({
                "1": {"verified":"2026-11-07","image_count":1,"files":{"one.png":paths[0].state}},
                "2": {"verified":"2026-11-07","image_count":1,"files":{"two_alt1.png":paths[1].state}}
            }),
        );
        let fixture = Self {
            root,
            options,
            old,
            new,
        };
        fixture.base(&fixture.old);
        fixture
    }

    fn base(&self, hash: &str) {
        let mut meta = signed_hashes::generation_meta();
        meta["cards"] = json!(1);
        meta["images"] = json!(1);
        write_json(
            &self.options.base,
            &json!({"meta":meta,"hashes":{"1":[hash]}}),
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .canonicalize()
            .unwrap();
        if let Ok(path) = self.root.canonicalize()
            && path.parent() == Some(parent.as_path())
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn write_json(path: &Path, json: &Value) {
    fs::write(path, serde_json::to_vec(json).unwrap()).unwrap();
}

#[test]
fn publish_then_no_change_keeps_output_and_cache_bytes() {
    let mut f = Fixture::new();
    assert_eq!(
        run_with_trust(&f.options, &[]).unwrap(),
        json!({"changed":true,"sequence":1,"new_cards":1,"new_hashes":1,"excluded":0})
    );
    f.options.initial = false;
    let output = fs::read(&f.options.out).unwrap();
    let cache = fs::read(&f.options.cache).unwrap();
    assert_eq!(
        run_with_trust(&f.options, &[]).unwrap(),
        json!({"changed":false,"sequence":1,"new_cards":0,"new_hashes":0,"excluded":0})
    );
    assert_eq!(fs::read(&f.options.out).unwrap(), output);
    assert_eq!(fs::read(&f.options.cache).unwrap(), cache);

    fs::write(&f.options.out, b"tampered").unwrap();
    assert!(run_with_trust(&f.options, &[]).is_err());
    assert_eq!(fs::read(&f.options.out).unwrap(), b"tampered");
    assert_eq!(fs::read(&f.options.cache).unwrap(), cache);
}

#[test]
fn unsafe_sample_ignores_cache_and_leaves_files_untouched() {
    let f = Fixture::new();
    f.base(&f.new);
    let source = &sources::collect(&f.options).unwrap()[0];
    write_json(
        &f.options.cache,
        &json!({"generation":signed_hashes::cache_generation(),
            "files": {(source.path.to_string_lossy()): {"state":source.state, "hash":format!("{}{}",f.new,"0".repeat(16))}}
        }),
    );
    let before = fs::read(&f.options.cache).unwrap();
    assert!(run_with_trust(&f.options, &[]).unwrap_err().contains("95%"));
    assert!(!f.options.out.exists());
    assert_eq!(fs::read(&f.options.cache).unwrap(), before);
}

#[test]
fn limits_and_dry_run_write_nothing_and_allow_large_overrides_limits() {
    let mut f = Fixture::new();
    f.options.max_new_cards = 0;
    assert!(
        run_with_trust(&f.options, &[])
            .unwrap_err()
            .contains("Addition limit")
    );
    assert!(!f.options.out.exists() && !f.options.cache.exists());
    f.options.allow_large = true;
    f.options.dry_run = true;
    let report = run_with_trust(&f.options, &[]).unwrap();
    assert_eq!(report["changed"], false);
    assert_eq!(report["new_cards"], 1);
    assert!(!f.options.out.exists() && !f.options.cache.exists());
    f.options.dry_run = false;
    assert_eq!(run_with_trust(&f.options, &[]).unwrap()["sequence"], 1);
}

#[test]
fn excludes_both_nearby_candidates_but_keeps_the_special_family() {
    let sources: Vec<_> = ["1", "2", "3", "5224", "5271", "4"]
        .into_iter()
        .map(|cid| Source {
            cid: cid.into(),
            path: PathBuf::from(format!("{cid}.png")),
            state: String::new(),
            english: false,
        })
        .collect();
    let baseline = json!({"9":["ffffffffffffffffffffffffffffffff"]});
    let art = [
        "0".repeat(32),
        format!("{:032x}", 1),
        "5".repeat(32),
        "3".repeat(32),
        "3".repeat(32),
        "f".repeat(32),
    ];
    let hashes: Vec<_> = art
        .into_iter()
        .map(|hash| format!("{hash}{}", "0".repeat(16)))
        .collect();
    let (added, excluded) = additions(baseline.as_object().unwrap(), &sources, &hashes);
    assert_eq!(excluded, 3);
    assert_eq!(
        added.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["3", "5224", "5271"]
    );
}

#[test]
fn rejects_incomplete_and_stale_history_and_preserves_existing_key() {
    let f = Fixture::new();
    let key = fs::read(&f.options.key).unwrap();
    assert!(crate::keygen(f.options.key.parent().unwrap()).is_err());
    assert_eq!(fs::read(&f.options.key).unwrap(), key);
    let mut history = sources::read_json(&f.options.history).unwrap();
    history["1"]["incomplete"] = json!(true);
    history["2"]["files"]["two_alt1.png"] = json!("10:0");
    write_json(&f.options.history, &history);
    assert!(sources::collect(&f.options).unwrap().is_empty());
    assert!(run_with_trust(&f.options, &[]).unwrap_err().contains("95%"));
    assert!(!f.options.out.exists() && !f.options.cache.exists());
}

#[test]
fn existing_card_additions_have_their_own_limit() {
    let mut f = Fixture::new();
    let options = &mut f.options;
    let one = options.images.join("one.png");
    let mut files = Map::new();
    for i in 0..20 {
        let name = format!("one_alt{i}.png");
        let path = options.images.join(&name);
        fs::copy(&one, &path).unwrap();
        files.insert(
            name,
            json!(sources::file_state(&path.metadata().unwrap()).unwrap()),
        );
    }
    let second = options.images.join("two_alt1.png");
    files.insert(
        "two_alt1.png".into(),
        json!(sources::file_state(&second.metadata().unwrap()).unwrap()),
    );
    write_json(
        &options.history,
        &json!({
            "1": {"verified":"2026-11-07","image_count":files.len(),"files":files}
        }),
    );
    options.max_new_hashes_existing = 0;
    let error = run_with_trust(options, &[]).unwrap_err();
    assert!(
        error.contains("1 hashes on existing cards (max 0)"),
        "{error}"
    );
    assert!(!options.out.exists() && !options.cache.exists());
    options.allow_large = true;
    assert_eq!(
        run_with_trust(options, &[]).unwrap(),
        json!({
            "changed":true,"sequence":1,"new_cards":0,"new_hashes":1,"excluded":0
        })
    );
}

#[test]
fn backup_signing_key_can_continue_the_sequence_of_a_trusted_key() {
    let mut f = Fixture::new();
    let first_key = Ed25519KeyPair::from_pkcs8(&fs::read(&f.options.key).unwrap()).unwrap();
    let first_public = first_key.public_key().as_ref().try_into().unwrap();
    let mut previous = sources::read_json(&f.options.base).unwrap();
    previous["sequence"] = json!(5);
    previous["created"] = json!("2026-12-09T00:00:00Z");
    let previous = sign(&first_key, &serde_json::to_vec(&previous).unwrap());
    fs::write(&f.options.out, &previous).unwrap();
    f.options.initial = false;
    let backup_key_dir = f.root.join("backup");
    crate::keygen(&backup_key_dir).unwrap();
    f.options.key = backup_key_dir.join("ed25519.pk8");

    assert!(run_with_trust(&f.options, &[]).is_err());
    let error = run_with_trust(&f.options, &[first_public]).unwrap_err();
    assert!(error.contains("not trusted by the app"), "{error}");
    assert_eq!(fs::read(&f.options.out).unwrap(), previous);
    assert!(!f.options.cache.exists());

    let backup_public = Ed25519KeyPair::from_pkcs8(&fs::read(&f.options.key).unwrap()).unwrap();
    let trust = [
        first_public,
        backup_public.public_key().as_ref().try_into().unwrap(),
    ];
    assert_eq!(run_with_trust(&f.options, &trust).unwrap()["sequence"], 6);
}

#[test]
fn sample_uses_only_japanese_images_when_english_images_are_supplied() {
    let mut f = Fixture::new();
    let english = f.root.join("english");
    fs::create_dir(&english).unwrap();
    // This English variant belongs to an existing card, but its hash differs
    // from the Japanese image that supplied the baseline.
    fs::copy(
        f.options.images.join("two_alt1.png"),
        english.join("1_alt1.png"),
    )
    .unwrap();
    let cards = f.root.join("cards-en.json");
    write_json(&cards, &json!([{"id":"1"}]));
    f.options.english = Some((cards, english));
    let images = sources::collect(&f.options).unwrap();
    assert!(
        images
            .iter()
            .any(|source| source.english && source.cid == "1")
    );
    let baseline = sources::read_json(&f.options.base).unwrap();
    assert_ne!(f.old, f.new);
    assert!(sample(&images, baseline["hashes"].as_object().unwrap()).is_ok());
}

#[test]
fn initial_flag_must_match_whether_the_output_exists() {
    let mut f = Fixture::new();
    f.options.initial = false;
    let error = run_with_trust(&f.options, &[]).unwrap_err();
    assert!(error.contains("--initial is required"), "{error}");
    assert!(!f.options.out.exists() && !f.options.cache.exists());

    f.options.initial = true;
    assert_eq!(run_with_trust(&f.options, &[]).unwrap()["sequence"], 1);
    let output = fs::read(&f.options.out).unwrap();
    let cache = fs::read(&f.options.cache).unwrap();
    let error = run_with_trust(&f.options, &[]).unwrap_err();
    assert!(error.contains("omit --initial"), "{error}");
    assert_eq!(fs::read(&f.options.out).unwrap(), output);
    assert_eq!(fs::read(&f.options.cache).unwrap(), cache);
}
