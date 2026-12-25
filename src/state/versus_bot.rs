//! Opt-in unranked duels. No client-supplied path, command, address or download.
use super::{coop_bot, lobby::{Lobby, LobbyKind}, AppState};
use std::{ffi::OsString, future::Future, net::SocketAddr, path::{Path, PathBuf}, process::Stdio, sync::Arc, time::{Duration, Instant}};
use tokio::{process::Command, sync::Semaphore};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{constants::HEAD_HUNTERS_MODE, msg::ServerMsg};

/// Bots this server runs at once.
const PLACES: usize = 2;
const WAIT: Duration = Duration::from_secs(20);
/// How long a bot keeps its seat, and its place on the server, without a match (`VS_BOT_IDLE_SECS`).
const DEFAULT_IDLE: Duration = Duration::from_secs(300);

pub const NO_PLACE: &str = "All server bots are busy, try again later";

/// The reaction times a bot may be given (tfbot-net, reaction.rs `CHOICES_MS`: the same list).
const REACTIONS_MS: [i64; 3] = [0, 50, 100];

/// tfbot-net's option for this choice. None at 0 ms, its default: a tfbot-net without the option still plays.
fn reaction_args(reaction_ms: Option<i64>) -> Result<Vec<String>, String> {
    match reaction_ms.unwrap_or(0) {
        0 => Ok(vec![]),
        ms if REACTIONS_MS.contains(&ms) => Ok(vec!["--reaction-ms".into(), ms.to_string()]),
        _ => Err("Reaction time: 0, 50 or 100 ms".into()),
    }
}

/// The bots this server runs in lobbies (`VS_BOT_ROOT`).
#[derive(Debug)]
pub struct VersusBots {
    root: PathBuf,
    places: Arc<Semaphore>,
    idle: Duration,
    /// `VS_BOT_LEARN_DIR`: where the bots keep what they learn; its settings.json says which ones do (tfbot-net docs/learning.md).
    learn_dir: Option<PathBuf>,
}

impl VersusBots {
    pub fn from_env() -> Option<Self> {
        let root = std::env::var_os("VS_BOT_ROOT").map(PathBuf::from)?;
        let mut bots = Self::new(root, PLACES, idle_limit(std::env::var("VS_BOT_IDLE_SECS").ok().as_deref()));
        bots.learn_dir = std::env::var_os("VS_BOT_LEARN_DIR").map(PathBuf::from).filter(|dir| dir.is_absolute());
        Some(bots)
    }

    fn new(root: PathBuf, places: usize, idle: Duration) -> Self {
        Self { root, places: Arc::new(Semaphore::new(places)), idle, learn_dir: None }
    }

    /// Nothing without a folder: a bot older than --learn-dir would not start.
    fn learn_args(&self) -> Vec<OsString> {
        self.learn_dir.iter().flat_map(|dir| ["--learn-dir".into(), dir.clone().into_os_string()]).collect()
    }
}

pub(super) fn idle_limit(secs: Option<&str>) -> Duration {
    secs.and_then(|s| s.trim().parse().ok()).filter(|s| *s > 0).map_or(DEFAULT_IDLE, Duration::from_secs)
}

fn idle_notice(idle: Duration) -> String {
    match idle.as_secs() {
        s if s >= 60 => format!("Server bot left, {} min without a match", s / 60),
        s => format!("Server bot left, {s} s without a match"),
    }
}

const LAST_MAN_STANDING_MODE: i32 = 3;
/// Variants that only change what is drawn (tfbot-net, lobby.rs `DRAWN_VARIANTS`: the same list).
const DRAWN_VARIANTS: [&str; 5] = ["SECRET ARROWS", "SHOW DODGE COOLDOWN", "SHOW TREASURE SPAWNS", "BIG HEADS", "STEALTH ARCHERS"];
/// The 1v1 tournament rules: the bot's engine plays the two together only.
const TOURNAMENT_VARIANTS: [&str; 2] = ["NO AUTOBALANCE", "SYMMETRICAL TREASURE"];

/// The leader's own tower (Hyperfold.Inner TowerShare). Its level goes from page to page, and to a bot that knows how to ask
/// for it; an older one would play another tower than the players (map_id is -1, "random").
const OWN_TOWER_MOD_NAME: &str = "Hyperfold.Tower";
/// What such a bot answers to `--features` (tfbot-net, tower_share.rs). An older one answers nothing there.
const OWN_TOWER_FEATURE: &str = "own-tower";
const FEATURES_WAIT: Duration = Duration::from_secs(3);

fn on_own_tower(lobby: &Lobby) -> bool {
    lobby.mods().iter().any(|m| m.name() == OWN_TOWER_MOD_NAME)
}

async fn plays_own_towers(program: &Path) -> bool {
    let asked = Command::new(program).arg("--features").env_clear().stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(FEATURES_WAIT, asked).await {
        Ok(Ok(out)) => out.status.success() && String::from_utf8_lossy(&out.stdout).split_whitespace().any(|f| f == OWN_TOWER_FEATURE),
        _ => false,
    }
}

/// The first of these variants the bot cannot play.
fn unplayable_variant(variants: &[String]) -> Option<&str> {
    let on = |name: &str| variants.iter().any(|v| v == name);
    let tournament = TOURNAMENT_VARIANTS.iter().all(|t| on(t));
    variants.iter().map(String::as_str).find(|v| !DRAWN_VARIANTS.contains(v) && !(tournament && TOURNAMENT_VARIANTS.contains(v)))
}

#[derive(Clone)]
pub(super) struct Reservation {
    pub(super) ticket: Uuid,
    pub(super) seat: usize,
    pub(super) host: SocketAddr,
    pub(super) kind: String,
    pub(super) created: Instant,
    /// How long the seat is kept for the ticket.
    pub(super) wait: Duration,
}
/// How a server bot's stay ended.
pub(super) struct Left {
    /// It took its seat.
    pub(super) seated: bool,
    /// Its seat was taken back after too long without a match: the people to tell.
    given_back: Option<Vec<String>>,
}
impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("reserved") }
}
fn filename(kind: &str) -> Result<&'static str, String> {
    match kind {
        // The ids are kept from before the bots were renamed (22/12); the file's name is the name shown.
        "lili.hammer" => Ok("sledge"), "lili.berserker" => Ok("berserk"), "lili.ricochet" => Ok("swirl"),
        "lili.warden" => Ok("warden"), "lili.oracle" => Ok("oracle"),
        _ => Err("Not installed on this server".into()),
    }
}
pub(super) fn catalogue() -> Vec<String> {
    let Some(root) = std::env::var_os("VS_BOT_ROOT").map(PathBuf::from) else { return vec![] };
    if !root.is_absolute() || !root.join("game/Content").is_dir() || !root.join("target/release/tfbot-net").is_file() { return vec![]; }
    ["lili.hammer", "lili.berserker", "lili.ricochet", "lili.oracle", "lili.warden"].into_iter()
        .filter(|id| root.join("bots").join(format!("{}.tfbot", filename(id).unwrap())).is_file())
        .map(str::to_owned).collect()
}
/// `own_towers`: the server's bot plays the leader's own tower.
fn reserve(lobby: &mut Lobby, host: SocketAddr, seat: usize, kind: &str, own_towers: bool) -> Result<Uuid, String> {
    filename(kind)?;
    if !lobby.is_host_addr(&host.to_string()) || !matches!(lobby.kind(), LobbyKind::Standard | LobbyKind::Private)
        || lobby.in_game() || lobby.is_series_lobby() || lobby.versus_busy() || lobby.players().len() != 1
        || seat >= lobby.max_players() || lobby.closed_seats().contains(&seat) || lobby.addr_on_seat(seat).is_some() {
        return Err("A server bot needs an open seat and one player".into());
    }
    let game = lobby.game_data();
    if let Some(variant) = unplayable_variant(&game.variants) {
        return Err(format!("Server bots cannot play {variant}"));
    }
    if !matches!(game.mode, LAST_MAN_STANDING_MODE | HEAD_HUNTERS_MODE) || game.map_id < -1 || lobby.mods().iter().any(|m| m.name() == super::WIDER_SET_MOD_NAME && m.data().get("IsWide").is_some_and(|v| v.eq_ignore_ascii_case("true"))) {
        return Err("Server bots play Last Man Standing or Headhunters".into());
    }
    if on_own_tower(lobby) && !own_towers {
        return Err("Server bots play the game's own towers".into());
    }
    let ticket = Uuid::new_v4();
    lobby.versus_pending = Some(Reservation { ticket, seat, host, kind: kind.into(), created: Instant::now(), wait: WAIT });
    Ok(ticket)
}
impl AppState {
    pub async fn request_versus_bot(&self, host: SocketAddr, seat: usize, kind: &str, reaction_ms: Option<i64>) -> Result<(), String> {
        if self.is_draining() { return Err("Server restarting".into()); }
        let bots = self.versus_bots.clone().ok_or("Server bots disabled")?;
        let reaction = reaction_args(reaction_ms)?;
        let root = bots.root.clone();
        let bot = root.join("bots").join(format!("{}.tfbot", filename(kind)?));
        if !root.is_absolute() || !root.join("game/Content").is_dir() || !bot.is_file() { return Err("Bot unavailable".into()); }
        let place = bots.places.clone().try_acquire_owned().map_err(|_| NO_PLACE)?;
        let program = root.join("target/release/tfbot-net");
        // Asked without holding the lobbies. A lobby that takes an own tower meanwhile is refused, as with an older bot.
        let asks = self.lobbies.lock().await.iter().any(|l| l.is_host_addr(&host.to_string()) && on_own_tower(l));
        let own_towers = asks && plays_own_towers(&program).await;
        let mut lobbies = self.lobbies.lock().await;
        let lobby = lobbies.iter_mut().find(|l| l.is_host_addr(&host.to_string())).ok_or("Only the host can add bots")?;
        let ticket = reserve(lobby, host, seat, kind, own_towers)?;
        let room = lobby.room_id();
        let port = std::env::var("PORT").ok().and_then(|s| s.parse::<u16>().ok()).unwrap_or(3000);
        let launch = Command::new(program)
            .current_dir(&root).env_clear().env("VS_BOT_TICKET", ticket.to_string())
            .args(["--join-room", &room, "--server", &format!("ws://127.0.0.1:{port}"), "--bot"]).arg(bot)
            .arg("--game-dir").arg(root.join("game"))
            .args(["--site", "hyperfold", "--start", "lobby", "--archer", "1", "--duration-secs", "86400"])
            .args(reaction)
            .args(bots.learn_args())
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn();
        let mut child = launch.map_err(|_| { lobby.versus_pending = None; "Could not start server bot" })?;
        let state = self.clone();
        tokio::spawn(async move {
            let left = state.follow_server_bot(&room, seat, ticket, bots.idle, async { let _ = child.wait().await; }).await;
            let _ = child.kill().await;
            drop(place);
            state.server_bot_left(&room, ticket, left, bots.idle).await;
        });
        Ok(())
    }

    /// From the ticket to the end of a server bot's stay: until `over` (its program ended), or until the lobby no longer wants it.
    pub(super) async fn follow_server_bot(&self, room: &str, seat: usize, ticket: Uuid, idle: Duration, over: impl Future<Output = ()>) -> Left {
        tokio::pin!(over);
        let mut peer = None;
        let mut idle_since = Instant::now();
        let mut given_back = None;
        loop {
            tokio::select! {
                _ = &mut over => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            let mut rooms = self.lobbies.lock().await;
            let Some(l) = rooms.iter_mut().find(|l| l.room_id() == room) else { break };
            if let Some(r) = &l.versus_pending {
                if r.ticket == ticket && r.created.elapsed() < r.wait { continue; }
                break;
            }
            // Not the host's address: a player who lost the connection comes back with another one.
            if !l.versus_busy() || !l.has_people() { break; }
            let Some(addr) = l.addr_on_seat(seat) else { break };
            if peer.is_none() { idle_since = Instant::now(); }
            if peer.get_or_insert(addr.clone()) != &addr { break; }
            // Never during a match. The seat goes under the same lock, so no match can start on it meanwhile.
            if l.in_game() {
                idle_since = Instant::now();
            } else if idle_since.elapsed() >= idle {
                l.remove_player_or_spectator(addr.clone());
                given_back = Some(l.players().iter().map(|p| p.addr()).collect());
                let mut clients = self.clients.lock().await;
                if let Some((_, client)) = clients.iter_mut().find(|((ipv4, _), _)| ipv4.to_string() == addr) {
                    client.room = None;
                }
                break;
            }
        }
        Left { seated: peer.is_some(), given_back }
    }

    /// Its program is stopped: the people are told, and the host may ask for a bot again.
    pub(super) async fn server_bot_left(&self, room: &str, ticket: Uuid, left: Left, idle: Duration) {
        if let Some(people) = left.given_back {
            info!("Server bot of room {room} left: no match for {} s", idle.as_secs());
            let _ = self.send_lobby_update(room.to_owned()).await;
            self.send_msg_to_addrs(&people, ServerMsg::Notice { text: idle_notice(idle) }).await;
        }
        self.forget_ticket(room, ticket).await;
    }

    pub(super) async fn forget_ticket(&self, room: &str, ticket: Uuid) {
        let mut rooms = self.lobbies.lock().await;
        if let Some(l) = rooms.iter_mut().find(|l| l.room_id() == room) {
            if l.versus_pending.as_ref().is_some_and(|r| r.ticket == ticket) { l.versus_pending = None; }
        }
    }

    /// The host's request; a refusal is shown to it in the lobby.
    pub async fn add_server_bot(&self, host: SocketAddr, seat: usize, kind: &str, reaction_ms: Option<i64>) {
        let asked = if kind == coop_bot::KIND { self.request_coop_bot(host, seat).await } else { self.request_versus_bot(host, seat, kind, reaction_ms).await };
        if let Err(err) = asked {
            warn!("{host} server bot refused: {err}");
            self.send_msg_to_addrs(&[host.to_string()], ServerMsg::Notice { text: err }).await;
        }
    }

    pub async fn join_versus_bot(&self, room: &str, addr: SocketAddr, ticket: &str) -> Result<(Lobby,String), String> {
        if !addr.ip().is_loopback() || self.is_draining() { return Err("Local server bot only".into()); }
        let mut rooms = self.lobbies.lock().await;
        Self::guard_not_in_lobby(&rooms, addr)?;
        let l = rooms.iter_mut().find(|l| l.room_id() == room).ok_or("No lobby")?;
        let r = l.versus_pending.as_ref().ok_or("No reservation")?;
        if r.created.elapsed() >= r.wait || ticket != r.ticket.to_string() || !l.is_host_addr(&r.host.to_string()) || l.players().len() != 1 {
            return Err("Invalid or expired reservation".into());
        }
        let r = l.versus_pending.take().unwrap();
        // Resolve Random once, before the bot reads the start settings. Never override an explicit tower, nor the leader's own.
        if l.game_data().map_id == -1 && !on_own_tower(l) {
            use rand::seq::SliceRandom;
            let mut game = l.game_data();
            game.map_id = *[0, 3, 10].choose(&mut rand::thread_rng()).unwrap();
            l.update_settings(l.max_players(), game, l.mods());
        }
        let name = if r.kind == coop_bot::KIND { coop_bot::NAME.to_owned() } else { filename(&r.kind)?.to_ascii_uppercase() };
        let peer = self.seat_member(l, addr, name, true, 1).await?;
        l.mark_versus_bot(&peer, r.seat, r.kind);
        Ok((l.clone(), peer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::*;
    #[test]
    fn a_bot_is_told_to_learn_only_with_a_folder() {
        let mut bots = VersusBots::new("/bots".into(), 1, DEFAULT_IDLE);
        assert!(bots.learn_args().is_empty());
        bots.learn_dir = Some("/data/learn".into());
        assert_eq!(bots.learn_args(), ["--learn-dir", "/data/learn"]);
    }
    #[test]
    fn a_server_bot_is_named_as_published() {
        let shown = |id: &str| filename(id).unwrap().to_ascii_uppercase();
        assert_eq!(["lili.hammer", "lili.berserker", "lili.ricochet", "lili.oracle", "lili.warden"].map(shown),
            ["SLEDGE", "BERSERK", "SWIRL", "ORACLE", "WARDEN"]);
        assert!(filename("lili.magpie").is_err());
    }
    #[tokio::test]
    async fn invalid_settings_expiry_and_host_departure_do_not_admit_a_peer() {
        let host = test_addr(1);
        let bot = "127.0.0.1:38005".parse().unwrap();
        let state = state_with_clients(&[host, bot]).await;
        let mut lobby = lobby_payload(LobbyKind::Standard, "vs");
        let room = state.add_lobby(&mut lobby, host, 1).await.unwrap().room_id();
        let expired = {
            let mut rooms = state.lobbies.lock().await;
            let l = &mut rooms[0];
            let mut game = l.game_data();
            game.map_id = 10;
            game.mode = 5;
            l.update_settings(4, game.clone(), vec![]);
            assert!(reserve(l, host, 1, "lili.warden", false).is_err());
            game.mode = 3;
            let own: crate::state::lobby::Mod = serde_json::from_value(serde_json::json!({"Name": "Hyperfold.Tower", "Data": {"Hash": "0", "Title": "MINE"}})).unwrap();
            l.update_settings(4, game.clone(), vec![own]);
            assert!(reserve(l, host, 1, "lili.warden", false).unwrap_err().contains("own towers"), "a bot that cannot ask for it");
            game.variants = vec!["BIG HEADS".into(), "MAX ARROWS".into()];
            l.update_settings(4, game.clone(), vec![]);
            assert!(reserve(l, host, 1, "lili.warden", false).unwrap_err().contains("MAX ARROWS"));
            game.variants.clear();
            l.update_settings(4, game, vec![]);
            l.set_seat_closed(1, true).unwrap();
            assert!(reserve(l, host, 1, "lili.warden", false).is_err());
            l.set_seat_closed(1, false).unwrap();
            let ticket = reserve(l, host, 1, "lili.warden", false).unwrap();
            assert!(l.set_seat_closed(1, true).is_err());
            l.versus_pending.as_mut().unwrap().created -= WAIT;
            ticket.to_string()
        };
        assert!(state.join_versus_bot(&room, bot, &expired).await.is_err());
        let mut rooms = state.lobbies.lock().await;
        let l = &mut rooms[0];
        assert_eq!(l.game_data().map_id, 10);
        assert_eq!(l.players().len(), 1);
        l.remove_player_or_spectator(host.to_string());
        assert!(!l.versus_busy());
    }

    #[test]
    fn idle_limit_from_the_environment() {
        assert_eq!(idle_limit(None), Duration::from_secs(300));
        assert_eq!(idle_limit(Some(" 45 ")), Duration::from_secs(45));
        assert_eq!(idle_limit(Some("0")), Duration::from_secs(300), "never a bot that leaves at once");
        assert_eq!(idle_limit(Some("soon")), Duration::from_secs(300));
        assert_eq!(idle_notice(DEFAULT_IDLE), "Server bot left, 5 min without a match");
    }

    /// A server folder whose bot only writes its arguments and its ticket down and waits.
    fn fake_root() -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("vs-bot-{}", Uuid::new_v4()));
        for dir in ["game/Content", "bots", "target/release"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("bots/warden.tfbot"), "").unwrap();
        let bin = root.join("target/release/tfbot-net");
        std::fs::write(&bin, "#!/bin/sh\necho \"$@\" > \"$2.args\"\necho \"$VS_BOT_TICKET\" > ticket.tmp && mv ticket.tmp \"$2.ticket\"\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn texts(receiver: &mut tokio::sync::mpsc::Receiver<axum_typed_websockets::Message<ServerMsg>>) -> Vec<String> {
        std::iter::from_fn(|| receiver.try_recv().ok()).filter_map(|m| match m {
            axum_typed_websockets::Message::Item(ServerMsg::Notice { text }) => Some(text),
            axum_typed_websockets::Message::Item(ServerMsg::LobbyUpdate { lobby }) => Some(format!("{} seated", lobby.players().len())),
            _ => None,
        }).collect()
    }

    #[tokio::test]
    async fn an_idle_server_bot_gives_its_place_back_and_never_during_a_match() {
        let (first, second) = (test_addr(1), test_addr(2));
        let bot = "127.0.0.1:38007".parse().unwrap();
        let root = fake_root();
        let mut state = state_with_clients(&[first, second, bot]).await;
        state.versus_bots = Some(Arc::new(VersusBots::new(root.clone(), 1, Duration::from_secs(2))));
        let places = || state.versus_bots.as_ref().unwrap().places.available_permits();
        let mut inbox = vec![];
        for (addr, name) in [(first, "one"), (second, "two")] {
            state.add_lobby(&mut lobby_payload(LobbyKind::Standard, name), addr, 1).await.unwrap();
            let (sender, receiver) = tokio::sync::mpsc::channel(64);
            state.add_connexion(addr, sender).await.unwrap();
            inbox.push(receiver);
        }
        let room = state.room_id_for(first).await.unwrap();
        // A program just written may be "busy" while another test forks.
        for _ in 0..20 {
            if state.request_versus_bot(first, 1, "lili.warden", None).await.is_ok() { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(places(), 0);
        let ticket = root.join(format!("{room}.ticket"));
        for _ in 0..100 {
            if ticket.exists() { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        state.join_versus_bot(&room, bot, std::fs::read_to_string(&ticket).unwrap().trim()).await.unwrap();
        state.lobbies.lock().await[0].set_in_game(true);

        // The only place is taken: the other host reads why.
        state.add_server_bot(second, 1, "lili.warden", None).await;
        assert_eq!(texts(&mut inbox[1]), [NO_PLACE]);

        let seated = || async { state.lobbies.lock().await[0].players().len() };
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!((seated().await, places()), (2, 0), "a match longer than the limit");
        texts(&mut inbox[0]);
        state.lobbies.lock().await[0].set_in_game(false);
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!((seated().await, places()), (2, 0), "the seat is kept between two matches");
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert_eq!((seated().await, places()), (1, 1));
        assert_eq!(texts(&mut inbox[0]), ["1 seated", "Server bot left, 2 s without a match"]);
        assert!(!state.lobbies.lock().await[0].versus_busy(), "the host may ask for a bot again");
        assert!(state.clients.lock().await[&(bot, None)].room.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// As the page sends it: without the field, with an offered time, with another one.
    #[tokio::test]
    async fn the_reaction_time_reaches_the_bot_and_only_offered_ones() {
        let root = fake_root();
        let asked = |json: &str| match serde_json::from_str(json).unwrap() {
            crate::msg::ClientMsg::AddServerBot { seat, bot, reaction_ms } => (seat, bot, reaction_ms),
            other => panic!("{other:?}"),
        };
        for (n, (field, expected)) in [("", Some("")), (r#","reaction_ms":null"#, Some("")), (r#","reaction_ms":0"#, Some("")), (r#","reaction_ms":50"#, Some(" --reaction-ms 50")), (r#","reaction_ms":100"#, Some(" --reaction-ms 100")),
            (r#","reaction_ms":75"#, None), (r#","reaction_ms":-50"#, None), (r#","reaction_ms":500"#, None)].into_iter().enumerate() {
            let (seat, bot, reaction_ms) = asked(&format!(r#"{{"AddServerBot":{{"seat":1,"bot":"lili.warden"{field}}}}}"#));
            let host = test_addr(1);
            let mut state = state_with_clients(&[host]).await;
            state.versus_bots = Some(Arc::new(VersusBots::new(root.clone(), 1, Duration::from_secs(60))));
            // A room of its own: the files of the case before would be read instead.
            let room = state.add_lobby(&mut lobby_payload(LobbyKind::Standard, &format!("vs{n}")), host, 1).await.unwrap().room_id();
            let (sender, mut inbox) = tokio::sync::mpsc::channel(64);
            state.add_connexion(host, sender).await.unwrap();
            let places = || state.versus_bots.as_ref().unwrap().places.available_permits();
            let Some(expected) = expected else {
                state.add_server_bot(host, seat, &bot, reaction_ms).await;
                assert_eq!(texts(&mut inbox), ["Reaction time: 0, 50 or 100 ms"], "case {n}");
                assert_eq!(places(), 1, "case {n}: no place taken");
                assert!(!state.lobbies.lock().await[0].versus_busy(), "case {n}: no seat reserved");
                continue;
            };
            // A program just written may be "busy" while another test forks.
            for _ in 0..20 {
                if state.request_versus_bot(host, seat, &bot, reaction_ms).await.is_ok() { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // The ticket is written after the arguments.
            let ticket = root.join(format!("{room}.ticket"));
            for _ in 0..100 {
                if ticket.exists() { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let args = std::fs::read_to_string(root.join(format!("{room}.args"))).unwrap();
            assert_eq!(args.trim_end().rsplit_once("86400").expect("the usual arguments").1, expected, "case {n}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn variants_a_server_bot_can_play() {
        let first = |v: &[&str]| unplayable_variant(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).map(str::to_owned);
        assert_eq!(first(&[]), None);
        assert_eq!(first(&DRAWN_VARIANTS), None);
        assert_eq!(first(&["SYMMETRICAL TREASURE", "BIG HEADS", "NO AUTOBALANCE"]), None);
        assert_eq!(first(&["NO AUTOBALANCE"]).as_deref(), Some("NO AUTOBALANCE"));
        assert_eq!(first(&["BIG HEADS", "SUDDEN DEATH"]).as_deref(), Some("SUDDEN DEATH"));
    }

    #[tokio::test]
    async fn a_server_bot_sits_in_headhunters_and_only_in_a_duel() {
        let (host, guest) = (test_addr(1), test_addr(2));
        let bot = "127.0.0.1:38006".parse().unwrap();
        let state = state_with_clients(&[host, guest, bot]).await;
        let mut lobby = lobby_payload(LobbyKind::Standard, "vs");
        let room = state.add_lobby(&mut lobby, host, 1).await.unwrap().room_id();
        let ticket = {
            let mut rooms = state.lobbies.lock().await;
            let l = &mut rooms[0];
            let mut game = l.game_data();
            (game.mode, game.map_id, game.variants) = (HEAD_HUNTERS_MODE, 3, vec!["BIG HEADS".into()]);
            l.update_settings(4, game, vec![]);
            reserve(l, host, 1, "lili.oracle", false).unwrap().to_string()
        };
        let (l, _) = state.join_versus_bot(&room, bot, &ticket).await.unwrap();
        assert_eq!((l.game_data().mode, l.game_data().map_id, l.players().len()), (HEAD_HUNTERS_MODE, 3, 2));
        assert!(state.join_lobby(room, guest, "GUEST".into(), true, 1).await.is_err());
        // Two people already: a third archer is not something the bot's engine plays.
        let other = state_with_clients(&[host, guest]).await;
        let mut lobby = lobby_payload(LobbyKind::Standard, "three");
        let room = other.add_lobby(&mut lobby, host, 1).await.unwrap().room_id();
        other.lobbies.lock().await[0].update_settings(4, l.game_data(), vec![]);
        other.join_lobby(room, guest, "GUEST".into(), true, 1).await.unwrap();
        assert!(reserve(&mut other.lobbies.lock().await[0], host, 2, "lili.oracle", false).is_err());
    }

    #[tokio::test]
    async fn a_bot_that_can_ask_for_the_leaders_tower_joins_and_the_tower_stays() {
        let (host, bot) = (test_addr(1), "127.0.0.1:38008".parse().unwrap());
        // What the program does when asked for its features: an older one prints its usage, another one never answers.
        for (answer, plays) in [("echo own-tower; exit 0", true), ("echo usage >&2; exit 2", false), ("echo own-towers; exit 0", false), ("exec sleep 60", false)] {
            let root = fake_root();
            let bin = root.join("target/release/tfbot-net");
            let script = std::fs::read_to_string(&bin).unwrap().replace("#!/bin/sh\n", &format!("#!/bin/sh\n[ \"$1\" = --features ] && {{ {answer}; }}\n"));
            std::fs::write(&bin, script).unwrap();
            let mut state = state_with_clients(&[host, bot]).await;
            state.versus_bots = Some(Arc::new(VersusBots::new(root.clone(), 1, Duration::from_secs(60))));
            let room = state.add_lobby(&mut lobby_payload(LobbyKind::Standard, "own"), host, 1).await.unwrap().room_id();
            {
                let l = &mut state.lobbies.lock().await[0];
                let mut game = l.game_data();
                (game.mode, game.map_id) = (LAST_MAN_STANDING_MODE, -1);
                let own: crate::state::lobby::Mod = serde_json::from_value(serde_json::json!({"Name": "Hyperfold.Tower", "Data": {"Hash": "0", "Title": "MINE"}})).unwrap();
                l.update_settings(4, game, vec![own]);
            }
            let mut asked = Err(String::new());
            // A program just written may be "busy" while another test forks.
            for _ in 0..if plays { 20 } else { 1 } {
                asked = state.request_versus_bot(host, 1, "lili.warden", None).await;
                if asked.is_ok() { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(asked.is_ok(), plays, "{answer}: {asked:?}");
            if plays {
                let ticket = state.lobbies.lock().await[0].versus_pending.as_ref().unwrap().ticket.to_string();
                let (l, _) = state.join_versus_bot(&room, bot, &ticket).await.unwrap();
                assert_eq!((l.game_data().map_id, l.mods().len()), (-1, 1), "the leader's tower, not one drawn by the server");
            } else {
                assert!(asked.unwrap_err().contains("own towers"));
                assert!(!state.lobbies.lock().await[0].versus_busy());
            }
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn private_seat_is_exclusive_and_single_use() {
        let host = test_addr(1);
        let bot = "127.0.0.1:38003".parse().unwrap();
        let other = "127.0.0.1:38004".parse().unwrap();
        let state = state_with_clients(&[host, bot, other]).await;
        let mut lobby = lobby_payload(LobbyKind::Private, "vs");
        lobby.update_settings(4, lobby.game_data(), vec![]);
        let room = state.add_lobby(&mut lobby, host, 1).await.unwrap().room_id();
        let ticket = {
            let mut rooms = state.lobbies.lock().await;
            let l = &mut rooms[0];
            assert!(reserve(l, other, 2, "lili.hammer", false).is_err());
            assert!(reserve(l, host, 2, "../hammer", false).is_err());
            assert!(reserve(l, host, 0, "lili.hammer", false).is_err());
            let t = reserve(l, host, 2, "lili.hammer", false).unwrap().to_string();
            assert!(!serde_json::to_string(l).unwrap().contains(&t));
            assert!(reserve(l, host, 1, "lili.hammer", false).is_err());
            t
        };
        assert!(state.join_lobby(room.clone(), other, "HAMMER".into(), true, 1).await.is_err());
        assert!(state.join_versus_bot(&room, other, "wrong").await.is_err());
        let (l, _) = state.join_versus_bot(&room, bot, &ticket).await.unwrap();
        assert!(matches!(l.game_data().map_id, 0 | 3 | 10));
        let p = serde_json::to_value(l.players().into_iter().find(|p| p.seat()==2).unwrap()).unwrap();
        assert_eq!(p["ServerBot"], true); assert_eq!(p["BotKind"], "lili.hammer");
        assert!(state.give_crown(host, 2).await.is_err());
        assert!(state.join_versus_bot(&room, other, &ticket).await.is_err());
    }
}
