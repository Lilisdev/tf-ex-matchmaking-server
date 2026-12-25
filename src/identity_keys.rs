//! Hyperfold: the keys that prove a `steam:` identity.
//!
//! A page's Steam identity is `steam:<16 hex digits>:<input>`, the digits being a hash of the
//! account name: whoever knows the name can compute it. Each browser therefore draws a secret key
//! and gives it with `Identify`. The first key seen for an account is linked to it; from then on
//! only a linked key plays that account's rated matches. Another device of the same player is
//! linked with a code asked for on a device already linked.
//!
//! A linked device can list the account's devices and remove one: its key is refused from then on and its
//! open session ends (`AppState::remove_device`). The last device cannot be removed.
//!
//! Only the SHA-256 of a key is kept, in memory and in `identity-keys.json` (next to the ratings).
//! A key or a code is never written to a log.
//!
//! Other ids are not concerned: `hf:NAME#secret` carries its own secret, `local:` is drawn by the
//! device, and `steam:<SteamID64>` comes from desktop TF.EX, which has no key to give.

use std::{
    collections::HashMap,
    fmt,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{extract::State, http::StatusCode, Json};
use rand::{seq::SliceRandom, Rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::{
    state::{codes::CODE_CHARSET, AppState},
    time::unix_now,
};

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
/// Removals one device may ask for, right or wrong, in `REMOVALS_WINDOW`. Not counted for the whole account:
/// a stolen device would spend them all and could no longer be removed.
pub const MAX_REMOVALS: u8 = 10;
pub const REMOVALS_WINDOW: Duration = Duration::from_secs(600);
/// A device used again this soon is not written again.
const USE_STEP_SECS: i64 = 60;
const DEVICE_NAME_LEN: usize = 32;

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
    pub fn key_digest(&self) -> Option<String> {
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

/// Who a refused client is, for its seat: this key claiming that id.
pub fn unrated_seat_id(digest: &str, player_id: &str) -> String {
    format!("unrated:{digest}:{player_id}")
}

/// What the owner is shown about a linked key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Device {
    /// Drawn at each link, never used again: an old removal request removes nothing.
    id: String,
    #[serde(default)]
    name: String,
    /// Unix seconds. None: linked, or last used, before this was kept.
    #[serde(default)]
    linked: Option<i64>,
    #[serde(default)]
    used: Option<i64>,
}

impl Device {
    fn new() -> Self {
        Self { id: format!("{:016x}", rand::thread_rng().gen::<u64>()), ..Self::default() }
    }

    fn linked_now(name: &str) -> Self {
        let now = Some(unix_now());
        Self { name: name.to_string(), linked: now, used: now, ..Self::new() }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct KeysFile {
    /// Account → digests of its keys, the last used at the end. It alone says who is linked.
    accounts: HashMap<String, Vec<String>>,
    /// Account → digest → device. Apart, so that the first version of this file and its server read each other.
    #[serde(default)]
    devices: HashMap<String, HashMap<String, Device>>,
}

impl KeysFile {
    /// One device for each key, none without a key. True: something was missing or left over.
    fn complete_devices(&mut self) -> bool {
        let before = self.devices.clone();
        self.devices.retain(|account, _| self.accounts.contains_key(account));
        for (account, linked) in &self.accounts {
            let devices = self.devices.entry(account.clone()).or_default();
            devices.retain(|digest, _| linked.contains(digest));
            for digest in linked {
                devices.entry(digest.clone()).or_insert_with(Device::new);
            }
        }
        self.devices != before
    }

    fn link(&mut self, account: &str, digest: &str, name: &str) {
        let linked = self.accounts.entry(account.to_string()).or_default();
        let devices = self.devices.entry(account.to_string()).or_default();
        if used(linked, digest) {
            return;
        }
        if linked.len() >= MAX_KEYS {
            devices.remove(&linked.remove(0));
        }
        linked.push(digest.to_string());
        devices.insert(digest.to_string(), Device::linked_now(name));
    }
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
    /// Digest of the device that asks → since when, how many. Linked devices only.
    removals: HashMap<String, (Instant, u8)>,
    /// A last use is not on the disk yet (`flush`).
    unsaved: bool,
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
            Ok(mut file) => {
                let unsaved = file.complete_devices();
                info!("Identity keys in {} ({} accounts)", path.display(), file.accounts.len());
                Self {
                    keys: Some(Mutex::new(Keys { file, unsaved, ..Keys::default() })),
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

    /// The whole new file, on the disk, takes the place of the old one. Called with the lock held: an older
    /// state can never be written over a removal.
    fn save(&self, keys: &mut Keys) -> std::io::Result<()> {
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let text = serde_json::to_string(&keys.file).map_err(std::io::Error::other)?;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)?;
        }
        keys.unsaved = false;
        Ok(())
    }

    fn save_or_warn(&self, keys: &mut Keys) {
        if let Err(err) = self.save(keys) {
            keys.unsaved = true;
            warn!("Identity keys not saved : {}", err);
        }
    }

    /// Writes the last uses, if there are new ones: every few seconds, and when the server stops.
    pub fn flush(&self) {
        let Some(keys) = &self.keys else { return };
        let mut keys = keys.lock().unwrap();
        if keys.unsaved {
            self.save_or_warn(&mut keys);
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
                Some(Some(digest)) => unrated_seat_id(digest, player_id),
                _ => format!("unrated::{player_id}"),
            },
        };
        let Some(keys) = &self.keys else {
            return unrated(Unrated::KeysUnreadable);
        };
        let mut guard = keys.lock().unwrap();
        let keys = &mut *guard;

        match (keys.file.accounts.get_mut(account), &digest) {
            // Nobody has a key yet: a page without one keeps its rating as before.
            (None, None) => Claim::Rated,
            (None, Some(Some(digest))) => {
                keys.file.link(account, digest, "");
                self.save_or_warn(keys);
                info!("{} is now linked to a key", account);
                Claim::Linked
            }
            (Some(_), None) => unrated(Unrated::NoKey),
            (Some(linked), Some(Some(digest))) => {
                let was_last = linked.last() == Some(digest);
                if used(linked, digest) {
                    let device = keys.file.devices.entry(account.to_string()).or_default()
                        .entry(digest.clone()).or_insert_with(Device::new);
                    let now = unix_now();
                    if !was_last || device.used.is_none_or(|at| now - at >= USE_STEP_SECS) {
                        device.used = Some(now);
                        keys.unsaved = true;
                    }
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
        let digest = key.key_digest()?;
        // One lock from the check to the code: a device removed in between would come back with it.
        let mut keys = self.keys.as_ref()?.lock().unwrap();
        if !keys.file.accounts.get(account)?.contains(&digest) {
            return None;
        }
        let mut rng = rand::thread_rng();
        let code: String = (0..LINK_CODE_LEN)
            .map(|_| *CODE_CHARSET.choose(&mut rng).unwrap() as char)
            .collect();
        keys.codes.retain(|_, c| c.since.elapsed() < LINK_CODE_LASTS);
        keys.codes.insert(
            account.to_string(),
            LinkCode { code: code.clone(), since: Instant::now(), wrong: 0 },
        );
        Some(code)
    }

    /// Links `key` to the account with a code: it serves once. `name`: what the page calls this device.
    pub fn link(&self, account: &str, key: &Secret, code: &Secret, name: &str) -> bool {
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
        keys.file.link(account, &digest, &device_name(name));
        self.save_or_warn(&mut keys);
        info!("{} is linked to one more device", account);
        true
    }

    /// The account's devices, the last used first, for one of them only. `name`: what its page calls the one asking.
    pub fn devices(&self, account: &str, key: &Secret, name: &str) -> Option<Vec<DeviceView>> {
        let digest = key.key_digest()?;
        let mut guard = self.keys.as_ref()?.lock().unwrap();
        let keys = &mut *guard;
        let linked = keys.file.accounts.get(account).filter(|linked| linked.contains(&digest))?;
        let devices = keys.file.devices.entry(account.to_string()).or_default();
        let name = device_name(name);

        if let Some(own) = devices.get_mut(&digest).filter(|own| !name.is_empty() && own.name != name) {
            own.name = name;
            keys.unsaved = true;
        }
        Some(
            linked
                .iter()
                .rev()
                .filter_map(|d| devices.get(d).map(|device| (d, device)))
                .map(|(d, device)| DeviceView {
                    id: device.id.clone(),
                    name: device.name.clone(),
                    linked: device.linked,
                    used: device.used,
                    this: *d == digest,
                })
                .collect(),
        )
    }

    /// `key`, a linked device, removes the device `id` of its own account. Ok: the digest refused from now on, and
    /// already gone from the disk. `AppState::remove_device` also ends its session.
    pub fn remove(&self, account: &str, key: &Secret, id: &str) -> Result<String, RemovalRefused> {
        let digest = key.key_digest().ok_or(RemovalRefused::NotLinked)?;
        let mut keys = self.keys.as_ref().ok_or(RemovalRefused::NotLinked)?.lock().unwrap();
        if !keys.file.accounts.get(account).is_some_and(|linked| linked.contains(&digest)) {
            return Err(RemovalRefused::NotLinked);
        }

        keys.removals.retain(|_, (since, _)| since.elapsed() < REMOVALS_WINDOW);
        let (_, asked) = keys.removals.entry(digest).or_insert((Instant::now(), 0));
        if *asked >= MAX_REMOVALS {
            return Err(RemovalRefused::TooMany);
        }
        *asked += 1;

        let removed = keys.file.devices.get(account)
            .and_then(|devices| devices.iter().find(|(_, device)| device.id == id))
            .map(|(digest, _)| digest.clone())
            .ok_or(RemovalRefused::Unknown)?;
        if keys.file.accounts[account].len() <= 1 {
            return Err(RemovalRefused::Last);
        }

        let before = keys.file.clone();
        keys.file.accounts.get_mut(account).unwrap().retain(|d| *d != removed);
        keys.file.devices.get_mut(account).unwrap().remove(&removed);
        if let Err(err) = self.save(&mut keys) {
            // Said to be removed, it would be back at the next start.
            warn!("Device not removed, identity keys not saved : {}", err);
            keys.file = before;
            return Err(RemovalRefused::NotSaved);
        }
        // It may be the removed device that asked for the code: it would come back with it.
        keys.codes.remove(account);
        info!("A device of {} is removed", account);
        Ok(removed)
    }

    #[cfg(test)]
    fn age_uses(&self, account: &str, by: i64) {
        let mut keys = self.keys.as_ref().unwrap().lock().unwrap();
        for device in keys.file.devices.get_mut(account).unwrap().values_mut() {
            device.used = device.used.map(|at| at - by);
        }
    }

    #[cfg(test)]
    fn age_removals(&self, by: Duration) {
        self.keys.as_ref().unwrap().lock().unwrap().removals.values_mut().for_each(|(since, _)| *since -= by);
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

/// Shown to the account's other devices: short, printable.
fn device_name(name: &str) -> String {
    let shown: String = name.chars().filter(|c| c.is_ascii_graphic() || *c == ' ').take(DEVICE_NAME_LEN).collect();
    shown.trim().to_string()
}

/// A device as its account's devices see it: neither its key nor the digest.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub linked: Option<i64>,
    pub used: Option<i64>,
    /// The one that asks.
    pub this: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalRefused {
    /// The one that asks is not a device of this account.
    NotLinked,
    /// No such device in this account: already removed, or another account's.
    Unknown,
    /// With no device left, the account would be locked, or anyone's.
    Last,
    TooMany,
    NotSaved,
}

impl RemovalRefused {
    fn status(self) -> StatusCode {
        match self {
            Self::NotLinked => StatusCode::FORBIDDEN,
            Self::Unknown => StatusCode::NOT_FOUND,
            Self::Last => StatusCode::CONFLICT,
            Self::TooMany => StatusCode::TOO_MANY_REQUESTS,
            Self::NotSaved => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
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
    /// What the page calls the device it runs on.
    #[serde(default)]
    name: String,
    /// The device to remove (`DeviceView::id`).
    #[serde(default)]
    device: Option<String>,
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
    if state.identity_keys().link(&asked.account, &asked.key, code, &asked.name) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::FORBIDDEN
    }
}

#[derive(Serialize)]
pub struct DevicesAnswer {
    devices: Vec<DeviceView>,
}

pub async fn devices_handler(
    State(state): State<Arc<AppState>>,
    Json(asked): Json<LinkRequest>,
) -> Result<Json<DevicesAnswer>, StatusCode> {
    if !asked.is_valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let devices = state
        .identity_keys()
        .devices(&asked.account, &asked.key, &asked.name)
        .ok_or(StatusCode::FORBIDDEN)?;
    Ok(Json(DevicesAnswer { devices }))
}

pub async fn remove_handler(
    State(state): State<Arc<AppState>>,
    Json(asked): Json<LinkRequest>,
) -> StatusCode {
    let Some(device) = asked.device.as_ref().filter(|_| asked.is_valid()) else {
        return StatusCode::BAD_REQUEST;
    };
    match state.remove_device(&asked.account, &asked.key, device).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(why) => why.status(),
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
        assert!(!keys.link("steam:fedcba9876543210", &key(2), &code, ""), "the code of another account");
        assert!(keys.link(ACCOUNT, &key(2), &code, ""));
        assert_eq!(keys.claim(TOUCH, Some(&key(2))), Claim::Rated);
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated, "the first device stays");
        assert!(!keys.link(ACCOUNT, &key(3), &code, ""), "it serves once");
        assert_eq!(why(keys.claim(TOUCH, Some(&key(3)))), Some(Unrated::OtherKey));
    }

    #[test]
    fn a_code_is_cancelled_after_too_many_wrong_ones() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        for _ in 1..LINK_CODE_TRIES {
            assert!(!keys.link(ACCOUNT, &key(2), &Secret::new("WRONG"), ""));
        }
        let again = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        assert!(!keys.link(ACCOUNT, &key(2), &code, ""), "replaced by the new one");
        for _ in 1..LINK_CODE_TRIES {
            assert!(!keys.link(ACCOUNT, &key(2), &Secret::new("WRONG"), ""));
        }
        assert!(!keys.link(ACCOUNT, &key(2), &again, ""), "cancelled");
    }

    #[test]
    fn an_old_code_is_refused() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(1)));
        let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
        keys.age_code(ACCOUNT, LINK_CODE_LASTS);
        assert!(!keys.link(ACCOUNT, &key(2), &code, ""));
    }

    #[test]
    fn one_device_too_many_replaces_the_one_unused_for_the_longest() {
        let keys = IdentityKeys::in_memory();
        keys.claim(TOUCH, Some(&key(0)));
        for n in 1..MAX_KEYS as u8 {
            let code = Secret::new(keys.new_code(ACCOUNT, &key(0)).unwrap());
            assert!(keys.link(ACCOUNT, &key(n), &code, ""));
        }
        assert_eq!(keys.claim(TOUCH, Some(&key(0))), Claim::Rated);
        let code = Secret::new(keys.new_code(ACCOUNT, &key(0)).unwrap());
        assert!(keys.link(ACCOUNT, &key(99), &code, ""));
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

    const OTHER: &str = "steam:fedcba9876543210";

    /// The account's devices are keys 1 to `n`.
    fn with_devices(keys: &IdentityKeys, n: u8) {
        keys.claim(TOUCH, Some(&key(1)));
        for k in 2..=n {
            let code = Secret::new(keys.new_code(ACCOUNT, &key(1)).unwrap());
            assert!(keys.link(ACCOUNT, &key(k), &code, &format!("Device {k}")));
        }
    }

    fn id_of(keys: &IdentityKeys, account: &str, k: u8) -> String {
        keys.devices(account, &key(k), "").unwrap().into_iter().find(|d| d.this).unwrap().id
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("identity-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_devices_are_listed_for_a_linked_one_without_key_or_digest() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 2);
        assert!(keys.devices(ACCOUNT, &key(3), "x").is_none(), "a stranger");
        assert!(keys.devices(OTHER, &key(1), "x").is_none(), "another account");

        let listed = keys.devices(ACCOUNT, &key(1), "Chrome on Android").unwrap();
        let names: Vec<_> = listed.iter().map(|d| (d.name.as_str(), d.this)).collect();
        assert_eq!(names, vec![("Device 2", false), ("Chrome on Android", true)], "the last used first");
        assert!(listed.iter().all(|d| d.linked.is_some() && d.used.is_some()));
        let text = serde_json::to_string(&listed).unwrap();
        for k in [1, 2] {
            assert!(!text.contains(&key(k).0) && !text.contains(&key(k).key_digest().unwrap()[..8]), "{text}");
        }
    }

    #[test]
    fn a_device_name_is_short_and_printable() {
        assert_eq!(device_name("  Chrome\n on\u{202e} Android "), "Chrome on Android");
        assert_eq!(device_name(&"x".repeat(500)).len(), DEVICE_NAME_LEN);
    }

    #[test]
    fn a_removed_device_is_refused_and_the_others_stay() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 3);
        let id = id_of(&keys, ACCOUNT, 2);
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id), Ok(key(2).key_digest().unwrap()));
        assert_eq!(why(keys.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey));
        assert!(keys.devices(ACCOUNT, &key(2), "").is_none());
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated);
        assert_eq!(keys.claim(TOUCH, Some(&key(3))), Claim::Rated);
        assert_eq!(keys.devices(ACCOUNT, &key(1), "").unwrap().len(), 2);
    }

    #[test]
    fn a_device_of_another_account_cannot_be_removed() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 2);
        keys.claim(OTHER, Some(&key(7)));
        let code = Secret::new(keys.new_code(OTHER, &key(7)).unwrap());
        assert!(keys.link(OTHER, &key(8), &code, ""));
        let theirs = id_of(&keys, ACCOUNT, 2);
        assert_eq!(keys.remove(ACCOUNT, &key(7), &theirs), Err(RemovalRefused::NotLinked), "their account, my key");
        assert_eq!(keys.remove(OTHER, &key(7), &theirs), Err(RemovalRefused::Unknown), "my account, their device");
        assert_eq!(keys.claim(TOUCH, Some(&key(2))), Claim::Rated);
    }

    #[test]
    fn an_old_removal_sent_again_does_not_remove_the_device_linked_since() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 2);
        let id = id_of(&keys, ACCOUNT, 2);
        keys.remove(ACCOUNT, &key(1), &id).unwrap();
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id), Err(RemovalRefused::Unknown));
        with_devices(&keys, 2);
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id), Err(RemovalRefused::Unknown), "the same key, linked again");
        assert_eq!(keys.claim(TOUCH, Some(&key(2))), Claim::Rated);
    }

    #[test]
    fn a_removed_device_does_not_come_back_with_a_code_it_asked_for() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 2);
        let code = Secret::new(keys.new_code(ACCOUNT, &key(2)).unwrap());
        keys.remove(ACCOUNT, &key(1), &id_of(&keys, ACCOUNT, 2)).unwrap();
        assert!(!keys.link(ACCOUNT, &key(2), &code, ""));
        assert_eq!(keys.new_code(ACCOUNT, &key(2)), None);
        assert_eq!(why(keys.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey));
    }

    #[test]
    fn the_last_device_stays() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 1);
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id_of(&keys, ACCOUNT, 1)), Err(RemovalRefused::Last));
        assert_eq!(keys.claim(TOUCH, Some(&key(1))), Claim::Rated);
        assert_eq!(why(keys.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey), "nobody else takes the account");
    }

    #[test]
    fn removals_are_limited_for_each_device_that_asks() {
        let keys = IdentityKeys::in_memory();
        with_devices(&keys, 3);
        let id = id_of(&keys, ACCOUNT, 3);
        for _ in 0..MAX_REMOVALS {
            assert_eq!(keys.remove(ACCOUNT, &key(2), "wrong"), Err(RemovalRefused::Unknown));
        }
        assert_eq!(keys.remove(ACCOUNT, &key(2), &id), Err(RemovalRefused::TooMany));
        assert!(keys.remove(ACCOUNT, &key(1), &id).is_ok(), "the tries of one do not stop another");
        keys.age_removals(REMOVALS_WINDOW);
        assert_eq!(keys.remove(ACCOUNT, &key(2), "wrong"), Err(RemovalRefused::Unknown), "later, again");
    }

    #[test]
    fn a_removal_lasts_after_a_restart_and_is_refused_when_it_cannot_be_written() {
        let dir = temp_dir();
        let keys = IdentityKeys::open(&dir);
        with_devices(&keys, 3);
        keys.remove(ACCOUNT, &key(1), &id_of(&keys, ACCOUNT, 2)).unwrap();
        let reopened = IdentityKeys::open(&dir);
        assert_eq!(why(reopened.claim(TOUCH, Some(&key(2)))), Some(Unrated::OtherKey));
        assert_eq!(reopened.claim(TOUCH, Some(&key(3))), Claim::Rated);

        let id = id_of(&keys, ACCOUNT, 3);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id), Err(RemovalRefused::NotSaved));
        assert_eq!(keys.claim(TOUCH, Some(&key(3))), Claim::Rated, "not said removed while the disk still has it");
    }

    #[test]
    fn a_half_written_file_never_takes_the_place_of_the_good_one() {
        let dir = temp_dir();
        let keys = IdentityKeys::open(&dir);
        with_devices(&keys, 2);
        let before = std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap();
        // The temporary file cannot be written: the good one must not have been touched.
        std::fs::create_dir(dir.join("identity-keys.json.tmp")).unwrap();
        assert_eq!(keys.remove(ACCOUNT, &key(1), &id_of(&keys, ACCOUNT, 2)), Err(RemovalRefused::NotSaved));
        assert_eq!(std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_last_use_is_written_at_the_next_flush_and_not_at_each_identify() {
        let dir = temp_dir();
        let keys = IdentityKeys::open(&dir);
        with_devices(&keys, 2);
        let on_disk = || std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap();
        let before = on_disk();

        keys.claim(TOUCH, Some(&key(1)));
        assert_eq!(on_disk(), before, "nothing is written by the message itself");
        keys.flush();
        let order = IdentityKeys::open(&dir).devices(ACCOUNT, &key(1), "").unwrap();
        assert!(order[0].this, "device 1 is the last used, after a restart too");

        // The same device again within the minute: no write. A marker shows one.
        std::fs::write(dir.join(IDENTITY_KEYS_FILE), "marker").unwrap();
        keys.claim(TOUCH, Some(&key(1)));
        keys.flush();
        assert_eq!(on_disk(), "marker");
        keys.age_uses(ACCOUNT, USE_STEP_SECS);
        keys.claim(TOUCH, Some(&key(1)));
        keys.flush();
        assert_ne!(on_disk(), "marker", "a minute later it is");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_first_versions_file_is_read_and_its_server_reads_ours() {
        #[derive(Deserialize)]
        struct FirstVersion {
            accounts: HashMap<String, Vec<String>>,
        }
        let dir = temp_dir();
        let digests: Vec<String> = [1, 2].iter().map(|k| key(*k).key_digest().unwrap()).collect();
        let first = serde_json::json!({ "accounts": { ACCOUNT: digests } }).to_string();
        std::fs::write(dir.join(IDENTITY_KEYS_FILE), first).unwrap();

        let keys = IdentityKeys::open(&dir);
        let listed = keys.devices(ACCOUNT, &key(1), "").unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|d| d.linked.is_none() && d.used.is_none()), "not known, not made up");
        keys.flush();
        assert_eq!(id_of(&IdentityKeys::open(&dir), ACCOUNT, 1), id_of(&keys, ACCOUNT, 1), "the ids drawn are kept");

        keys.remove(ACCOUNT, &key(1), &id_of(&keys, ACCOUNT, 2)).unwrap();
        let text = std::fs::read_to_string(dir.join(IDENTITY_KEYS_FILE)).unwrap();
        let back: FirstVersion = serde_json::from_str(&text).unwrap();
        assert_eq!(back.accounts[ACCOUNT], digests[..1], "removed for the first version too");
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
            .route("/identity/devices", post(devices_handler))
            .route("/identity/remove", post(remove_handler))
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

        assert_eq!(ask("devices", who(3)).await.0, 403);
        let (status, answer) = ask("devices", who(1)).await;
        assert_eq!((status, answer["devices"].as_array().unwrap().len()), (200, 2));
        let device = |n: usize| answer["devices"][n]["id"].clone();
        assert_eq!((&answer["devices"][0]["this"], &answer["devices"][1]["this"]), (&false.into(), &true.into()));
        let remove = |n: u8, id: serde_json::Value| {
            let mut body = who(n);
            body["device"] = id;
            ask("remove", body)
        };
        assert_eq!(ask("remove", who(1)).await.0, 400);
        assert_eq!(remove(3, device(0)).await.0, 403);
        assert_eq!(remove(1, "nothing".into()).await.0, 404);
        assert_eq!(remove(1, device(0)).await.0, 204);
        assert_eq!(remove(1, device(0)).await.0, 404);
        assert_eq!(remove(1, device(1)).await.0, 409);
        assert_eq!(ask("status", who(2)).await.1, serde_json::json!({ "status": "other" }));
    }
}
