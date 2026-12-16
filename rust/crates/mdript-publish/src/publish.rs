use crate::{
    Options,
    sources::{self, Source},
};
use chrono::{SecondsFormat, Utc};
use mdript_core::{
    catalog::{SPECIAL_CIDS, merge_hashes},
    signed_hashes::{self, HEADER, hex},
};
use ring::{
    digest::{SHA256, digest},
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Map, Value, json};
use std::{fs, io::ErrorKind, path::Path};

const EN_MIN_DISTANCE: u32 = 12;
const EN_MIN_OTHER_DISTANCE: u32 = 20;

type Hashes = Map<String, Value>;

fn art_bits(hash: &str) -> u128 {
    u128::from_str_radix(&hash[..32], 16).expect("validated hash")
}

fn other_card(a: &str, b: &str) -> bool {
    a != b && !(SPECIAL_CIDS.contains(&a) && SPECIAL_CIDS.contains(&b))
}

fn list<'a>(hashes: &'a Hashes, cid: &str) -> impl Iterator<Item = &'a str> {
    hashes
        .get(cid)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn sample(source_images: &[Source], baseline: &Hashes) -> Result<(), String> {
    let mut eligible: Vec<_> = source_images
        .iter()
        .filter(|source| !source.english && baseline.contains_key(&source.cid))
        .map(|source| {
            let id = format!(
                "{}:{}",
                source.cid,
                source.path.file_name().unwrap().to_string_lossy()
            );
            (digest(&SHA256, id.as_bytes()), source)
        })
        .collect();
    eligible.sort_by(|(a, _), (b, _)| a.as_ref().cmp(b.as_ref()));
    let mut count = 0;
    let mut matched = 0;
    for (_, source) in eligible.into_iter().take(200) {
        count += 1;
        match source.hash() {
            Ok(hash)
                if list(baseline, &source.cid)
                    .any(|expected| expected == source.for_card(&hash)) =>
            {
                matched += 1
            }
            Ok(_) => println!("Sample mismatch: {}", source.label()),
            Err(error) => println!("Sample mismatch: {error}"),
        }
    }
    println!("Sample matches: {matched}/{count}");
    if count == 0 || matched * 100 < count * 95 {
        return Err("At least 95% of the sample must exactly match existing hashes".into());
    }
    Ok(())
}

struct Candidate<'a> {
    source: &'a Source,
    hash: &'a str,
    bits: u128,
}

fn additions(baseline: &Hashes, sources: &[Source], hashes: &[String]) -> (Hashes, usize) {
    let existing: Vec<_> = baseline
        .iter()
        .flat_map(|(cid, hashes)| {
            hashes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|hash| (cid.as_str(), art_bits(hash)))
        })
        .collect();
    let mut candidates = Vec::new();
    for (source, hash) in sources.iter().zip(hashes) {
        let hash = source.for_card(hash);
        let bits = art_bits(hash);
        if list(baseline, &source.cid).any(|old| {
            old == hash || (source.english && (art_bits(old) ^ bits).count_ones() < EN_MIN_DISTANCE)
        }) {
            continue;
        }
        candidates.push(Candidate { source, hash, bits });
    }
    let mut excluded = vec![false; candidates.len()];
    for (i, candidate) in candidates.iter().enumerate() {
        if let Some((cid, bits)) = existing.iter().find(|(cid, bits)| {
            other_card(&candidate.source.cid, cid)
                && (candidate.bits ^ bits).count_ones() < EN_MIN_OTHER_DISTANCE
        }) {
            println!(
                "Excluded {}: distance {} to existing card {cid}",
                candidate.source.label(),
                (candidate.bits ^ bits).count_ones()
            );
            excluded[i] = true;
        }
        for (j, other) in candidates[..i].iter().enumerate() {
            if other_card(&candidate.source.cid, &other.source.cid)
                && (candidate.bits ^ other.bits).count_ones() < EN_MIN_OTHER_DISTANCE
            {
                if !excluded[i] || !excluded[j] {
                    println!(
                        "Excluded {} and {}: distance {} between candidates",
                        candidate.source.label(),
                        other.source.label(),
                        (candidate.bits ^ other.bits).count_ones(),
                    );
                }
                excluded[i] = true;
                excluded[j] = true;
            }
        }
    }

    let excluded_count = excluded.iter().filter(|&&excluded| excluded).count();
    let mut added = Hashes::new();
    for (candidate, excluded) in candidates.into_iter().zip(excluded) {
        if excluded {
            continue;
        }
        let Candidate { source, hash, bits } = candidate;
        if list(&added, &source.cid).any(|old| {
            old == hash || (source.english && (art_bits(old) ^ bits).count_ones() < EN_MIN_DISTANCE)
        }) {
            continue;
        }
        added
            .entry(source.cid.clone())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .push(json!(hash));
    }
    (added, excluded_count)
}

fn sign(key: &Ed25519KeyPair, payload: &[u8]) -> Vec<u8> {
    let mut message = format!("{HEADER}\n").into_bytes();
    message.extend_from_slice(payload);
    let mut file = format!("{HEADER}\n{}\n", hex(key.sign(&message).as_ref())).into_bytes();
    file.extend_from_slice(payload);
    file
}

fn check_paths(options: &Options) -> Result<(), String> {
    let identity = |path: &Path| {
        path.canonicalize()
            .or_else(|_| std::path::absolute(path))
            .map(|path| {
                if cfg!(windows) {
                    path.to_string_lossy()
                        .trim_start_matches(r"\\?\")
                        .to_lowercase()
                } else {
                    path.to_string_lossy().into_owned()
                }
            })
            .map_err(|e| e.to_string())
    };
    let out = identity(&options.out)?;
    let cache = identity(&options.cache)?;
    let mut inputs = vec![
        &options.cards,
        &options.history,
        &options.base,
        &options.key,
    ];
    if let Some((cards, _)) = &options.english {
        inputs.push(cards);
    }
    if out == cache {
        return Err("--out and --cache must be different files".into());
    }
    for input in inputs {
        let input = identity(input)?;
        if out == input || cache == input {
            return Err("--out and --cache must be different from input files".into());
        }
    }
    Ok(())
}

fn create_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    Ok(())
}

pub fn run(options: &Options) -> Result<Value, String> {
    run_with_trust(options, &signed_hashes::trusted_keys()?)
}

fn run_with_trust(options: &Options, trust: &[[u8; 32]]) -> Result<Value, String> {
    check_paths(options)?;
    let key = fs::read(&options.key).map_err(|e| format!("{}: {e}", options.key.display()))?;
    let key =
        Ed25519KeyPair::from_pkcs8(&key).map_err(|e| format!("Invalid Ed25519 PKCS#8: {e}"))?;
    let keys: [[u8; 32]; 1] = [key
        .public_key()
        .as_ref()
        .try_into()
        .expect("Ed25519 public key")];
    let previous_keys = if trust.is_empty() {
        keys.as_slice()
    } else if trust.contains(&keys[0]) {
        trust
    } else {
        return Err("The signing key is not trusted by the app".into());
    };
    let read_output = || {
        signed_hashes::read_file(&options.out, previous_keys)
            .map_err(|e| format!("{}: {e}", options.out.display()))
    };
    let previous = || {
        if options.initial {
            return match fs::symlink_metadata(&options.out) {
                Ok(_) => Err(format!(
                    "{} already exists; omit --initial",
                    options.out.display()
                )),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("{}: {error}", options.out.display())),
            };
        }
        read_output()?.map(Some).ok_or_else(|| {
            format!(
                "{} is missing; --initial is required for the first publication",
                options.out.display()
            )
        })
    };
    let saved = previous()?;
    let sequence = saved.as_ref().map_or(0, |db| db.sequence);

    let base = sources::read_json(&options.base)?;
    let mut baseline = base["hashes"]
        .as_object()
        .ok_or("Missing base hashes")?
        .clone();
    signed_hashes::validate_hashes(&base["meta"], &baseline).map_err(|e| e.to_string())?;
    if let Some(saved) = &saved {
        merge_hashes(&mut baseline, &saved.hashes);
    }

    let images = sources::collect(options)?;
    sample(&images, &baseline)?;
    let (hashes, cache) = sources::hash_all(&images, &options.cache)?;
    let (added, excluded) = additions(&baseline, &images, &hashes);
    let new_cards = added
        .keys()
        .filter(|cid| !baseline.contains_key(*cid))
        .count();
    let count = |hashes: &Value| hashes.as_array().map_or(0, Vec::len);
    let new_hashes: usize = added.values().map(count).sum();
    let existing: usize = added
        .iter()
        .filter(|(cid, _)| baseline.contains_key(*cid))
        .map(|(_, hashes)| count(hashes))
        .sum();
    if !options.allow_large
        && (new_cards > options.max_new_cards || existing > options.max_new_hashes_existing)
    {
        return Err(format!(
            "Addition limit exceeded: {new_cards} new cards (max {}), {existing} hashes on existing cards (max {})",
            options.max_new_cards, options.max_new_hashes_existing
        ));
    }

    let summary = |changed, sequence| {
        json!({
            "changed": changed, "sequence": sequence, "new_cards": new_cards,
            "new_hashes": new_hashes, "excluded": excluded
        })
    };
    if new_hashes == 0 {
        return Ok(summary(false, sequence));
    }

    merge_hashes(&mut baseline, &added);
    let mut meta = signed_hashes::generation_meta();
    meta["cards"] = json!(baseline.len());
    meta["images"] = json!(baseline.values().map(count).sum::<usize>());
    let next = sequence.checked_add(1).ok_or("Sequence exhausted")?;
    let payload = serde_json::to_vec(&json!({
        "sequence": next,
        "created": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "meta": meta,
        "hashes": baseline,
    }))
    .map_err(|e| e.to_string())?;
    let bytes = sign(&key, &payload);
    signed_hashes::verify(&bytes, &keys).map_err(|e| e.to_string())?;
    if options.dry_run {
        println!("Dry run: would publish sequence {next}");
        return Ok(summary(false, sequence));
    }

    create_parent(&options.out)?;
    signed_hashes::atomic_replace(&options.out, &bytes, || {
        let current = previous()?;
        if current.as_ref().map(|db| (&db.sequence, &db.hashes))
            != saved.as_ref().map(|db| (&db.sequence, &db.hashes))
        {
            return Err("Output changed during the run. Retry with the latest output.".into());
        }
        Ok(true)
    })?;
    let verified = read_output()?.ok_or("Output disappeared after writing")?;
    if verified.sequence != next || verified.hashes != baseline {
        return Err("Output changed after writing".into());
    }

    // A cache write failure cannot invalidate the signed database already written.
    let cache_result = create_parent(&options.cache).and_then(|()| {
        let bytes = serde_json::to_vec(&cache).map_err(|e| e.to_string())?;
        signed_hashes::atomic_replace(&options.cache, &bytes, || Ok(true))
    });
    if let Err(error) = cache_result {
        eprintln!("Could not update the cache: {error}");
    }
    Ok(summary(true, next))
}

#[cfg(test)]
mod tests;
