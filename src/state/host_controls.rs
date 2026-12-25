//! Hyperfold's lobby host controls: the host tells the others it is editing the lobby settings,
//! closes or reopens empty seats, and sends away the device on a seat. Only the host of an idle
//! lobby (not in game, no series, not ranked) may use them.

use std::net::SocketAddr;

use tracing::info;

use super::{lobby::{Departure, LobbyKind}, AppState};
use crate::msg::ServerMsg;

pub const KICKED_BY_HOST_REASON: &str = "The lobby leader removed you from the lobby";
/// Hyperfold: the leader left at the end of a match, so everyone leaves.
pub const LEADER_LEFT_REASON: &str = "The lobby leader left";

impl AppState {
    async fn with_hosted_lobby<T>(
        &self,
        addr: SocketAddr,
        f: impl FnOnce(&mut super::lobby::Lobby) -> Result<T, String>,
    ) -> Result<(String, T), String> {
        let mut lobbies = self.lobbies.lock().await;
        let member = addr.to_string();
        let lobby = lobbies
            .iter_mut()
            .find(|l| l.players().iter().any(|p| p.addr() == member))
            .ok_or("Lobby not found".to_string())?;
        if !lobby.is_host_addr(&member) {
            return Err("Only the host can do that".to_string());
        }
        if lobby.kind() == LobbyKind::Ranked {
            return Err("Ranked lobbies can't change".to_string());
        }
        let value = f(lobby)?;
        Ok((lobby.room_id(), value))
    }

    /// The host opened or left its lobby settings. Returns the lobby to update.
    pub async fn set_host_editing(&self, addr: SocketAddr, editing: bool) -> Result<String, String> {
        let (room_id, ()) = self
            .with_hosted_lobby(addr, |lobby| {
                if editing && lobby.in_game() {
                    return Err("Lobby already started".to_string());
                }
                lobby.set_host_editing(editing);
                Ok(())
            })
            .await?;
        Ok(room_id)
    }

    /// The host closes or reopens an empty seat. Returns the lobby to update.
    pub async fn set_seat_closed(&self, addr: SocketAddr, seat: usize, closed: bool) -> Result<String, String> {
        let (room_id, ()) = self
            .with_hosted_lobby(addr, |lobby| {
                if lobby.in_game() || lobby.series_in_progress() {
                    return Err("Lobby already started".to_string());
                }
                lobby.set_seat_closed(seat, closed)
            })
            .await?;
        Ok(room_id)
    }

    /// The host adds a bot on a free seat, or removes one. Returns the lobby to update.
    pub async fn set_bot(&self, addr: SocketAddr, seat: usize, add: bool) -> Result<String, String> {
        self.set_device_bot(addr, seat, add, None).await
    }

    pub async fn set_device_bot(&self, addr: SocketAddr, seat: usize, add: bool, bot: Option<String>) -> Result<String, String> {
        let (room_id, ()) = self
            .with_hosted_lobby(addr, |lobby| {
                if lobby.in_game() || lobby.series_in_progress() {
                    return Err("Lobby already started".to_string());
                }
                if add { lobby.add_device_bot(seat, bot) } else { lobby.remove_bot(seat) }
            })
            .await?;
        info!("{} {} a bot on seat {}", addr, if add { "adds" } else { "removes" }, seat);
        Ok(room_id)
    }

    /// A device of the lobby adds one of its controllers (`None`) or takes it out of a seat. Returns the lobby to update.
    pub async fn set_guest(&self, addr: SocketAddr, seat: Option<usize>) -> Result<String, String> {
        let member = addr.to_string();
        let mut lobbies = self.lobbies.lock().await;
        let lobby = lobbies
            .iter_mut()
            .find(|l| l.players().iter().any(|p| p.addr() == member))
            .ok_or("Not in a lobby".to_string())?;
        if lobby.in_game() || lobby.series_in_progress() {
            return Err("Lobby already started".to_string());
        }
        match seat {
            None => lobby.add_guest(&member)?,
            Some(seat) => lobby.remove_guest(&member, seat)?,
        }
        Ok(lobby.room_id())
    }

    /// The host gives the crown to another device. Returns the lobby to update.
    pub async fn give_crown(&self, addr: SocketAddr, seat: usize) -> Result<String, String> {
        let member = addr.to_string();
        let (room_id, ()) = self
            .with_hosted_lobby(addr, |lobby| {
                if lobby.in_game() || lobby.series_in_progress() {
                    return Err("Lobby already started".to_string());
                }
                lobby.give_crown(&member, seat)
            })
            .await?;
        info!("{} gives the crown to seat {}", addr, seat);
        Ok(room_id)
    }

    /// The host makes its lobby public, private or off. Returns the lobby to update.
    pub async fn set_visibility(&self, addr: SocketAddr, visibility: String) -> Result<String, String> {
        let mut lobbies = self.lobbies.lock().await;
        let taken: std::collections::HashSet<String> = lobbies.iter().filter_map(|l| l.join_code()).collect();
        let member = addr.to_string();
        let lobby = lobbies
            .iter_mut()
            .find(|l| l.players().iter().any(|p| p.addr() == member))
            .ok_or("Lobby not found".to_string())?;
        if !lobby.is_host_addr(&member) {
            return Err("Only the host can do that".to_string());
        }
        lobby.set_visibility(&visibility, || super::codes::generate_join_code(&taken))?;
        info!("{} makes its lobby {}", addr, lobby.visibility());
        Ok(lobby.room_id())
    }

    /// The host asks for a new code, or gives one. Returns the lobby to update.
    pub async fn set_join_code(&self, addr: SocketAddr, code: Option<String>) -> Result<String, String> {
        let mut lobbies = self.lobbies.lock().await;
        let taken: std::collections::HashSet<String> = lobbies.iter().filter_map(|l| l.join_code()).collect();
        let code = match code {
            Some(code) => {
                let code = super::codes::normalize_code(&code);
                if !super::codes::is_valid_code(&code) {
                    return Err("Codes use 5 letters or digits, without I, O, 0 or 1".to_string());
                }
                if taken.contains(&code) {
                    return Err("That code is taken".to_string());
                }
                code
            }
            None => super::codes::generate_join_code(&taken),
        };
        let member = addr.to_string();
        let lobby = lobbies
            .iter_mut()
            .find(|l| l.players().iter().any(|p| p.addr() == member))
            .ok_or("Lobby not found".to_string())?;
        if !lobby.is_host_addr(&member) {
            return Err("Only the host can do that".to_string());
        }
        if !matches!(lobby.kind(), LobbyKind::Standard | LobbyKind::Private) {
            return Err("This lobby has no code".to_string());
        }
        lobby.set_join_code(code)?;
        info!("{} gives its lobby a new code", addr);
        Ok(lobby.room_id())
    }

    /// The host sends away the device on a seat (its every local player). Returns the lobbies to
    /// update.
    pub async fn kick_seat(&self, addr: SocketAddr, seat: usize) -> Result<Vec<String>, String> {
        let (_, target) = self
            .with_hosted_lobby(addr, |lobby| {
                if lobby.in_game() || lobby.series_in_progress() {
                    return Err("Lobby already started".to_string());
                }
                let target = lobby.addr_on_seat(seat).ok_or(format!("Nobody on seat {}", seat))?;
                if target == addr.to_string() {
                    return Err("The host can't kick itself".to_string());
                }
                Ok(target)
            })
            .await?;
        let target_addr: SocketAddr = target.parse().map_err(|_| "Bad seat address".to_string())?;
        info!("{} kicks seat {} ({})", addr, seat, target);
        let room_ids = self.remove_from_lobby(target_addr, Departure::Left).await?;
        self.remove_away(&target).await;   // no connection any more: its client goes too
        self.send_msg_to_addrs(
            &[target],
            ServerMsg::KickedFromLobby { reason: KICKED_BY_HOST_REASON.to_string() },
        )
        .await;
        self.purge_lobby_async().await;
        Ok(room_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::lobby::LobbyKind;

    async fn two_in_a_lobby() -> (super::AppState, std::net::SocketAddr, std::net::SocketAddr, String) {
        let host = test_addr(1);
        let guest = test_addr(2);
        let state = state_with_clients(&[host, guest]).await;
        let mut payload = lobby_payload(LobbyKind::Standard, "room-1");
        let created = state.add_lobby(&mut payload, host, 1).await.unwrap();
        state
            .join_lobby(created.room_id(), guest, "guest".to_string(), true, 1)
            .await
            .unwrap();
        (state, host, guest, created.room_id())
    }

    async fn lobby(state: &super::AppState, room_id: &str) -> super::super::lobby::Lobby {
        state.lobbies.lock().await.iter().find(|l| l.room_id() == room_id).unwrap().clone()
    }

    #[tokio::test]
    async fn host_archer_select_ends_the_vote_for_everyone() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        {
            let mut lobbies = state.lobbies.lock().await;
            let l = lobbies.iter_mut().find(|l| l.room_id() == room).unwrap();
            l.initialize_end_game_choice();
        }
        // A guest's choice alone waits for the others.
        state.archer_select_choice_lobby(guest).await.unwrap();
        state.resolve_end_game(room.clone(), false).await;
        assert!(lobby(&state, &room).await.end_game_choice().is_some_and(|v| !v.is_empty()), "a guest alone does not decide");
        // The host's ARCHER SELECT decides for everyone (Hyperfold, 09/12).
        state.archer_select_choice_lobby(host).await.unwrap();
        state.resolve_end_game(room.clone(), false).await;
        let l = lobby(&state, &room).await;
        assert!(l.end_game_choice().is_some_and(|v| v.is_empty()), "the vote was resolved and reset");
        assert!(!l.in_game());
    }

    #[tokio::test]
    async fn leader_leaving_at_match_end_takes_everyone() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        // Before a match: the crown passes on (the guest stays).
        state.remove_from_lobby(host, super::super::lobby::Departure::Left).await.unwrap();
        assert!(lobby(&state, &room).await.is_host_addr(&guest.to_string()));
        // At a match end (the vote open): the leader leaving takes the others out.
        let (state, host, guest, room) = two_in_a_lobby().await;
        {
            let mut lobbies = state.lobbies.lock().await;
            lobbies.iter_mut().find(|l| l.room_id() == room).unwrap().initialize_end_game_choice();
        }
        state.countdowns.end_game.start(&room).await;
        state.remove_from_lobby(host, super::super::lobby::Departure::Left).await.unwrap();
        let gone = state.lobbies.lock().await.iter().find(|l| l.room_id() == room).map(|l| l.has_member(&guest.to_string()));
        assert_ne!(gone, Some(true), "the guest left with the leader");
    }

    #[tokio::test]
    async fn crown_is_given_and_passed_on() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        let guest_seat = lobby(&state, &room).await.players().iter().find(|p| p.addr() == guest.to_string()).unwrap().seat();
        assert!(state.give_crown(guest, 0).await.is_err(), "only the host");
        state.give_crown(host, guest_seat).await.unwrap();
        let l = lobby(&state, &room).await;
        assert!(l.is_host_addr(&guest.to_string()) && !l.is_host_addr(&host.to_string()));
        // The new host leaves: the crown comes back to the other device.
        state.remove_from_lobby(guest, super::super::lobby::Departure::Left).await.unwrap();
        assert!(lobby(&state, &room).await.is_host_addr(&host.to_string()));
    }

    #[tokio::test]
    async fn host_editing_is_shared_and_host_only() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        assert!(state.set_host_editing(guest, true).await.is_err());
        state.set_host_editing(host, true).await.unwrap();
        assert!(lobby(&state, &room).await.host_editing());
        let json = serde_json::to_string(&lobby(&state, &room).await).unwrap();
        assert!(json.contains("\"HostEditing\":true"), "{json}");
        state.set_host_editing(host, false).await.unwrap();
        assert!(!lobby(&state, &room).await.host_editing());
    }

    #[tokio::test]
    async fn closed_seat_is_skipped_and_reopened() {
        let host = test_addr(1);
        let guest = test_addr(2);
        let state = state_with_clients(&[host, guest]).await;
        let mut payload = lobby_payload(LobbyKind::Standard, "room-1");
        let created = state.add_lobby(&mut payload, host, 1).await.unwrap();
        let room = created.room_id();
        // Seat 0 is the host's: can't close it.
        assert!(state.set_seat_closed(host, 0, true).await.is_err());
        state.set_seat_closed(host, 1, true).await.unwrap();
        let before = lobby(&state, &room).await;
        assert_eq!(before.closed_seats(), &[1]);
        assert_eq!(before.free_seats(), before.max_players() - 2);
        state.join_lobby(room.clone(), guest, "guest".to_string(), true, 1).await.unwrap();
        let after = lobby(&state, &room).await;
        let seat = after.players().iter().find(|p| p.addr() == guest.to_string()).unwrap().seat();
        assert_eq!(seat, 2, "the guest sits past the closed seat");
        state.set_seat_closed(host, 1, false).await.unwrap();
        assert!(lobby(&state, &room).await.closed_seats().is_empty());
    }

    #[tokio::test]
    async fn host_adds_and_removes_bots() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        assert!(state.set_bot(guest, 2, true).await.is_err(), "only the host");
        assert!(state.set_device_bot(host, 2, true, Some("../bad".into())).await.is_err());
        state.set_device_bot(host, 2, true, Some("lili.hammer".into())).await.unwrap();
        state.set_bot(host, 3, true).await.unwrap();
        assert!(state.set_bot(host, 3, true).await.is_err(), "seat taken");
        let l = lobby(&state, &room).await;
        let bots: Vec<_> = l.players().into_iter().filter(|p| p.name() == "BOT").collect();
        assert_eq!(bots.len(), 2);
        let wire = serde_json::to_value(&bots[0]).unwrap();
        assert_eq!(wire["BotKind"], "lili.hammer");
        assert_eq!(wire["ServerBot"], false);
        assert!(bots.iter().all(|b| b.addr() == host.to_string() && b.is_guest()));
        assert_eq!(bots.iter().map(|b| b.local_index()).collect::<Vec<_>>(), vec![1, 2]);
        assert!(state.set_bot(host, 1, false).await.is_err(), "not a bot");
        state.set_bot(host, 2, false).await.unwrap();
        let l = lobby(&state, &room).await;
        let left: Vec<_> = l.players().into_iter().filter(|p| p.name() == "BOT").collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].seat(), 3);
        assert_eq!(left[0].local_index(), 1, "renumbered");
    }

    #[tokio::test]
    async fn any_device_adds_its_other_controllers() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        assert!(state.set_guest(test_addr(9), None).await.is_err(), "not in the lobby");
        state.set_bot(host, 3, true).await.unwrap();
        state.set_guest(guest, None).await.unwrap();
        assert!(state.set_guest(guest, None).await.is_err(), "no seat left");
        let l = lobby(&state, &room).await;
        let own: Vec<_> = l.players().into_iter().filter(|p| p.addr() == guest.to_string()).collect();
        assert_eq!(own.iter().map(|p| (p.seat(), p.local_index(), p.is_bot())).collect::<Vec<_>>(), vec![(1, 0, false), (2, 1, false)]);
        assert!(own.iter().all(|p| !p.is_host() && !p.ready()));
        assert!(state.set_guest(host, Some(2)).await.is_err(), "another device's controller");
        assert!(state.set_guest(host, Some(3)).await.is_err(), "a bot is not a controller");
        assert!(state.set_guest(guest, Some(1)).await.is_err(), "the device's first player leaves the lobby instead");
        state.set_guest(guest, Some(2)).await.unwrap();
        assert_eq!(lobby(&state, &room).await.players().len(), 3);
    }

    #[tokio::test]
    async fn controllers_and_bots_of_the_host_keep_their_order() {
        let host = test_addr(1);
        let state = state_with_clients(&[host]).await;
        let room = state.add_lobby(&mut lobby_payload(LobbyKind::Standard, "room-1"), host, 1).await.unwrap().room_id();
        state.set_visibility(host, "private".to_string()).await.unwrap();   // the lobbies Hyperfold opens are private
        assert_eq!(lobby(&state, &room).await.kind(), LobbyKind::Private);
        state.set_guest(host, None).await.unwrap();
        state.set_bot(host, 2, true).await.unwrap();
        state.set_guest(host, None).await.unwrap();
        state.set_guest(host, Some(1)).await.unwrap();
        let mut left: Vec<_> = lobby(&state, &room).await.players().into_iter().map(|p| (p.local_index(), p.seat(), p.is_bot())).collect();
        left.sort();
        assert_eq!(left, vec![(0, 0, false), (1, 2, true), (2, 3, false)]);
    }

    #[tokio::test]
    async fn host_kicks_a_seat_but_not_itself() {
        let (state, host, guest, room) = two_in_a_lobby().await;
        assert!(state.kick_seat(guest, 0).await.is_err(), "only the host");
        assert!(state.kick_seat(host, 0).await.is_err(), "not itself");
        let seat = lobby(&state, &room).await.players().iter().find(|p| p.addr() == guest.to_string()).unwrap().seat();
        state.kick_seat(host, seat).await.unwrap();
        let after = lobby(&state, &room).await;
        assert_eq!(after.players().len(), 1);
        assert!(after.players()[0].is_host());
    }
}
