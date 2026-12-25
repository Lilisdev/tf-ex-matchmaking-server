//! Hyperfold (user, 24/12): a player whose connection drops in a match keeps its seat. The others wait; it comes back to
//! the same match (`ResumeLobby`); from 15 s on, the players present may vote it out. With nobody but the server's
//! bot there, the server waits one minute, then removes it.
//! In a lobby with other people (a phone's page in the background) the seat is kept one minute, its archer unlocked:
//! the match does not start without it, and the leader may still kick it.
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use tracing::info;

use super::{
    lobby::{Departure, Lobby, LobbyKind},
    AppState,
};
use crate::{extensions::clients::ClientsExts, msg::ServerMsg};

pub const VOTE_AFTER: Duration = Duration::from_secs(15);
pub const ALONE_FOR: Duration = Duration::from_secs(60);
pub const LOBBY_FOR: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct Away {
    pub addr: String,
    pub since: Instant,
    /// Lost during the match, not in the lobby.
    pub in_match: bool,
}

impl AppState {
    /// The connection of `addr` is gone, without a goodbye. True: its seat is kept, and so is its client.
    pub async fn keep_seat(&self, addr: SocketAddr) -> bool {
        let member = addr.to_string();
        let known = self.clients.get_client(addr).await.is_some_and(|c| c.player_id.is_some());
        let mut lobbies = self.lobbies.lock().await;
        let Some(lobby) = lobbies.iter_mut().find(|l| l.has_member(&member)) else { return false };
        if !known || lobby.kind() == LobbyKind::Ranked || !lobby.mark_away(&member) {
            return false;
        }
        let room = lobby.room_id();
        let waiting_in_lobby = !lobby.in_game();
        drop(lobbies);
        info!("Seat of {} kept in room {}", member, room);
        if waiting_in_lobby {
            let _ = self.send_lobby_update(room).await;   // the others see its archer unlocked
        }
        true
    }

    /// The same player, on a new connection, takes its seat back: same Steam account or player id, and the peer id only
    /// the devices of that lobby know.
    pub async fn resume_lobby(&self, addr: SocketAddr, room_id: &str, room_peer_id: &str, in_lobby: bool) -> Result<Lobby, String> {
        let mut lobbies = self.lobbies.lock().await;
        let mut clients = self.clients.lock().await;
        let lobby = lobbies.iter_mut().find(|l| l.room_id() == room_id && l.in_game() != in_lobby).ok_or("Over, or started")?;
        let old = lobby.addr_of_person(room_peer_id).ok_or("The seat is gone")?;
        let is = |key: &(SocketAddr, Option<SocketAddr>), a: &str| key.0.to_string() == a || key.1.is_some_and(|x| x.to_string() == a);
        let new = addr.to_string();
        let id_of = |a: &str| clients.iter().find(|(k, _)| is(k, a)).and_then(|(_, c)| c.player_id.clone());
        if old != new && (id_of(&new).is_none() || id_of(&new) != id_of(&old)) {
            return Err("Another player's seat".into());
        }
        if old != new {
            let room = clients.iter_mut().find(|(k, _)| is(k, &old)).and_then(|(_, c)| c.room.take());
            let key = clients.keys().find(|k| is(k, &old)).cloned();
            if let Some(key) = key {
                clients.remove(&key);
            }
            let client = clients.iter_mut().find(|(k, _)| is(k, &new)).map(|(_, c)| c).ok_or("Client not found")?;
            client.room = room;
            lobby.move_member(&old, &new);
        }
        lobby.back(&new);
        info!("{} is back in room {}", new, room_id);
        Ok(lobby.clone())
    }

    /// A player present votes `seat` out of the match. Some: the vote is decided (the room, for the lobby update).
    pub async fn vote_out(&self, addr: SocketAddr, seat: usize) -> Result<Option<String>, String> {
        let voter = addr.to_string();
        let (room, target, peer, others) = {
            let mut lobbies = self.lobbies.lock().await;
            let lobby = lobbies.iter_mut().find(|l| l.has_member(&voter)).ok_or("Lobby not found")?;
            let target = lobby.addr_on_seat(seat).ok_or("Nobody on this seat")?;
            if !lobby.vote_out(&voter, &target)? {
                return Ok(None);
            }
            let peer = lobby.players().iter().find(|p| p.addr() == target).map(|p| p.room_peer_id()).unwrap_or_default();
            let others: Vec<String> = lobby.players().iter().map(|p| p.addr()).filter(|a| *a != target).collect();
            (lobby.room_id(), target, peer, others)
        };
        info!("{} voted out of room {}", target, room);
        self.send_msg_to_addrs(&others, ServerMsg::SeatVotedOut { seat, room_peer_id: peer }).await;
        self.send_msg_to_addrs(&[target.clone()], ServerMsg::KickedFromLobby { reason: "THE OTHER PLAYERS VOTED TO REMOVE YOU".into() }).await;
        self.remove_away(&target).await;
        Ok(Some(room))
    }

    /// Every few seconds: the seats nobody waits for any more.
    pub async fn away_tick(&self) {
        let gone: Vec<(String, String)> = {
            let lobbies = self.lobbies.lock().await;
            lobbies.iter().flat_map(|l| l.no_longer_awaited().into_iter().map(|a| (l.room_id(), a))).collect()
        };
        for (room, addr) in gone {
            info!("{} did not come back to room {}", addr, room);
            self.remove_away(&addr).await;
            let _ = self.send_lobby_update(room).await;
        }
        self.purge_lobby_async().await;
    }

    /// The player on `addr` starts something else: the seats it left behind go at once.
    pub async fn release_away_of(&self, addr: SocketAddr) {
        let Some(id) = self.clients.get_client(addr).await.and_then(|c| c.player_id) else { return };
        let away: Vec<String> = self.lobbies.lock().await.iter().flat_map(|l| l.away_addrs()).collect();
        for old in away.into_iter().filter(|a| *a != addr.to_string()) {
            let Ok(at) = old.parse::<SocketAddr>() else { continue };
            if self.clients.get_client(at).await.and_then(|c| c.player_id).as_deref() == Some(id.as_str()) {
                let room = self.lobbies.lock().await.iter().find(|l| l.has_member(&old)).map(|l| l.room_id());
                self.remove_away(&old).await;
                if let Some(room) = room {
                    let _ = self.send_lobby_update(room).await;   // those who wait are told
                }
            }
        }
    }

    pub(super) async fn remove_away(&self, addr: &str) {
        let Ok(at) = addr.parse::<SocketAddr>() else { return };
        let _ = Box::pin(self.remove_from_lobby(at, Departure::Disconnected)).await;
        // A player voted out may still be connected: only a client without a connection goes.
        if !self.connections.lock().await.contains_key(&at) {
            self.clients.clone().remove_client(at).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::*;

    async fn playing(n: u8) -> (AppState, Vec<SocketAddr>, String) {
        let addrs: Vec<SocketAddr> = (1..=n).map(test_addr).collect();
        let state = state_with_clients(&addrs).await;
        for (i, a) in addrs.iter().enumerate() {
            identify(&state, *a, &format!("steam:{i}")).await;
        }
        let mut payload = lobby_payload(LobbyKind::Standard, "room-1");
        let room = state.add_lobby(&mut payload, addrs[0], 1).await.unwrap().room_id();
        for a in &addrs[1..] {
            state.join_lobby(room.clone(), *a, "guest".into(), true, 1).await.unwrap();
        }
        state.lobbies.lock().await[0].set_in_game(true);
        (state, addrs, room)
    }

    async fn identify(state: &AppState, addr: SocketAddr, id: &str) {
        state.clients.lock().await.get_mut(&(addr, None)).unwrap().player_id = Some(id.into());
    }

    async fn connect(state: &AppState, n: u8, id: &str) -> SocketAddr {
        let addr = test_addr(n);
        state.clients.lock().await.insert((addr, None), crate::state::client::Client::new(Default::default()));
        identify(state, addr, id).await;
        addr
    }

    async fn peer(state: &AppState, addr: SocketAddr) -> String {
        state.lobbies.lock().await[0].players().iter().find(|p| p.addr() == addr.to_string()).unwrap().room_peer_id()
    }

    async fn seated(state: &AppState) -> usize {
        state.lobbies.lock().await.first().map_or(0, |l| l.players().len())
    }

    /// As `playing`, still in the lobby.
    async fn waiting(n: u8) -> (AppState, Vec<SocketAddr>, String) {
        let (state, addrs, room) = playing(n).await;
        state.lobbies.lock().await[0].set_in_game(false);
        state.lobbies.lock().await[0].set_all_ready();
        (state, addrs, room)
    }

    async fn older(state: &AppState, secs: u64) {
        state.lobbies.lock().await[0].age_away(Duration::from_secs(secs));
    }

    #[tokio::test]
    async fn a_lost_player_comes_back_to_its_seat() {
        let (state, a, room) = playing(2).await;
        let id = peer(&state, a[1]).await;
        assert!(state.keep_seat(a[1]).await);
        older(&state, 600).await;
        state.away_tick().await;
        assert_eq!(seated(&state).await, 2, "somebody waits: no limit but the vote");
        let new = connect(&state, 9, "steam:1").await;
        let lobby = state.resume_lobby(new, &room, &id, false).await.unwrap();
        let player = lobby.players().iter().find(|p| p.room_peer_id() == id).unwrap().clone();
        assert_eq!(player.addr(), new.to_string());
        assert!(lobby.away_addrs().is_empty());
        assert!(state.clients.get_client_by_room_peer(room, id).await.is_some(), "its signalling is let in again");
        assert!(state.clients.get_client(a[1]).await.is_none(), "the old connection is forgotten");
    }

    #[tokio::test]
    async fn nobody_else_takes_the_seat() {
        let (state, a, room) = playing(2).await;
        let id = peer(&state, a[1]).await;
        state.keep_seat(a[1]).await;
        let other = connect(&state, 9, "steam:7").await;
        assert!(state.resume_lobby(other, &room, &id, false).await.is_err());
        let same = connect(&state, 8, "steam:1").await;
        assert!(state.resume_lobby(same, &room, "not-its-peer", false).await.is_err());
        assert!(state.resume_lobby(same, &room, &id, false).await.is_ok());
    }

    #[tokio::test]
    async fn the_vote_opens_after_fifteen_seconds_and_takes_a_majority() {
        let (state, a, _) = playing(3).await;
        state.keep_seat(a[2]).await;
        assert!(state.vote_out(a[0], 2).await.is_err(), "too early");
        older(&state, 16).await;
        assert_eq!(state.vote_out(a[0], 2).await.unwrap(), None, "one of two");
        assert_eq!(state.vote_out(a[0], 2).await.unwrap(), None, "a vote counts once");
        assert_eq!(seated(&state).await, 3);
        assert!(state.vote_out(a[1], 2).await.unwrap().is_some());
        assert_eq!(seated(&state).await, 2);
    }

    #[tokio::test]
    async fn alone_with_nobody_waiting_the_seat_lasts_a_minute() {
        let (state, a, _) = playing(2).await;
        state.keep_seat(a[0]).await;
        state.keep_seat(a[1]).await;
        older(&state, 50).await;
        state.away_tick().await;
        assert_eq!(seated(&state).await, 2);
        older(&state, 11).await;
        state.away_tick().await;
        assert_eq!(seated(&state).await, 0);
        assert!(state.clients.lock().await.is_empty());
    }

    #[tokio::test]
    async fn in_a_lobby_the_seat_is_kept_a_minute_and_unlocked() {
        let (state, a, room) = waiting(2).await;
        let id = peer(&state, a[1]).await;
        assert!(state.keep_seat(a[1]).await);
        let ready: Vec<bool> = state.lobbies.lock().await[0].players().iter().map(|p| p.ready()).collect();
        assert_eq!(ready, vec![true, false], "only the lost one is unlocked");
        assert_eq!(state.start_lobby(a[0]).await.unwrap_err(), "Waiting for a player to come back");
        older(&state, 50).await;
        state.away_tick().await;
        assert_eq!(seated(&state).await, 2);
        let new = connect(&state, 9, "steam:1").await;
        assert!(state.resume_lobby(new, &room, &id, false).await.is_err(), "there is no match to go back to");
        let lobby = state.resume_lobby(new, &room, &id, true).await.unwrap();
        assert!(lobby.away_addrs().is_empty());
        assert_eq!(lobby.players().iter().find(|p| p.room_peer_id() == id).unwrap().addr(), new.to_string());
    }

    #[tokio::test]
    async fn in_a_lobby_nobody_waits_longer_than_a_minute() {
        let (state, a, _) = waiting(2).await;
        state.keep_seat(a[1]).await;
        older(&state, 61).await;
        state.away_tick().await;
        assert_eq!(seated(&state).await, 1);
        assert!(state.clients.get_client(a[1]).await.is_none());
    }

    #[tokio::test]
    async fn the_leader_comes_back_as_the_leader() {
        let (state, a, room) = waiting(2).await;
        let id = peer(&state, a[0]).await;
        assert!(state.keep_seat(a[0]).await);
        let new = connect(&state, 9, "steam:0").await;
        let lobby = state.resume_lobby(new, &room, &id, true).await.unwrap();
        assert!(lobby.is_host_addr(&new.to_string()));
    }

    #[tokio::test]
    async fn alone_in_a_lobby_or_in_quick_play_a_lost_player_leaves_as_before() {
        let (state, a, _) = waiting(1).await;
        assert!(!state.keep_seat(a[0]).await, "its page makes the lobby again");
        let (state, a, _) = waiting(2).await;
        state.lobbies.lock().await[0].set_quick_play_kind();
        assert!(!state.keep_seat(a[1]).await);
    }

    #[tokio::test]
    async fn the_leader_kicks_a_player_who_is_away() {
        let (state, a, _) = waiting(2).await;
        state.keep_seat(a[1]).await;
        state.kick_seat(a[0], 1).await.unwrap();
        assert_eq!(seated(&state).await, 1);
        assert!(state.clients.get_client(a[1]).await.is_none(), "nothing is left of its old connection");
    }

    #[tokio::test]
    async fn lost_in_a_match_that_ended_it_does_not_wait_in_the_lobby() {
        let (state, a, _) = playing(2).await;
        state.keep_seat(a[1]).await;
        state.lobbies.lock().await[0].set_in_game(false);
        state.away_tick().await;
        assert_eq!(seated(&state).await, 1);
    }

    #[tokio::test]
    async fn starting_something_else_gives_the_seat_up() {
        let (state, a, _) = playing(2).await;
        state.keep_seat(a[1]).await;
        let new = connect(&state, 9, "steam:1").await;
        let (sender, mut told) = tokio::sync::mpsc::channel(8);
        state.connections.lock().await.insert(a[0], sender);
        state.release_away_of(new).await;
        assert_eq!(seated(&state).await, 1);
        let Ok(axum_typed_websockets::Message::Item(ServerMsg::LobbyUpdate { lobby })) = told.try_recv() else { panic!("the one who waits is not told") };
        assert_eq!(lobby.players().len(), 1);
    }
}
