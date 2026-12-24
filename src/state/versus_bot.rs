//! Opt-in unranked duels. No client-supplied path, command, address or download.
use super::{lobby::{Lobby, LobbyKind}, AppState};
use std::{net::SocketAddr, path::PathBuf, process::Stdio, time::{Duration, Instant}};
use tokio::{process::Command, sync::Semaphore};
use uuid::Uuid;

static CAPACITY: Semaphore = Semaphore::const_new(2);
const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub(super) struct Reservation {
    ticket: Uuid,
    seat: usize,
    host: SocketAddr,
    kind: String,
    created: Instant,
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
fn reserve(lobby: &mut Lobby, host: SocketAddr, seat: usize, kind: &str) -> Result<Uuid, String> {
    filename(kind)?;
    if !lobby.is_host_addr(&host.to_string()) || !matches!(lobby.kind(), LobbyKind::Standard | LobbyKind::Private)
        || lobby.in_game() || lobby.is_series_lobby() || lobby.versus_busy() || lobby.players().len() != 1
        || seat >= lobby.max_players() || lobby.closed_seats().contains(&seat) || lobby.addr_on_seat(seat).is_some() {
        return Err("An open seat in an idle solo-hosted Versus lobby is required".into());
    }
    let game = lobby.game_data();
    if game.mode != 3 || game.map_id < -1 || !game.variants.is_empty() || lobby.mods().iter().any(|m| m.name() == super::WIDER_SET_MOD_NAME && m.data().get("IsWide").is_some_and(|v| v.eq_ignore_ascii_case("true"))) {
        return Err("Choose a standard Last Man Standing tower without variants".into());
    }
    let ticket = Uuid::new_v4();
    lobby.versus_pending = Some(Reservation { ticket, seat, host, kind: kind.into(), created: Instant::now() });
    Ok(ticket)
}
impl AppState {
    pub async fn request_versus_bot(&self, host: SocketAddr, seat: usize, kind: &str) -> Result<(), String> {
        if self.is_draining() { return Err("Server restarting".into()); }
        let root = PathBuf::from(std::env::var_os("VS_BOT_ROOT").ok_or("Server bots disabled")?);
        let bot = root.join("bots").join(format!("{}.tfbot", filename(kind)?));
        if !root.is_absolute() || !root.join("game/Content").is_dir() || !bot.is_file() { return Err("Bot unavailable".into()); }
        let permit = CAPACITY.try_acquire().map_err(|_| "All server bots busy")?;
        let mut lobbies = self.lobbies.lock().await;
        let lobby = lobbies.iter_mut().find(|l| l.is_host_addr(&host.to_string())).ok_or("Only the host can add bots")?;
        let ticket = reserve(lobby, host, seat, kind)?;
        let room = lobby.room_id();
        let port = std::env::var("PORT").ok().and_then(|s| s.parse::<u16>().ok()).unwrap_or(3000);
        let launch = Command::new(root.join("target/release/tfbot-net"))
            .current_dir(&root).env_clear().env("VS_BOT_TICKET", ticket.to_string())
            .args(["--join-room", &room, "--server", &format!("ws://127.0.0.1:{port}"), "--bot"]).arg(bot)
            .arg("--game-dir").arg(root.join("game"))
            .args(["--site", "hyperfold", "--start", "lobby", "--archer", "1", "--duration-secs", "3600"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn();
        let mut child = launch.map_err(|_| { lobby.versus_pending = None; "Could not start server bot" })?;
        let state = self.clone();
        tokio::spawn(async move {
            let _slot = permit;
            let mut peer = None;
            loop {
                tokio::select! {
                    _ = child.wait() => break,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                let rooms = state.lobbies.lock().await;
                let Some(l) = rooms.iter().find(|l| l.room_id() == room) else { break };
                if let Some(r) = &l.versus_pending {
                    if r.ticket == ticket && r.created.elapsed() < WAIT { continue; }
                    break;
                }
                // Not the host's address: a player who lost the connection comes back with another one.
                if !l.versus_busy() || !l.has_people() { break; }
                let Some(addr) = l.addr_on_seat(seat) else { break };
                if peer.get_or_insert(addr.clone()) != &addr { break; }
            }
            let _ = child.kill().await;
            let mut rooms = state.lobbies.lock().await;
            if let Some(l) = rooms.iter_mut().find(|l| l.room_id() == room) {
                if l.versus_pending.as_ref().is_some_and(|r| r.ticket == ticket) { l.versus_pending = None; }
            }
        });
        Ok(())
    }

    pub async fn join_versus_bot(&self, room: &str, addr: SocketAddr, ticket: &str) -> Result<(Lobby,String), String> {
        if !addr.ip().is_loopback() || self.is_draining() { return Err("Local server bot only".into()); }
        let mut rooms = self.lobbies.lock().await;
        Self::guard_not_in_lobby(&rooms, addr)?;
        let l = rooms.iter_mut().find(|l| l.room_id() == room).ok_or("No lobby")?;
        let r = l.versus_pending.as_ref().ok_or("No reservation")?;
        if r.created.elapsed() >= WAIT || ticket != r.ticket.to_string() || !l.is_host_addr(&r.host.to_string()) || l.players().len() != 1 {
            return Err("Invalid or expired reservation".into());
        }
        let r = l.versus_pending.take().unwrap();
        // Resolve Random once, before the bot reads the start settings. Never override an explicit tower.
        if l.game_data().map_id == -1 {
            use rand::seq::SliceRandom;
            let mut game = l.game_data();
            game.map_id = *[0, 3, 10].choose(&mut rand::thread_rng()).unwrap();
            l.update_settings(l.max_players(), game, l.mods());
        }
        let name = filename(&r.kind)?.to_ascii_uppercase();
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
            game.mode = 4;
            l.update_settings(4, game.clone(), vec![]);
            assert!(reserve(l, host, 1, "lili.warden").is_err());
            game.mode = 3;
            game.variants.push("custom".into());
            l.update_settings(4, game.clone(), vec![]);
            assert!(reserve(l, host, 1, "lili.warden").is_err());
            game.variants.clear();
            l.update_settings(4, game, vec![]);
            l.set_seat_closed(1, true).unwrap();
            assert!(reserve(l, host, 1, "lili.warden").is_err());
            l.set_seat_closed(1, false).unwrap();
            let ticket = reserve(l, host, 1, "lili.warden").unwrap();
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
            assert!(reserve(l, other, 2, "lili.hammer").is_err());
            assert!(reserve(l, host, 2, "../hammer").is_err());
            assert!(reserve(l, host, 0, "lili.hammer").is_err());
            let t = reserve(l, host, 2, "lili.hammer").unwrap().to_string();
            assert!(!serde_json::to_string(l).unwrap().contains(&t));
            assert!(reserve(l, host, 1, "lili.hammer").is_err());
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
