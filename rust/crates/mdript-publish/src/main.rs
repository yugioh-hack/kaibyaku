mod publish;
mod sources;

use mdript_core::signed_hashes::hex;
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

const HELP: &str = "\
mdript-publish keygen --out DIR
mdript-publish publish --cards JSON --images DIR --history JSON
    [--cards-en JSON --images-en DIR] --base JSON --out FILE --key PKCS8
    --cache JSON [--max-new-cards 300] [--max-new-hashes-existing 200]
    [--initial] [--allow-large] [--dry-run]";

struct Options {
    cards: PathBuf,
    images: PathBuf,
    history: PathBuf,
    english: Option<(PathBuf, PathBuf)>,
    base: PathBuf,
    out: PathBuf,
    key: PathBuf,
    cache: PathBuf,
    max_new_cards: usize,
    max_new_hashes_existing: usize,
    initial: bool,
    allow_large: bool,
    dry_run: bool,
}

impl Options {
    fn parse(args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut args = args;
        let mut values = HashMap::new();
        let mut flags = HashSet::new();
        while let Some(name) = args.next() {
            let name = name.into_string().map_err(|_| "invalid option")?;
            match name.as_str() {
                "--initial" | "--allow-large" | "--dry-run" if flags.insert(name.clone()) => {}
                "--cards"
                | "--images"
                | "--history"
                | "--cards-en"
                | "--images-en"
                | "--base"
                | "--out"
                | "--key"
                | "--cache"
                | "--max-new-cards"
                | "--max-new-hashes-existing"
                    if !values.contains_key(&name) =>
                {
                    let value = args
                        .next()
                        .filter(|v| !v.to_string_lossy().starts_with("--"))
                        .ok_or_else(|| format!("{name} requires a value"))?;
                    values.insert(name, value);
                }
                _ => return Err(format!("Unknown or repeated option: {name}")),
            }
        }
        let english = match (values.remove("--cards-en"), values.remove("--images-en")) {
            (Some(cards), Some(images)) => Some((cards.into(), images.into())),
            (None, None) => None,
            _ => return Err("--cards-en and --images-en must be used together".into()),
        };
        let number = |name, default| -> Result<usize, String> {
            values.get(name).map_or(Ok(default), |value| {
                value
                    .to_str()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| format!("{name} requires a nonnegative integer"))
            })
        };
        let max_new_cards = number("--max-new-cards", 300)?;
        let max_new_hashes_existing = number("--max-new-hashes-existing", 200)?;
        let mut path = |name| {
            values
                .remove(name)
                .map(PathBuf::from)
                .ok_or_else(|| format!("Missing option: {name}"))
        };
        Ok(Self {
            cards: path("--cards")?,
            images: path("--images")?,
            history: path("--history")?,
            english,
            base: path("--base")?,
            out: path("--out")?,
            key: path("--key")?,
            cache: path("--cache")?,
            max_new_cards,
            max_new_hashes_existing,
            initial: flags.contains("--initial"),
            allow_large: flags.contains("--allow-large"),
            dry_run: flags.contains("--dry-run"),
        })
    }
}

fn keygen(out: &Path) -> Result<String, String> {
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| "Could not generate an Ed25519 key")?;
    let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|e| e.to_string())?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let path = out.join("ed25519.pk8");
    let mut file = options
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(error) = file
        .write_all(pkcs8.as_ref())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(error.to_string());
    }
    Ok(hex(key.public_key().as_ref()))
}

fn run(args: Vec<OsString>) -> Result<(), String> {
    match args.as_slice() {
        [] => println!("{HELP}"),
        [help] | [_, help] if help == "--help" || help == "-h" => println!("{HELP}"),
        [command, option, directory] if command == "keygen" && option == "--out" => {
            println!("{}", keygen(Path::new(directory))?);
        }
        [command, ..] if command == "publish" => {
            let options = Options::parse(args.into_iter().skip(1))?;
            println!("{}", publish::run(&options)?);
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
