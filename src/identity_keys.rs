//! Hyperfold: the keys that prove a `steam:` identity.
//!
//! A page's Steam identity is `steam:<16 hex digits>:<input>`, the digits being a hash of the
//! account name: whoever knows the name can compute it. Each browser therefore draws a secret key
//! and gives it with `Identify`. The first key seen for an account is linked to it; from then on
//! only a linked key plays that account's rated matches. Another device of the same player is
//! linked with a code asked for on a device already linked.
//!
//! Only the SHA-256 of a key is kept, in memory and in `identity-keys.json` (next to the ratings).
//! A key or a code is never written to a log.
//!
//! Other ids are not concerned: `hf:NAME#secret` carries its own secret, `local:` is drawn by the
//! device, and `steam:<SteamID64>` comes from desktop TF.EX, which has no key to give.

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{extract::State, http::StatusCode, Json};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::state::{codes::CODE_CHARSET, AppState};

pub const IDENTITY_KEYS_FILE: &str = "identity-keys.json";
/// Hex digits of a key: 128 bits at least.
const KEY_LEN: std::ops::RangeInclusive<usize> = 32..=64;
const ACCOUNT_HASH_LEN: usize = 16;
/// Devices linked to one account; one more takes the place of the one unused for the longest.
pub const MAX_KEYS: usize = 8;
pub const LINK_CODE_LEN: usize = 8;
pub const LINK_CODE_LASTS: Duration = Duration::from_secs(600);
/// Wrong codes typed for an account before its code is cancelled.
pub const LINK_CODE_TRIES: u8 = 5;

/// A key or a code received from a page: it cannot be printed, even with the message holding it.
#[derive(Clone, Deserialize)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// What is kept of a key; None when it is not one.
    fn key_digest(&self) -> Option<String> {
        let is_key = KEY_LEN.contains(&self.0.len())
            && self.0.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));

        is_key.then(|| {
            Sha256::digest(self.0.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        })
    }
}

/// `steam:<16 hex>` of a page's Steam identity, whatever its input: one key holds the three rows.
pub fn page_steam_account(player_id: &str) -> Option<&str> {
    let hash = player_id.strip_prefix("steam:")?.split(':').next()?;
    let is_hash = hash.len() == ACCOUNT_HASH_LEN
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));

    is_hash.then(|| &player_id[.."steam:".len() + ACCOUNT_HASH_LEN])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unrated {
    /// The account is linked to a key and this client gave none (a page up to 0.31.0).
    NoKey,
    /// Not one of the account's keys.
    OtherKey,
    /// The saved keys cannot be read: nobody can be told apart.
    KeysUnreadable,
}

impl Unrated {
    /// Shown in the game (TF.EX's one line notification).
    pub fn notice(self) -> &'static str {
        match self {
            Self::NoKey => "Not rated: reload the page",
            Self::OtherKey => "Not rated: link this device in Settings",
            Self::KeysUnreadable => "Not rated for now",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Rated,
    /// Rated, and the account has just been linked to its first key.
    Linked,
    /// `seat_id` tells this client from the account's owner; it takes a seat back, never a rating.
    Unrated { why: Unrated, seat_id: String },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KeysFile {
    /// Account → digests of its keys, the last used at the end.
    accounts: HashMap<String, Vec<String>>,
}

#[derive(Debug)]
struct LinkCode {
    code: String,
    since: Instant,
    wrong: u8,
}

#[derive(Debug, Default)]
struct Keys {
    file: KeysFile,
    codes: HashMap<String, LinkCode>,
}

#[derive(Debug)]
pub struct IdentityKeys {
    /// None: the file exists and cannot be read.
    keys: Option<Mutex<Keys>>,
    path: Option<PathBuf>,
    /// Every Steam identity is believed: a server whose players all sign in with the same test account.
    off: bool,
}

impl IdentityKeys {
    pub fn in_memory() -> Self {
        Self {
            keys: Some(Mutex::default()),
            path: None,
            off: false,
        }
    }

    /// `dir/identity-keys.json`. A file that cannot be read is left as it is and no page Steam
    /// account is rated: starting again from nothing would give each account to the first comer.
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(IDENTITY_KEYS_FILE);
        let read = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<KeysFile>(&text).map_err(|err| err.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(KeysFile::default()),
            Err(err) => Err(err.to_string()),
        };

        match read {
            Ok(file) => {
                info!("Identity keys in {} ({} accounts)", path.display(), file.accounts.len());
                Self {
                    keys: Some(Mutex::new(Keys { file, codes: HashMap::new() })),
                    path: Some(path),
                    off: false,
                }
            }
            Err(err) => {
                error!("Identity keys in {} unreadable ({}): Steam accounts are NOT rated", path.display(), err);
                Self { keys: None, path: None, off: false }
            }
        }
    }

    pub fn turned_off() -> Self {
        Self { keys: None, path: None, off: true }
    }

    /// Next to the ratings (`RATINGS_DIR`), or off (`IDENTITY_KEYS=off`).
    pub fn from_env() -> Self {
        if std::env::var("IDENTITY_KEYS").is_ok_and(|v| v == "off") {
            warn!("IDENTITY_KEYS=off: Steam identities are believed without a key");
            return Self::turned_off();
        }
        let dir = std::env::var("RATINGS_DIR")
            .unwrap_or_else(|_| crate::quickplay_ranking::DEFAULT_RATINGS_DIR.to_string());
        Self::open(Path::new(&dir))
    }

    fn save_or_warn(&self, file: &KeysFile) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("json.tmp");
        let saved = serde_json::to_string(file)
            .map_err(std::io::Error::other)
            .and_then(|text| std::fs::write(&tmp, text))
            .and_then(|_| std::fs::rename(&tmp, path));

        if let Err(err) = saved {
            warn!("Identity keys not saved : {}", err);
        }
    }

    /// Whether this client may play the rated matches of `player_id`.
    pub fn claim(&self, player_id: &str, key: Option<&Secret>) -> Claim {
        let Some(account) = page_steam_account(player_id).filter(|_| !self.off) else {
            return Claim::Rated;
        };
        let digest = key.map(Secret::key_digest);
        let unrated = |why| Claim::Unrated {
            why,
            seat_id: match &digest {
                Some(Some(digest)) => format!("unrated:{digest}:{player_id}"),
                _ => format!("unrated::{player_id}"),
            },
        };
        let Some(keys) = &self.keys else {
            return unrated(Unrated::KeysUnreadable);
        };
        let mut keys = keys.lock().unwrap();

        match (keys.file.accounts.get_mut(account), &digest) {
            // Nobody has a key yet: a page without one keeps its rating as before.
            (None, None) => Claim::Rated,
            (None, Some(Some(digest))) => {
                keys.file.accounts.insert(account.to_string(), vec![digest.clone()]);
                self.save_or_warn(&keys.file);
                info!("{} is now linked to a key", account);
                Claim::Linked
            }
            (Some(_), None) => unrated(Unrated::NoKey),
            (Some(linked), Some(Some(digest))) => {
                if used(linked, digest) {
                    Claim::Rated
                } else {
                    unrated(Unrated::OtherKey)
                }
            }
            (_, Some(None)) => unrated(Unrated::OtherKey),
        }
    }

    pub fn status(&self, account: &str, key: &Secret) -> LinkStatus {
        let Some(keys) = &self.keys else {
            return LinkStatus::Unavailable;
        };
        let digest = key.key_digest();

        match keys.lock().unwrap().file.accounts.get(account) {
            None => LinkStatus::Free,
            Some(linked) if digest.is_some_and(|d| linked.contains(&d)) => LinkStatus::Linked,
            Some(_) => LinkStatus::Other,
        }
    }

    /// A code for another device, asked for by a linked one. It replaces the previous one.
    pub fn new_code(&self, account: &str, key: &Secret) -> Option<String> {
        if self.status(account, key) != LinkStatus::Linked {
            return None;
        }
        let mut rng = rand::thread_rng();
        let code: String = (0..LINK_CODE_LEN)
            .map(|_| *CODE_CHARSET.choose(&mut rng).unwrap() as char)
            .collect();
        let mut keys = self.keys.as_ref()?.lock().unwrap();
        keys.codes.retain(|_, c| c.since.elapsed() < LINK_CODE_LASTS);
        keys.codes.insert(
            account.to_string(),
            LinkCode { code: code.clone(), since: Instant::now(), wrong: 0 },
        );
        Some(code)
    }

    /// Links `key` to the account with a code: it serves once.
    pub fn link(&self, account: &str, key: &Secret, code: &Secret) -> bool {
        let (Some(digest), Some(keys)) = (key.key_digest(), &self.keys) else {
            return false;
        };
        let mut keys = keys.lock().unwrap();
        let Some(asked) = keys.codes.get_mut(account) else {
            return false;
        };
        if asked.since.elapsed() >= LINK_CODE_LASTS {
            keys.codes.remove(account);
            return false;
        }
        if asked.code != code.0 {
            asked.wrong += 1;
            if asked.wrong >= LINK_CODE_TRIES {
                keys.codes.remove(account);
            }
            return false;
        }

        keys.codes.remove(account);
        let linked = keys.file.accounts.entry(account.to_string()).or_default();
        if !used(linked, &digest) {
            if linked.len() >= MAX_KEYS {
                linked.remove(0);
            }
            linked.push(digest);
        }
        self.save_or_warn(&keys.file);
        info!("{} is linked to one more device", account);
        true
    }

    #[cfg(test)]
    fn age_code(&self, account: &str, by: Duration) {
        self.keys.as_ref().unwrap().lock().unwrap().codes.get_mut(account).unwrap().since -= by;
    }
}

/// The key is a linked one: it becomes the last used.
fn used(linked: &mut Vec<String>, digest: &str) -> bool {
    let Some(at) = linked.iter().position(|d| d == digest) else {
        return false;
    };
    let digest = linked.remove(at);
    linked.push(digest);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkStatus {
    /// No key yet: the first one to play takes the account.
    Free,
    Linked,
    /// Linked, but not to this key.
    Other,
    Unavailable,
}

/// What the page's settings ask, over HTTP. The secrets are in the body: addresses end up in logs.
#[derive(Debug, Deserialize)]
pub struct LinkRequest {
    account: String,
    key: Secret,
    #[serde(default)]
    code: Option<Secret>,
}

impl LinkRequest {
    fn is_valid(&self) -> bool {
        page_steam_account(&self.account) == Some(self.account.as_str()) && self.key.key_digest().is_some()
    }
}

#[derive(Debug, Serialize)]
pub struct StatusAnswer {
    status: LinkStatus,
}

#[derive(Serialize)]
pub struct CodeAnswer {
    code: String,
    seconds: u64,
}

pub async fn status_handler(
    State(state): State<Arc<AppState>>,
    Json(asked): Json<LinkRequest>,
) -> Result<Json<StatusAnswer>, StatusCode> {
    if !asked.is_valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let status = state.identity_keys().status(&asked.account, &asked.key);
    Ok(Json(StatusAnswer { status }))
}

pub async fn code_handler(
    State(state): State<Arc<AppState>>,
    Json(asked): Json<LinkRequest>,
) -> Result<Json<CodeAnswer>, StatusCode> {
    if !asked.is_valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let code = state
        .identity_keys()
        .new_code(&asked.account, &asked.key)
        .ok_or(StatusCode::FORBIDDEN)?;
    Ok(Json(CodeAnswer { code, seconds: LINK_CODE_LASTS.as_secs() }))
}

pub async fn link_handler(
    State(state): State<Arc<AppState>>,
    Json(asked): Json<LinkRequest>,
) -> StatusCode {
    let Some(code) = asked.code.as_ref().filter(|_| asked.is_valid()) else {
        return StatusCode::BAD_REQUEST;
    };
    if state.identity_keys().link(&asked.account, &asked.key, code) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::FORBIDDEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "steam:0123456789abcdef";
    const TOUCH: &str = "steam:0123456789abcdef:touch";

    fn key(n: u8) -> Secret {
        Secret::new(format!("{n:02x}").repeat(16))
    }

    fn why(claim: Claim) -> Option<Unrated> {
        match claim {
            Claim::Unrated { why, .. } => Some(why),
            _ => None,
        }
    }

    #[test]
    fn the_first_key_takes_the_account_and_another_is_refused() {
        let keys = IdentityKeys::in_memory();
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Linked);
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated);
        assert_eq!(why(keys.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey));
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated, "the owner loses nothing");
    }

    #[test]
    fn one_key_holds_every_input_of_the_account() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        for other in ["steam:0123456789abcdef:keyboard", "steam:0123456789abcdef:controller", ACCOUNT, "steam:0123456789abcdef:x:y"] {
            assert_eq!(why(keys.claim(other, Some(&key(2)))), Some(Unrated::OtherKey), "{other}");
            assert_eq!(keys.claim(other, Some(&key(1))), Claim::Rated, "{other}");
        }
    }

    #[test]
    fn an_older_page_is_rated_until_the_account_has_a_key() {
        let keys = IdentityKeys::in_memory();
        assert_eq!(keys.claim(TOUCH, None), Claim::Rated);
        keys.claim(TOUCH, Some(&key(1)));
        assert_eq!(why(keys.claim(TOUCH, None)), Some(Unrated::NoKey));
    }

    #[test]
    fn a_short_key_links_nothing() {
        let keys = IdentityKeys::in_memory();
        for bad in ["", "abc", &"f".repeat(31), &"f".repeat(65), &"g".repeat(32)] {
            assert_eq!(why(keys.claim(TOUCH, Some(&Secret::new(bad)))), Some(Unrated::OtherKey), "{bad}");
        }
        assert_eq!(keys.status(ACCOUNT, &key(1)), LinkStatus::Free);
    }

    #[test]
    fn other_ids_need_no_key() {
        let keys = IdentityKeys::in_memory();
        for id in ["hf:LILI#14a67b", "local:someone", "local:tfbot-0123456789abcdef", "steam:76561197960287930"] {
            assert_eq!(keys.claim(id, Some(&key(1))), Claim::Rated, "{id}");
            assert_eq!(keys.claim(id, Some(&key(2))), Claim::Rated, "{id}");
            assert_eq!(keys.claim(id, None), Claim::Rated, "{id}");
        }
    }

    #[test]
    fn a_code_links_a_second_device_once() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        assert_eq!(keys.new_code(ACCOUNT, &key(2)), None, "only a linked device gives a code");
        let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        assert!(!keys.link("steam:fedcba9876543210", &key(2), &code), "the code of another account");
        assert!(keys.link(ACCOUNT, &key(2), &code));
        assert_eq!(keys.claim(TOUCH, Some(&key(2))), Claim::Rated);
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated, "the first device stays");
        assert!(!keys.link(ACCOUNT, &key(3), &code), "it serves once");
        assert_eq!(why(keys.claim(TOUCH, Some(&key(3)))), Some(Unrated::OtherKey));
    }

    #[test]
    fn a_code_is_cancelled_after_too_many_wrong_ones() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        for _ in 1..LINK_CODE_TRIES {
            assert!(!keys.link(ACCOUNT, &key(2), &Secret::new("WRONG")));
        }
        let again = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        assert!(!keys.link(ACCOUNT, &key(2), &code), "replaced by the new one");
        for _ in 1..LINK_CODE_TRIES {
            assert!(!keys.link(ACCOUNT, &key(2), &Secret::new("WRONG")));
        }
        assert!(!keys.link(ACCOUNT, &key(2), &again), "cancelled");
    }

    #[test]
    fn an_old_code_is_refused() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        keys.age_code(ACCOUNT, LINK_CODE_LASTS);
        assert!(!keys.link(ACCOUNT, &key(2), &code));
    }

    #[test]
    fn one_device_too_many_replaces_the_one_unused_for_the_longest() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(0)));
        for n in 1..MAX_KEYS as u8 {
            let code = Secret::new(keys.new_code(ACCOUNT, &key(0)).unwrap());
            assert!(keys.link(ACCOUNT, &key(n), &code));
        }
        assert_eq!(keys.claim(TOUCH, Some(&key(0))), Claim::Rated);
        let code = Secret::new(keys.new_code(ACCOUNT, &key(0)).unwrap());
        assert!(keys.link(ACCOUNT, &key(99), &code));
        assert_eq!(keys.claim(TOUCH, Some(&key(0))), Claim::Rated);
        assert_eq!(keys.claim(TOUCH, Some(&key(99))), Claim::Rated);
        assert_eq!(why(keys.claim(TOUCH, Some(&key(1)))), Some(Unrated::OtherKey));
    }

    #[test]
    fn the_file_holds_digests_only_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("identity-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        IdentityKeys::open(&dir).claim(TOUCH, Some(&key(1)));

        let text = std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap();
        assert!(text.contains(ACCOUNT) && !text.contains(&key(1).0), "{text}");

        let reopened = IdentityKeys::open(&dir);
        assert_eq!(reopened.claim(TOUCH, Some(&key(1))), Claim::Rated);
        assert_eq!(why(reopened.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unreadable_file_gives_no_account_away_and_is_kept() {
        let dir = std::env::temp_dir().join(format!("identity-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(IDENTITY_KEYS_FILE), "{ half").unwrap();

        let keys = IdentityKeys::open(&dir);
        assert_eq!(why(keys.claim(TOUCH, Some(&key(1)))), Some(Unrated::KeysUnreadable));
        assert_eq!(why(keys.claim(TOUCH, None)), Some(Unrated::KeysUnreadable));
        assert_eq!(keys.claim("hf:LILI#14a67b", None), Claim::Rated);
        assert_eq!(std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap(), "{ half");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn turned_off_everyone_shares_the_test_account() {
        let keys = IdentityKeys::turned_off();
        for key in [Some(key(1)), Some(key(2)), None] {
            assert_eq!(keys.claim(TOUCH, key.as_ref()), Claim::Rated);
        }
        assert_eq!(keys.status(ACCOUNT, &key(1)), LinkStatus::Unavailable);
    }

    #[test]
    fn a_key_is_never_printed() {
        let text = format!(r#"{{"Identify":{{"player_id":"{TOUCH}","name":"LILI","key":"{}"}}}}"#, key(1).0);
        let msg: crate::msg::ClientMsg = serde_json::from_str(&text).unwrap();
        let printed = format!("{msg:?}");
        assert!(printed.contains("LILI") && !printed.contains(&key(1).0), "{printed}");
        let claim = IdentityKeys::in_memory().claim(TOUCH, Some(&key(1)));
        assert!(!format!("{claim:?}").contains(&key(1).0));
    }

    #[test]
    fn an_older_page_sends_no_key() {
        let msg: crate::msg::ClientMsg =
            serde_json::from_str(r#"{"Identify":{"player_id":"hf:LILI#14a67b","name":"LILI"}}"#).unwrap();
        assert!(matches!(msg, crate::msg::ClientMsg::Identify { key: None, .. }));
    }

    #[tokio::test]
    async fn the_pages_requests() {
        use axum::{body::Body, http::Request, routing::post, Router};
        use tower::ServiceExt;

        let state = Arc::new(AppState::new());
        state.identity_keys().claim(TOUCH, Some(&key(1)));
        let app = Router::new()
            .route("/identity/status", post(status_handler))
            .route("/identity/code", post(code_handler))
            .route("/identity/link", post(link_handler))
            .with_state(state);
        let ask = |path: &str, body: serde_json::Value| {
            let request = Request::post(format!("/identity/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let app = app.clone();
            async move {
                let answer = app.oneshot(request).await.unwrap();
                let status = answer.status().as_u16();
                let body = hyper::body::to_bytes(answer.into_body()).await.unwrap();
                (status, serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default())
            }
        };
        let who = |n: u8| serde_json::json!({ "account": ACCOUNT, "key": key(n).0 });

        assert_eq!(ask("status", who(1)).await, (200, serde_json::json!({ "status": "linked" })));
        assert_eq!(ask("status", who(2)).await, (200, serde_json::json!({ "status": "other" })));
        assert_eq!(ask("status", serde_json::json!({ "account": TOUCH, "key": key(1).0 })).await.0, 400);
        assert_eq!(ask("code", who(2)).await.0, 403);
        let (status, answer) = ask("code", who(1)).await;
        assert_eq!((status, &answer["seconds"]), (200, &serde_json::json!(600)));
        let mut with_code = who(2);
        with_code["code"] = answer["code"].clone();
        assert_eq!(ask("link", who(2)).await.0, 400);
        assert_eq!(ask("link", with_code).await.0, 204);
        assert_eq!(ask("status", who(2)).await.1, serde_json::json!({ "status": "linked" }));
    }
}
