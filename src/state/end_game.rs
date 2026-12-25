use metrics::{counter, histogram};
use tracing::info;

use crate::{
    constants::{END_GAME_CHOICE_SECONDS, RANKED_END_GAME_CHOICE_SECONDS},
    msg::ServerMsg,
    state::lobby::{EndGameChoice, LobbyKind},
    telemetry,
};

use super::AppState;

impl AppState {
    pub async fn initialize_end_game_choice(&self, room_id: String) -> Result<(), String> {
        let mut lobbies = self.lobbies.lock().await;

        let lobby = lobbies
            .iter_mut()
            .find(|lobby| lobby.room_id() == room_id)
            .ok_or("Lobby not found".to_string())?;

        if lobby.is_full() && lobby.end_game_choice().is_none() {
            lobby.initialize_end_game_choice();
        }

        Ok(())
    }

    pub async fn end_game_action(&self, room_id: String) {
        self.resolve_end_game(room_id, false).await;
    }

    pub async fn start_end_game_countdown(&self, room_id: String) {
        let Some(generation) = self.countdowns.end_game.start_if_idle(&room_id).await else {
            return;
        };

        let (choice_secs, bot_voted) = {
            let mut lobbies = self.lobbies.lock().await;

            match lobbies.iter_mut().find(|l| l.room_id() == room_id) {
                Some(lobby) => {
                    counter!(telemetry::MATCHES_ENDED_TOTAL, "kind" => telemetry::kind_label(lobby.kind()))
                        .increment(1);

                    if let Some(secs) = lobby.take_match_duration_secs() {
                        histogram!(telemetry::MATCH_DURATION_SECONDS).record(secs);
                    }

                    let secs = if lobby.kind() == LobbyKind::Ranked {
                        RANKED_END_GAME_CHOICE_SECONDS
                    } else {
                        END_GAME_CHOICE_SECONDS
                    };
                    (secs, lobby.rematch_server_bots())
                }
                None => (END_GAME_CHOICE_SECONDS, false),
            }
        };

        if bot_voted {
            let _ = self.send_lobby_update(room_id.clone()).await;
        }

        info!(
            "End game choice window open for room {} ({}s)",
            room_id, choice_secs
        );

        let state = self.clone();

        tokio::spawn(async move {
            if state
                .countdowns
                .end_game
                .wait(&room_id, generation, choice_secs)
                .await
            {
                state.resolve_end_game(room_id, true).await;
            }
        });
    }

    pub async fn resolve_end_game(&self, room_id: String, force: bool) {
        let mut running = self.countdowns.end_game.lock().await;

        if force && !running.contains_key(&room_id) {
            return;
        }

        let (remaining, rematch, series_lobby, defaulted) = {
            let mut lobbies = self.lobbies.lock().await;

            let Some(lobby) = lobbies.iter_mut().find(|lobby| lobby.room_id() == room_id) else {
                running.remove(&room_id);
                return;
            };

            if lobby.end_game_choice().is_none() {
                return;
            }

            let votes = lobby.live_end_game_votes();
            let undecided = lobby.players_without_choice();

            // Hyperfold (user, 09/12: "archer select from a netplay lobby should go back to archer
            // select with the same players and bots ... waiting for the leader"): in a lobby (not
            // Quick Play, not a series) the host decides; its ARCHER SELECT sends everyone back
            // without waiting for the others' votes.
            let host_decided = lobby.kind() != LobbyKind::QuickPlay
                && lobby.series().is_none()
                && votes
                    .iter()
                    .any(|vote| vote.choice == EndGameChoice::Archer && lobby.is_host_addr(&vote.addr));

            if !undecided.is_empty() && !force && !host_decided {
                return;
            }

            let rematch = !self.is_draining()
                && undecided.is_empty()
                && !votes.is_empty()
                && votes
                    .iter()
                    .all(|vote| vote.choice == EndGameChoice::Rematch);

            let series_lobby = lobby.series().is_some();

            if !lobby.players().is_empty() {
                lobby.reset();

                if series_lobby {
                    if lobby.series().is_some_and(|s| s.awaiting_result) {
                        lobby.abort_series("MISSING RESULT");
                    }

                    lobby.set_in_game(false);
                } else {
                    lobby.set_in_game(rematch);
                    if rematch {
                        // Hyperfold: the next Quick Play match shows the ratings without deltas.
                        let clients = self.clients.lock().await;
                        self.refresh_quick_play_seats(lobby, &clients);
                    }
                }
            }

            (lobby.clone(), rematch, series_lobby, undecided.len())
        };

        running.remove(&room_id);
        drop(running);

        self.clear_match_reports(&room_id).await;

        if remaining.players().is_empty() {
            self.purge_lobby_async().await;

            counter!(telemetry::END_GAME_OUTCOMES_TOTAL, "outcome" => "lobby_closed").increment(1);

            return;
        }

        if defaulted > 0 {
            info!(
                "End game for room {} : {} player(s) -> archer select",
                room_id, defaulted
            );
        }

        let _ = self.send_lobby_update(room_id.clone()).await;

        if series_lobby {
            self.continue_series(remaining).await;
            return;
        }

        if rematch {
            info!(
                "End game action for room {} : {:?}",
                room_id,
                EndGameChoice::Rematch
            );

            counter!(telemetry::END_GAME_OUTCOMES_TOTAL, "outcome" => "rematch").increment(1);
            counter!(telemetry::MATCHES_STARTED_TOTAL, "kind" => telemetry::kind_label(remaining.kind()), "trigger" => "rematch")
                .increment(1);

            self.send_msg_to_lobby(remaining.clone(), ServerMsg::RematchLobby {})
                .await;
        } else {
            info!(
                "End game action for room {} : {:?}",
                room_id,
                EndGameChoice::Archer
            );

            counter!(telemetry::END_GAME_OUTCOMES_TOTAL, "outcome" => "archer_select").increment(1);

            self.send_msg_to_lobby(remaining.clone(), ServerMsg::ArcherSelectLobby {})
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        constants::HEAD_HUNTERS_MODE,
        state::{lobby::GameData, test_support::*},
    };
    use std::net::SocketAddr;

    /// A host and a server bot at the end of their match.
    async fn against_a_server_bot(kind: LobbyKind) -> (AppState, SocketAddr, SocketAddr, String) {
        let (host, bot) = (test_addr(1), test_addr(2));
        let state = state_with_clients(&[host, bot]).await;
        let room = state.add_lobby(&mut lobby_payload(LobbyKind::Standard, "vs"), host, 1).await.unwrap().room_id();
        let (_, peer) = state.join_lobby(room.clone(), bot, "WARDEN".into(), true, 1).await.unwrap();
        {
            let mut lobbies = state.lobbies.lock().await;
            lobbies[0].mark_versus_bot(&peer, 1, "lili.warden".into());
            lobbies[0].set_kind(kind);
            lobbies[0].initialize_end_game_choice();
            lobbies[0].set_in_game(true);
        }
        (state, host, bot, room)
    }

    #[tokio::test]
    async fn a_server_bot_votes_the_rematch_and_the_host_decides() {
        let (state, host, bot, room) = against_a_server_bot(LobbyKind::Standard).await;
        state.start_end_game_countdown(room.clone()).await;
        let votes = state.lobbies.lock().await[0].live_end_game_votes();
        assert_eq!(votes.iter().map(|v| (v.addr.clone(), v.choice.clone())).collect::<Vec<_>>(), [(bot.to_string(), EndGameChoice::Rematch)]);
        state.end_game_action(room.clone()).await;
        assert!(state.countdowns.end_game.lock().await.contains_key(&room), "the bot alone decides nothing");
        state.rematch_lobby(host).await.unwrap();
        state.end_game_action(room.clone()).await;
        assert!(state.lobbies.lock().await[0].in_game(), "the rematch starts at the host's vote");
        assert!(!state.countdowns.end_game.lock().await.contains_key(&room));

        let (state, host, _, room) = against_a_server_bot(LobbyKind::Private).await;
        state.start_end_game_countdown(room.clone()).await;
        state.archer_select_choice_lobby(host).await.unwrap();
        state.end_game_action(room).await;
        assert!(!state.lobbies.lock().await[0].in_game(), "the host's ARCHER SELECT wins");
    }

    #[tokio::test]
    async fn the_quick_play_bot_leaves_and_votes_nothing() {
        let (state, _, _, room) = against_a_server_bot(LobbyKind::QuickPlay).await;
        state.start_end_game_countdown(room).await;
        assert!(state.lobbies.lock().await[0].live_end_game_votes().is_empty());
    }

    #[tokio::test]
    async fn a_headhunters_result_does_not_wait_for_the_server_bot() {
        for (mode, waits) in [(HEAD_HUNTERS_MODE, false), (3, true)] {
            let ranking = std::sync::Arc::new(crate::quickplay_ranking::QuickPlayRanking::in_memory());
            let (state, host, bot, room) = against_a_server_bot(LobbyKind::QuickPlay).await;
            let state = state.with_ranking(ranking.clone());
            state.identify_client(host, "hf:LILI#14a67b".into(), "LILI".into()).await.unwrap();
            state.identify_client(bot, "local:tfbot-0123456789abcdef".into(), "WARDEN".into()).await.unwrap();
            {
                let mut lobbies = state.lobbies.lock().await;
                let game = GameData { mode, ..lobbies[0].game_data() };
                lobbies[0].update_settings(2, game, vec![]);
            }
            let rated = || ranking.rating_of("hf:LILI#14a67b").map_or(0, |r| r.matches);
            if !waits {
                state.handle_match_report(bot, 1, None, None, None, None, None).await;
                assert_eq!(rated(), 0, "what the bot believes is not a result");
            }
            state.handle_match_report(host, 0, None, None, None, None, None).await;
            assert_eq!(rated(), u32::from(!waits), "mode {mode}");
            state.start_end_game_countdown(room).await;
            state.handle_match_report(host, 0, None, None, None, None, None).await;
            assert_eq!(rated(), u32::from(!waits), "mode {mode}: a match is rated once");
            if waits {
                state.handle_match_report(bot, 0, None, None, None, None, None).await;
                assert_eq!(rated(), 1, "Last Man Standing: both reports, as before");
            } else {
                let human = ranking.rating_of("hf:LILI#14a67b").unwrap();
                let bot = ranking.rating_of("local:tfbot-0123456789abcdef").unwrap();
                assert_eq!((human.wins, bot.matches, bot.wins), (1, 1, 0));
            }
        }
    }
}
