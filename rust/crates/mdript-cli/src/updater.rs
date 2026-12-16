use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    ffi::OsString,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const HOST: &str = "www.db.yugioh-card.com";
pub(crate) const BASE: &str = "https://www.db.yugioh-card.com/yugiohdb/";
const SEARCH: &str = "https://www.db.yugioh-card.com/yugiohdb/card_search.action";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_RESPONSE: u64 = 32 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_millis(400);
const PAGE_SIZE: usize = 2000;
/// 取得に失敗したときに添える案内。公式サイトの作りが変わると古い版は取得できなくなるため、最新版の確認を促す。
pub const UPDATE_HINT: &str = "時間をおいても直らない場合は、公式サイトの作りが変わった可能性があります。最新版の開闢が出ていないか、ダウンロードページを確認してください。";
/// 画面は、エラーや結果にこの文が含まれるとき「ダウンロードページを開く」ボタンを出す。
pub const LATEST_HINT: &str = "最新版の開闢が出ていないか、ダウンロードページを確認してください。";
static CANCELLED: AtomicBool = AtomicBool::new(false);
static CANCEL_HANDLER: OnceLock<Result<(), String>> = OnceLock::new();

pub(crate) fn install_cancel_handler() -> Result<(), String> {
    CANCEL_HANDLER
        .get_or_init(|| {
            ctrlc::set_handler(|| CANCELLED.store(true, Ordering::SeqCst))
                .map_err(|error| error.to_string())
        })
        .clone()
}

type ProgressSink = Box<dyn Fn(&str) + Send>;
static PROGRESS: std::sync::Mutex<Option<ProgressSink>> = std::sync::Mutex::new(None);

/// 更新処理の進捗表示先を差し替える（画面から呼ぶ。None で表示しない）。
pub fn set_progress(sink: Option<ProgressSink>) {
    *PROGRESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = sink;
}

pub(crate) fn report(message: &str) {
    if let Some(sink) = PROGRESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        sink(message);
    }
}

/// 画面の「中止」から更新を止める。
pub fn request_cancel() {
    CANCELLED.store(true, Ordering::SeqCst);
}

/// 次の更新を始める前に中止の状態を戻す。
pub fn reset_cancel() {
    CANCELLED.store(false, Ordering::SeqCst);
}

pub(crate) fn check_cancelled() -> Result<(), String> {
    if CANCELLED.load(Ordering::SeqCst) {
        Err("更新を中断しました".into())
    } else {
        Ok(())
    }
}

fn pattern(source: &'static str) -> &'static Regex {
    static ROW: OnceLock<Regex> = OnceLock::new();
    static CID: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    static RUBY: OnceLock<Regex> = OnceLock::new();
    match source {
        "row" => ROW.get_or_init(|| Regex::new("class=\"t_row").unwrap()),
        "cid" => CID.get_or_init(|| Regex::new("class=\"cid\"\\s+value=\"(\\d+)\"").unwrap()),
        "name" => {
            NAME.get_or_init(|| Regex::new("(?s)<span class=\"card_name\">(.*?)</span>").unwrap())
        }
        "ruby" => {
            RUBY.get_or_init(|| Regex::new("(?s)<span class=\"card_ruby\">(.*?)</span>").unwrap())
        }
        _ => unreachable!(),
    }
}

pub(crate) fn clean(value: &str) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    html_escape::decode_html_entities(&collapsed)
        .trim()
        .to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NameRow {
    pub(crate) id: String,
    name: String,
    ruby: String,
}

pub(crate) fn parse_rows(html: &str) -> Vec<NameRow> {
    pattern("row")
        .split(html)
        .skip(1)
        .filter_map(|block| {
            let id = pattern("cid").captures(block)?.get(1)?.as_str().to_owned();
            let name = clean(pattern("name").captures(block)?.get(1)?.as_str());
            let ruby = pattern("ruby")
                .captures(block)
                .and_then(|match_| match_.get(1))
                .map_or_else(String::new, |match_| clean(match_.as_str()));
            Some(NameRow { id, name, ruby })
        })
        .collect()
}

pub(crate) fn allowed_url_for(value: &str, authority: &str) -> Result<(), String> {
    let uri: ureq::http::Uri = value.parse().map_err(|_| "invalid URL")?;
    if uri.scheme_str() != Some("https")
        || uri.host().is_none()
        || uri.authority().is_none_or(|a| a.as_str() != authority)
        || authority.contains('@')
    {
        return Err("指定した接続先の HTTPS URL が必要です".into());
    }
    Ok(())
}

pub(crate) fn redirect_url_for(
    current: &str,
    location: &str,
    authority: &str,
) -> Result<String, String> {
    let value = if location.starts_with("https://") {
        location.to_owned()
    } else if location.starts_with('/') && !location.starts_with("//") {
        format!("https://{authority}{location}")
    } else if !location.contains(':') && !location.starts_with('/') {
        let prefix = current.split('?').next().unwrap_or(current);
        let path_start = "https://".len() + authority.len();
        let prefix = prefix
            .rfind('/')
            .filter(|&i| i >= path_start)
            .map_or(&prefix[..path_start], |i| &prefix[..i]);
        format!("{prefix}/{location}")
    } else {
        return Err("想定外のリダイレクト先です".into());
    };
    allowed_url_for(&value, authority)?;
    Ok(value)
}

pub(crate) trait Fetch {
    fn get(&mut self, url: &str, referer: Option<&str>) -> Result<Vec<u8>, String>;
}

pub(crate) struct HttpClient {
    agent: ureq::Agent,
    last_request: Option<Instant>,
}

impl HttpClient {
    pub(crate) fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            last_request: None,
        }
    }

    fn one(&mut self, url: &str, referer: Option<&str>) -> Result<Vec<u8>, String> {
        let mut current = url.to_owned();
        for _ in 0..=10 {
            check_cancelled()?;
            allowed_url_for(&current, HOST)?;
            if let Some(last) = self.last_request {
                let remaining = INTERVAL.saturating_sub(last.elapsed());
                if !remaining.is_zero() {
                    thread::sleep(remaining);
                }
            }
            self.last_request = Some(Instant::now());
            let mut request = self
                .agent
                .get(&current)
                .header("User-Agent", UA)
                .header("Accept-Language", "ja,en;q=0.8")
                .header("Accept-Encoding", "gzip");
            if let Some(referer) = referer {
                request = request.header("Referer", referer);
            }
            let mut response = request.call().map_err(|e| e.to_string())?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or("redirect without Location")?;
                current = redirect_url_for(&current, location, HOST)?;
                continue;
            }
            let mut bytes = Vec::new();
            response
                .body_mut()
                .as_reader()
                .take(MAX_RESPONSE + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 > MAX_RESPONSE {
                return Err("応答が大きすぎます".into());
            }
            check_cancelled()?;
            return Ok(bytes);
        }
        Err("リダイレクト回数が多すぎます".into())
    }
}

impl Fetch for HttpClient {
    fn get(&mut self, url: &str, referer: Option<&str>) -> Result<Vec<u8>, String> {
        let mut last = String::new();
        for attempt in 0..3 {
            check_cancelled()?;
            match self.one(url, referer) {
                Ok(bytes) => return Ok(bytes),
                Err(error) => last = error,
            }
            if attempt < 2 {
                thread::sleep(Duration::from_millis(1500 * (attempt + 1)));
            }
        }
        Err(last)
    }
}

fn fetch_name_list(fetch: &mut impl Fetch, locale: &str) -> Result<Vec<NameRow>, String> {
    let label = if locale == "en" {
        "英語版のカード名を確認中"
    } else {
        "カード名を取得中"
    };
    let mut all = Vec::new();
    for page in 1..=60 {
        let url = format!(
            "{SEARCH}?ope=1&sess=1&rp={PAGE_SIZE}&page={page}&sort=1&keyword=&stype=1&othercon=2&request_locale={locale}"
        );
        let raw = fetch.get(&url, None)?;
        let html = String::from_utf8_lossy(&raw);
        let rows = parse_rows(&html);
        // 行はあるのに半分以上読み取れないときは、ページの作りが変わったとみなして止める
        // （一部だけ読めた一覧でカード名を置き換えないため）
        let blocks = pattern("row").split(&html).count().saturating_sub(1);
        if blocks > 0 && rows.len() * 2 < blocks {
            return Err(format!(
                "カード名の一覧を読み取れませんでした（{blocks} 行中 {} 行）。公式サイトの作りが変わった可能性があります。{LATEST_HINT}",
                rows.len()
            ));
        }
        let count = rows.len();
        all.extend(rows);
        report(&format!("{label}... {} 件", all.len()));
        if count < PAGE_SIZE {
            break;
        }
    }
    Ok(all)
}

fn fetch_card_names(fetch: &mut impl Fetch) -> Result<Map<String, Value>, String> {
    let ja = fetch_name_list(fetch, "ja")?;
    if ja.is_empty() {
        return Err(format!(
            "カード名を1件も取得できませんでした。公式データベースがメンテナンス中の可能性があります。{UPDATE_HINT}"
        ));
    }
    let mut cards = Map::new();
    for row in ja {
        cards.insert(row.id, json!({"n":row.name,"r":row.ruby}));
    }
    let en = fetch_name_list(fetch, "en").map_err(|error| {
        format!("英語名を取得できませんでした。カード名は更新していません: {error}")
    })?;
    if en.is_empty() || en.iter().all(|row| row.name.is_empty()) {
        return Err("英語名を1件も取得できませんでした。カード名は更新していません。時間をおいて再取得してください。".into());
    }
    for row in en {
        if let Some(card) = cards.get_mut(&row.id) {
            if !row.name.is_empty() {
                card["e"] = json!(row.name);
            }
        } else {
            cards.insert(row.id, json!({"n":row.name,"r":"","l":"en"}));
        }
    }
    Ok(cards)
}

fn save_names(user_dir: &Path, cards: &Map<String, Value>, fetched: &str) -> Result<(), String> {
    fs::create_dir_all(user_dir).map_err(|e| e.to_string())?;
    let path = user_dir.join("card_names.json");
    let temporary = user_dir.join("card_names.json.tmp");
    let data = json!({"meta":{"format":1,"fetched":fetched,"count":cards.len()},"cards":cards});
    fs::write(
        &temporary,
        serde_json::to_vec(&data).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if let Err(error) = check_cancelled() {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    fs::rename(temporary, path).map_err(|e| e.to_string())
}

/// 公式DBからカード名を取得し、user_dir の card_names.json を置き換える。保存した件数を返す。
pub fn update_names(user_dir: &Path) -> Result<usize, String> {
    let user_dir = crate::paths::validate_user_data(user_dir)?;
    let cards = fetch_card_names(&mut HttpClient::new())?;
    check_cancelled()?;
    let fetched = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    save_names(&user_dir, &cards, &fetched)?;
    Ok(cards.len())
}

pub fn run_names(args: Vec<OsString>) -> Result<(), String> {
    if args.len() == 1 && args[0] == "--help" {
        println!("mdript-cli update-names --user-data ABS_DIR");
        return Ok(());
    }
    if args.len() != 2 || args[0] != "--user-data" {
        return Err("usage: mdript-cli update-names --user-data ABS_DIR".into());
    }
    install_cancel_handler()?;
    let count = update_names(&PathBuf::from(&args[1]))?;
    println!(
        "{}",
        json!({"message":format!("カード名 {count} 件を保存しました"),"count":count})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fixture(HashMap<String, Vec<u8>>);
    impl Fetch for Fixture {
        fn get(&mut self, url: &str, _: Option<&str>) -> Result<Vec<u8>, String> {
            let locale = if url.contains("request_locale=en") {
                "en"
            } else {
                "ja"
            };
            self.0.get(locale).cloned().ok_or("fixture missing".into())
        }
    }

    #[test]
    fn names_merge_japanese_english_and_english_only() {
        let mut fixture = Fixture(HashMap::from([
            (
                "ja".into(),
                include_bytes!("../tests/fixtures/names-ja.html").to_vec(),
            ),
            (
                "en".into(),
                include_bytes!("../tests/fixtures/names-en.html").to_vec(),
            ),
        ]));
        let cards = fetch_card_names(&mut fixture).unwrap();
        assert_eq!(cards.len(), 3);
        assert_eq!(
            cards["5224"],
            json!({"n":"ウィジャ盤","r":"","e":"Destiny Board"})
        );
        assert_eq!(
            cards["5271"],
            json!({"n":"死のメッセージ「E」","r":"シノメッセージ","e":"Spirit Message E"})
        );
        assert_eq!(cards["99999"], json!({"n":"English only","r":"","l":"en"}));
    }

    #[test]
    fn english_fetch_failure_or_empty_response_is_not_a_successful_update() {
        for english in [None, Some(Vec::new())] {
            let mut pages = HashMap::from([(
                "ja".into(),
                include_bytes!("../tests/fixtures/names-ja.html").to_vec(),
            )]);
            if let Some(bytes) = english {
                pages.insert("en".into(), bytes);
            }
            let error = fetch_card_names(&mut Fixture(pages)).unwrap_err();
            assert!(error.contains("英語名"));
            assert!(error.contains("更新していません"));
        }
    }

    fn names_error(japanese: &str) -> String {
        let pages = HashMap::from([
            ("ja".into(), japanese.as_bytes().to_vec()),
            (
                "en".into(),
                include_bytes!("../tests/fixtures/names-en.html").to_vec(),
            ),
        ]);
        fetch_card_names(&mut Fixture(pages)).unwrap_err()
    }

    #[test]
    fn empty_page_asks_to_check_for_a_newer_version() {
        let error = names_error("<html>maintenance</html>");
        assert!(error.contains("メンテナンス"));
        assert!(error.contains(LATEST_HINT));
    }

    #[test]
    fn update_hint_contains_the_marker_the_screen_looks_for() {
        assert!(UPDATE_HINT.contains(LATEST_HINT));
    }

    #[test]
    fn changed_row_markup_is_reported_instead_of_replacing_names() {
        // 行はあるが card_name の class が無い（サイトの作りが変わった想定）
        let changed = r#"<div class="t_row"><input class="cid" value="1"><span class="name">A</span></div>
<div class="t_row"><input class="cid" value="2"><span class="name">B</span></div>"#;
        let error = names_error(changed);
        assert!(error.contains("2 行中 0 行"));
        assert!(error.contains("作りが変わった"));
        assert!(error.contains(LATEST_HINT));
        // 半分だけ読めた一覧も受け付けない
        let half = r#"<div class="t_row"><input class="cid" value="1"><span class="card_name">A</span></div>
<div class="t_row"><input class="cid" value="2"><span class="name">B</span></div>
<div class="t_row"><input class="cid" value="3"><span class="name">C</span></div>"#;
        assert!(names_error(half).contains("3 行中 1 行"));
    }

    #[test]
    fn redirect_host_and_scheme_are_rejected() {
        let base = format!("{BASE}card_search.action");
        assert!(redirect_url_for(&base, "https://evil.example/path", HOST).is_err());
        assert!(redirect_url_for(&base, "http://www.db.yugioh-card.com/path", HOST).is_err());
        assert!(redirect_url_for(&base, "//evil.example/path", HOST).is_err());
        assert!(redirect_url_for(&base, "/yugiohdb/card_search.action", HOST).is_ok());
    }

    #[test]
    fn names_are_atomically_replaced_with_python_format() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../local-results")
            .join(format!("names-save-{}", std::process::id()));
        let user_dir = root.join("isolated-user-data");
        let mut fixture = Fixture(HashMap::from([
            (
                "ja".into(),
                include_bytes!("../tests/fixtures/names-ja.html").to_vec(),
            ),
            (
                "en".into(),
                include_bytes!("../tests/fixtures/names-en.html").to_vec(),
            ),
        ]));
        let cards = fetch_card_names(&mut fixture).unwrap();
        save_names(&user_dir, &cards, "2026-10-22 12:34").unwrap();
        save_names(&user_dir, &cards, "2026-10-22 12:35").unwrap();
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(user_dir.join("card_names.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved["meta"],
            json!({"format":1,"fetched":"2026-10-22 12:35","count":3})
        );
        assert_eq!(saved["cards"], Value::Object(cards));
        let summary = crate::learn::data_summary(&user_dir);
        assert_eq!(summary["names"], 3);
        assert_eq!(summary["english_names"], 3);
        assert!(!user_dir.join("card_names.json.tmp").exists());
    }
}
