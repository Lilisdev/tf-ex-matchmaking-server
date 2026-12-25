use std::{collections::HashMap, net::SocketAddr, time::Instant};

use metrics::{counter, histogram};
use rand::Rng;
use tracing::{info, warn};

use crate::{
    constants::{MAX_PLAYERS, QUICK_PLAY_AUTO_START_GRACE_SECS, SERVER_UPDATED_MESSAGE},
    msg::ServerMsg,
    services::geoip::Location,
    state::lobby::{GameData, LobbyBuilder, LobbyKind},
    telemetry,
};

use super::{
    client::Room,
    online_bot::OnlineBotRequest,
    lobby::{self, is_valid_local_players, Lobby, Player},
    queue::{QueueCounts, QueueEntry},
    AppState,
};

pub const WIDER_SET_MOD_NAME: &str = "Teuria.WiderSet";

/// Hyperfold: seconds a test backdates a search by (the 20 s bot wait was removed, user 17/12).
pub const QP_BOT_AFTER_SECS: u64 = 20;

/// Hyperfold: who a Quick Play search may meet (`EnterQuickPlay.opponents`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opponents {
    /// Other players only (the default; old clients send nothing).
    Humans,
    /// A bot at once.
    Bots,
    /// Other players only. User 17/12 ("the Quick Match bots join only if the player presses Y;
    /// remove the 'after 20 s'"): no bot joins by itself any more; kept for clients that send it.
    Any,
    /// A chosen bot at once (user, 10/12: "while in the queue you can pick a bot to play
    /// against"): "bot:1500" = a bot worth that. The page takes it from the site's ranking, just above the
    /// player (user, 22/12), and plays it itself, as it reports the result.
    Bot(i32),
}

impl Opponents {
    pub fn parse(value: &str) -> Self {
        let lower = value.to_ascii_lowercase();
        if let Some(r) = lower.strip_prefix("bot:").and_then(|r| r.parse::<i32>().ok()) {
            if crate::quickplay_ranking::BOT_RANGE.contains(&r) {
                return Self::Bot(r);
            }
        }
        match lower.as_str() {
            "bots" => Self::Bots,
            "any" => Self::Any,
            _ => Self::Humans,
        }
    }
}

/// Hyperfold: the network rules of a Quick Play queue (user, 25/12: "quick play doit pouvoir choisir la file").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Rules {
    /// One step a game frame, nothing guessed: what our pages play when the lobby says nothing.
    #[default]
    Hyperfold,
    /// TF.EX's: four steps a game frame, missing inputs guessed then corrected.
    TfEx,
}

/// The lobby's network settings, as the game's NETPLAY SETTINGS writes them (`NetplaySettings.cs`); -1 = automatic.
pub const NETPLAY_MOD_NAME: &str = "Hyperfold.Netplay";
const TFEX_TICKS: &str = "4";

impl Rules {
    pub fn parse(value: &str) -> Self {
        if value.eq_ignore_ascii_case("tfex") {
            Self::TfEx
        } else {
            Self::Hyperfold
        }
    }

    fn of(lobby: &Lobby) -> Self {
        let tfex = lobby.mods().iter().any(|m| {
            m.name() == NETPLAY_MOD_NAME && m.data().get("Ticks").map(String::as_str) == Some(TFEX_TICKS)
        });
        if tfex { Self::TfEx } else { Self::Hyperfold }
    }
}

#[cfg(test)]
pub fn bot_after_secs() -> u64 {
    QP_BOT_AFTER_SECS
}

#[derive(Debug, Clone)]
pub struct QuickplayQueued {
    pub addr: SocketAddr,
    pub name: String,
    pub location: Location,
    pub is_wide: bool,
    pub local_players: usize,
    pub opponents: Opponents,
    pub rules: Rules,
    pub queued_at: Instant,
}

impl QueueEntry for QuickplayQueued {
    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn is_wide(&self) -> bool {
        self.is_wide
    }
}

/// WiderSet changes level geometry, so wide and standard players can never match
fn lobby_is_wide(lobby: &Lobby) -> bool {
    lobby.mods().iter().any(|m| {
        m.name() == WIDER_SET_MOD_NAME
            && m.data()
                .get("IsWide")
                .map(|value| value.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
    })
}

#[derive(Debug)]
pub enum QuickPlayOutcome {
    Queued(QueueCounts),
    Seated {
        lobby: Lobby,
        room_peer_id: String,
    },
    Paired {
        lobby: Lobby,
        caller_peer_id: String,
        partner_addr: String,
        partner_peer_id: String,
    },
    Failed {
        message: String,
    },
}

pub fn should_auto_start(
    peer_count: usize,
    is_full: bool,
    secs_since_all_ready: u64,
    secs_since_membership_change: u64,
    secs_since_connection_switch: u64,
    grace_secs: u64,
) -> bool {
    peer_count >= 2
        && secs_since_connection_switch >= grace_secs
        && (is_full
            || (secs_since_all_ready >= grace_secs && secs_since_membership_change >= grace_secs))
}

impl AppState {
    #[cfg(test)]
    pub async fn enter_quick_play(
        &self,
        addr: SocketAddr,
        name: String,
        is_wide: bool,
        local_players: usize,
        opponents: Opponents,
    ) -> QuickPlayOutcome {
        self.enter_quick_play_queue(addr, name, is_wide, local_players, opponents, Rules::default())
            .await
    }

    pub async fn enter_quick_play_queue(
        &self,
        addr: SocketAddr,
        name: String,
        is_wide: bool,
        local_players: usize,
        opponents: Opponents,
        rules: Rules,
    ) -> QuickPlayOutcome {
        let name = crate::identity::public_name(&name);

        if self.is_draining() {
            return QuickPlayOutcome::Failed {
                message: SERVER_UPDATED_MESSAGE.to_string(),
            };
        }

        if !is_valid_local_players(local_players) {
            return QuickPlayOutcome::Failed {
                message: "Invalid local player count".to_string(),
            };
        }

        let location = {
            let clients = self.clients.lock().await;

            match clients
                .iter()
                .find(|((ipv4, ipv6), _)| *ipv4 == addr || ipv6.is_some() && ipv6.unwrap() == addr)
            {
                Some((_, client)) => client.location.clone(),
                None => {
                    return QuickPlayOutcome::Failed {
                        message: "Client not found".to_string(),
                    }
                }
            }
        };

        let mut queue = self.queues.quick_play.lock().await;
        let mut lobbies = self.lobbies.lock().await;

        if lobbies.iter().any(|l| l.has_member(&addr.to_string())) {
            return QuickPlayOutcome::Failed {
                message: "Already in a lobby".to_string(),
            };
        }

        queue.retain(|q| q.addr != addr);

        if matches!(opponents, Opponents::Bots | Opponents::Bot(_)) {
            let searcher = QuickplayQueued {
                addr,
                name,
                location,
                is_wide,
                local_players,
                opponents,
                rules,
                queued_at: Instant::now(),
            };

            return match self.make_bot_match(&searcher, &mut lobbies).await {
                Ok((lobby, room_peer_id)) => QuickPlayOutcome::Seated {
                    lobby,
                    room_peer_id,
                },
                Err(message) => QuickPlayOutcome::Failed { message },
            };
        }

        if let Some(lobby) =
            Self::nearest_open_quick_play(&mut lobbies, &location, is_wide, local_players, rules)
        {
            return match self
                .seat_member(lobby, addr, name, true, local_players)
                .await
            {
                Ok(room_peer_id) => QuickPlayOutcome::Seated {
                    lobby: lobby.clone(),
                    room_peer_id,
                },
                Err(message) => QuickPlayOutcome::Failed { message },
            };
        }

        let partner_index = queue
            .iter()
            .enumerate()
            .filter(|(_, q)| {
                q.is_wide == is_wide
                    && q.rules == rules
                    && q.local_players + local_players <= MAX_PLAYERS
                    && !matches!(q.opponents, Opponents::Bots | Opponents::Bot(_))
            })
            .min_by_key(|(_, q)| q.location.distance_to(location.clone()) as i64)
            .map(|(index, _)| index);

        if let Some(partner_index) = partner_index {
            let partner = queue.remove(partner_index);

            let mut clients = self.clients.lock().await;

            let room_id = uuid::Uuid::new_v4().to_string();

            let partner_client = clients
                .iter_mut()
                .find(|((ipv4, ipv6), _)| {
                    *ipv4 == partner.addr || ipv6.is_some() && ipv6.unwrap() == partner.addr
                })
                .map(|(_, client)| client);

            let Some(partner_client) = partner_client else {
                drop(clients);
                queue.push(QuickplayQueued {
                    addr,
                    name,
                    location,
                    is_wide,
                    local_players,
                    opponents,
                    rules,
                    queued_at: Instant::now(),
                });

                return QuickPlayOutcome::Queued(counts_of(&queue, rules));
            };

            partner_client.room = Some(Room::new(room_id.clone()));
            partner_client.name = partner.name.clone();
            let partner_peer_id = partner_client.peer_id(room_id.clone()).unwrap();

            let caller_client = clients
                .iter_mut()
                .find(|((ipv4, ipv6), _)| *ipv4 == addr || ipv6.is_some() && ipv6.unwrap() == addr)
                .map(|(_, client)| client);

            let Some(caller_client) = caller_client else {
                return QuickPlayOutcome::Failed {
                    message: "Client not found".to_string(),
                };
            };

            caller_client.room = Some(Room::new(room_id.clone()));
            caller_client.name = name.clone();
            let caller_peer_id = caller_client.peer_id(room_id.clone()).unwrap();

            drop(clients);

            let mut host = Player::new(
                partner.name.clone(),
                partner.addr.to_string(),
                partner_peer_id.clone(),
                true,
            );
            host.set_seat(0);
            let owner = host.clone();

            let mut lobby = LobbyBuilder::new()
                .name("QUICK PLAY".to_string())
                .room_id(room_id)
                .game_data(GameData {
                    map_id: -1,
                    mode: lobby::QUICK_PLAY_MODE,
                    match_length: 2,
                    variants: vec![],
                    seed: rand::thread_rng().gen_range(0..100000),
                    best_of: 0,
                })
                .players(vec![host])
                .kind(LobbyKind::QuickPlay)
                .origin(Some(partner.location.clone()))
                .mods(quick_play_mods(is_wide, rules))
                .is_report_enabled(self.reports.is_some())
                .build();

            lobby.add_guests(&owner, partner.local_players);
            lobby.add_player_device(
                Player::new(
                    name.clone(),
                    addr.to_string(),
                    caller_peer_id.clone(),
                    false,
                ),
                local_players,
            );

            lobbies.push(lobby.clone());

            histogram!(telemetry::QUICKPLAY_WAIT_SECONDS)
                .record(partner.queued_at.elapsed().as_secs_f64());

            return QuickPlayOutcome::Paired {
                lobby,
                caller_peer_id,
                partner_addr: partner.addr.to_string(),
                partner_peer_id,
            };
        }

        queue.push(QuickplayQueued {
            addr,
            name,
            location,
            is_wide,
            local_players,
            opponents,
            rules,
            queued_at: Instant::now(),
        });

        QuickPlayOutcome::Queued(counts_of(&queue, rules))
    }

    /// Hyperfold: a Quick Play match against a bot. The searcher's device is the host and plays
    /// the bot (a lobby bot, as AddBot) on the seat after its own players; the bot's fixed rating
    /// is the one its page gives, else the one of `BOT_LADDER` nearest to the searcher's rating. Nobody else joins it.
    /// With `QP_ONLINE_BOT_CMD` (user 18/12) the seat is kept for an online bot the command
    /// launches (`online_bot`); `fall_back_to_lobby_bots` seats the lobby bot if none comes.
    async fn make_bot_match(
        &self,
        searcher: &QuickplayQueued,
        lobbies: &mut Vec<Lobby>,
    ) -> Result<(Lobby, String), String> {
        if searcher.local_players + 1 > MAX_PLAYERS {
            return Err("No seat left for a bot".to_string());
        }

        let room_id = uuid::Uuid::new_v4().to_string();

        let (peer_id, player_id) = {
            let mut clients = self.clients.lock().await;
            let client = clients
                .iter_mut()
                .find(|((ipv4, ipv6), _)| *ipv4 == searcher.addr || *ipv6 == Some(searcher.addr))
                .map(|(_, client)| client)
                .ok_or("Client not found".to_string())?;

            client.room = Some(Room::new(room_id.clone()));
            client.name = searcher.name.clone();

            (
                client.peer_id(room_id.clone()).unwrap(),
                client.player_id.clone(),
            )
        };

        let rating = player_id
            .and_then(|id| self.ranking.quick_play_rating(&id))
            .unwrap_or(crate::glicko::START_RATING);
        let bot_rating = match searcher.opponents {
            Opponents::Bot(chosen) => chosen,
            _ => crate::quickplay_ranking::nearest_bot_rating(rating),
        };

        let mut host = Player::new(
            searcher.name.clone(),
            searcher.addr.to_string(),
            peer_id.clone(),
            true,
        );
        host.set_seat(0);
        let owner = host.clone();

        let mut lobby = LobbyBuilder::new()
            .name("QUICK PLAY".to_string())
            .room_id(room_id)
            .max_players(searcher.local_players + 1)
            .game_data(GameData {
                map_id: -1,
                mode: lobby::QUICK_PLAY_MODE,
                match_length: 2,
                variants: vec![],
                seed: rand::thread_rng().gen_range(0..100000),
                best_of: 0,
            })
            .players(vec![host])
            .kind(LobbyKind::QuickPlay)
            .origin(Some(searcher.location.clone()))
            .mods(quick_play_mods(searcher.is_wide, searcher.rules))
            .is_report_enabled(self.reports.is_some())
            .build();

        lobby.add_guests(&owner, searcher.local_players);
        // The online bot plays our rules only.
        let online_bot = match self.online_bot().filter(|_| searcher.rules == Rules::Hyperfold) {
            Some(config) => {
                // The program behind QP_ONLINE_BOT_CMD has the strengths of the ladder only.
                let bot_rating = crate::quickplay_ranking::nearest_bot_rating(bot_rating as f64);
                let map_id = config.pick_map();
                lobby.reserve_online_bot_seat(searcher.local_players, bot_rating, map_id)?;
                let request = OnlineBotRequest {
                    room_id: lobby.room_id(),
                    bot_rating,
                    mode: lobby::QUICK_PLAY_MODE,
                    local_players: searcher.local_players,
                    is_wide: searcher.is_wide,
                    map_id,
                };
                match config.launch(&request) {
                    Ok(()) => true,
                    Err(err) => {
                        warn!("Quickplay online bot for {}: {}, lobby bot instead", lobby.room_id(), err);
                        lobby.replace_online_bot()?;
                        false
                    }
                }
            }
            None => {
                lobby.add_quick_play_bot(searcher.local_players, bot_rating)?;
                false
            }
        };
        {
            let clients = self.clients.lock().await;
            self.refresh_quick_play_seats(&mut lobby, &clients);
        }

        lobbies.push(lobby.clone());

        histogram!(telemetry::QUICKPLAY_WAIT_SECONDS)
            .record(searcher.queued_at.elapsed().as_secs_f64());
        info!(
            "Quickplay bot match {} : {} vs {} BOT {}",
            lobby.room_id(),
            searcher.addr,
            if online_bot { "online" } else { "lobby" },
            bot_rating
        );

        Ok((lobby, peer_id))
    }

    /// Hyperfold: shows the seats' Quick Play ratings (`Lobby.RankedSeats`) on a Quick Play lobby.
    pub(super) fn refresh_quick_play_seats(
        &self,
        lobby: &mut Lobby,
        clients: &HashMap<super::IpV4V6, super::client::Client>,
    ) {
        if lobby.kind() == LobbyKind::QuickPlay {
            lobby.set_ranked_seats(self.ranking.quick_play_seats(lobby, clients));
        }
    }

    pub async fn exit_quick_play(&self, addr: SocketAddr) -> QueueCounts {
        let mut queue = self.queues.quick_play.lock().await;

        queue.retain(|q| q.addr != addr);

        QueueCounts::of(&queue)
    }

    fn nearest_open_quick_play<'a>(
        lobbies: &'a mut Vec<Lobby>,
        location: &Location,
        is_wide: bool,
        local_players: usize,
        rules: Rules,
    ) -> Option<&'a mut Lobby> {
        lobbies
            .iter_mut()
            .filter(|l| {
                l.kind() == LobbyKind::QuickPlay
                    && !l.is_bot_match()
                    && !l.has_online_bot_seat()
                    && !l.in_game()
                    && l.free_seats() >= local_players
                    && lobby_is_wide(l) == is_wide
                    && Rules::of(l) == rules
            })
            .min_by_key(|l| {
                l.origin()
                    .map(|origin| origin.distance_to(location.clone()) as i64)
                    .unwrap_or(i64::MAX)
            })
    }

    pub async fn quick_play_tick(&self) {
        if self.is_draining() {
            return;
        }

        self.fall_back_to_lobby_bots().await;
        self.drain_queue_into_open_lobbies().await;
        // User 17/12: no bot joins a search by itself (a bot comes only with Y: "bots" / "bot:N").
        self.auto_start_quick_play_lobbies().await;
        self.push_queue_status().await;
    }

    /// Hyperfold: a bot match whose online bot did not sit within the wait plays the lobby
    /// bot (as without `QP_ONLINE_BOT_CMD`); its players get the lobby update.
    async fn fall_back_to_lobby_bots(&self) {
        let Some(config) = self.online_bot() else {
            return;
        };
        let mut replaced: Vec<String> = vec![];

        {
            let mut lobbies = self.lobbies.lock().await;
            let clients = self.clients.lock().await;

            for lobby in lobbies.iter_mut() {
                let Some(kept) = lobby.online_bot_waiting() else {
                    continue;
                };
                if lobby.in_game() || kept.requested_at.elapsed() < config.wait {
                    continue;
                }
                match lobby.replace_online_bot() {
                    Ok(true) => {
                        self.refresh_quick_play_seats(lobby, &clients);
                        replaced.push(lobby.room_id());
                    }
                    Ok(false) => {}
                    Err(err) => warn!("Quickplay lobby bot fallback in {}: {}", lobby.room_id(), err),
                }
            }
        }

        for room_id in replaced {
            info!("Quickplay {}: no online bot, the lobby bot plays", room_id);
            let _ = self.send_lobby_update(room_id).await;
        }
    }

    async fn drain_queue_into_open_lobbies(&self) {
        let mut seated: Vec<(String, Lobby, String)> = vec![];

        {
            let mut queue = self.queues.quick_play.lock().await;
            let mut lobbies = self.lobbies.lock().await;

            let mut remaining: Vec<QuickplayQueued> = vec![];
            let waiting: Vec<QuickplayQueued> = queue.drain(..).collect();

            for queued in waiting {
                let target = Self::nearest_open_quick_play(
                    &mut lobbies,
                    &queued.location,
                    queued.is_wide,
                    queued.local_players,
                    queued.rules,
                );

                match target {
                    Some(lobby) => {
                        match self
                            .seat_member(
                                lobby,
                                queued.addr,
                                queued.name.clone(),
                                true,
                                queued.local_players,
                            )
                            .await
                        {
                            Ok(peer) => {
                                histogram!(telemetry::QUICKPLAY_WAIT_SECONDS)
                                    .record(queued.queued_at.elapsed().as_secs_f64());

                                seated.push((queued.addr.to_string(), lobby.clone(), peer))
                            }
                            Err(_) => remaining.push(queued),
                        }
                    }
                    None => remaining.push(queued),
                }
            }

            *queue = remaining;
        }

        for (addr, lobby, peer) in seated {
            info!(
                "Quickplay drain seated {} into {}",
                self.member_label(&addr).await,
                lobby.room_id()
            );

            self.send_msg_to_addrs(
                &[addr],
                ServerMsg::QuickPlayMatchFound {
                    lobby: lobby.clone(),
                    room_peer_id: peer,
                },
            )
            .await;

            let _ = self.send_lobby_update(lobby.room_id()).await;
        }
    }

    async fn auto_start_quick_play_lobbies(&self) {
        let mut started: Vec<Lobby> = vec![];

        {
            let mut lobbies = self.lobbies.lock().await;
            let clients = self.clients.lock().await;

            for lobby in lobbies.iter_mut() {
                if lobby.kind() != LobbyKind::QuickPlay
                    || lobby.in_game()
                    || lobby.is_checking_connections()
                {
                    continue;
                }

                if lobby.is_bot_match() {
                    lobby.ready_bots();
                }

                let Some(secs_since_all_ready) = lobby.secs_since_all_ready() else {
                    continue;
                };

                // Hyperfold: a bot match has one device; it starts once its player is ready.
                if lobby.is_bot_match() {
                    if lobby.end_game_choice().is_none() {
                        lobby.initialize_end_game_choice();
                    }
                    lobby.set_quick_play_mode();
                    lobby.set_in_game(true);
                    self.refresh_quick_play_seats(lobby, &clients);
                    started.push(lobby.clone());
                    continue;
                }

                if !should_auto_start(
                    lobby.peer_count(),
                    lobby.is_full(),
                    secs_since_all_ready,
                    lobby.secs_since_membership_change(),
                    lobby.secs_since_connection_switch(),
                    QUICK_PLAY_AUTO_START_GRACE_SECS,
                ) {
                    continue;
                }

                if lobby.end_game_choice().is_none() {
                    lobby.initialize_end_game_choice();
                }

                lobby.set_quick_play_mode();
                lobby.set_in_game(true);
                self.refresh_quick_play_seats(lobby, &clients);
                started.push(lobby.clone());
            }
        }

        for lobby in started {
            info!("Auto starting quickplay lobby {}", lobby.room_id());

            self.send_msg_to_lobby(
                lobby.clone(),
                ServerMsg::LobbyUpdate {
                    lobby: lobby.clone(),
                },
            )
            .await;

            counter!(telemetry::MATCHES_STARTED_TOTAL, "kind" => telemetry::kind_label(lobby.kind()), "trigger" => "auto")
                .increment(1);

            self.send_msg_to_lobby(lobby, ServerMsg::StartLobby {})
                .await;
        }
    }

    async fn push_queue_status(&self) {
        // Each player is told how many search in its own queue.
        for rules in [Rules::Hyperfold, Rules::TfEx] {
            let (addrs, counts) = {
                let queue = self.queues.quick_play.lock().await;

                (
                    queue
                        .iter()
                        .filter(|q| q.rules == rules)
                        .map(|q| q.addr.to_string())
                        .collect::<Vec<_>>(),
                    counts_of(&queue, rules),
                )
            };

            if addrs.is_empty() {
                continue;
            }

            self.send_msg_to_addrs(
                &addrs,
                ServerMsg::QuickPlayStatus {
                    queued: true,
                    searching_standard: counts.standard,
                    searching_wide: counts.wide,
                    message: "".to_string(),
                },
            )
            .await;
        }
    }
}

fn counts_of(queue: &[QuickplayQueued], rules: Rules) -> QueueCounts {
    let same: Vec<QuickplayQueued> = queue.iter().filter(|q| q.rules == rules).cloned().collect();
    QueueCounts::of(&same)
}

fn quick_play_mods(is_wide: bool, rules: Rules) -> Vec<lobby::Mod> {
    let mut mods = vec![];

    if is_wide {
        mods.push(lobby::Mod::new(
            WIDER_SET_MOD_NAME.to_string(),
            HashMap::from([("IsWide".to_string(), "True".to_string())]),
        ));
    }
    // Our own rules are what a lobby that says nothing plays.
    if rules == Rules::TfEx {
        let values = [("Ticks", TFEX_TICKS), ("Forecast", "-1"), ("Delay", "-1")];
        mods.push(lobby::Mod::new(
            NETPLAY_MOD_NAME.to_string(),
            values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ));
    }

    mods
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::*;

    #[test]
    fn auto_start_needs_two_players_and_full_or_both_graces() {
        assert!(!should_auto_start(1, false, 100, 100, u64::MAX, 5));
        assert!(!should_auto_start(2, false, 2, 100, u64::MAX, 5));
        assert!(!should_auto_start(2, false, 100, 2, u64::MAX, 5));
        assert!(should_auto_start(2, false, 5, 5, u64::MAX, 5));
        assert!(should_auto_start(4, true, 0, 0, u64::MAX, 5));
    }

    #[test]
    fn auto_start_waits_out_a_connection_switch_even_when_full() {
        assert!(!should_auto_start(2, false, 100, 100, 2, 5));
        assert!(!should_auto_start(4, true, 100, 100, 2, 5));
        assert!(should_auto_start(4, true, 100, 100, 5, 5));
    }

    #[tokio::test]
    async fn quick_play_pairs_then_fills_and_hides_from_browser() {
        let first = test_addr(1);
        let second = test_addr(2);
        let third = test_addr(3);
        let state = state_with_clients(&[first, second, third]).await;

        let queued = state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(
            queued,
            QuickPlayOutcome::Queued(QueueCounts {
                standard: 1,
                wide: 0
            })
        ));

        let paired = state
            .enter_quick_play(second, "second".to_string(), false, 1, Opponents::Humans)
            .await;
        let QuickPlayOutcome::Paired {
            lobby,
            caller_peer_id,
            partner_addr,
            partner_peer_id,
        } = paired
        else {
            panic!("expected a pair");
        };

        assert_eq!(partner_addr, first.to_string());
        assert_ne!(caller_peer_id, partner_peer_id);
        assert_eq!(lobby.players().len(), 2);
        assert_eq!(lobby.kind(), LobbyKind::QuickPlay);
        assert!(lobby
            .players()
            .iter()
            .any(|p| p.is_host() && p.addr() == first.to_string()));
        assert!(state.get_lobbies(first).await.is_empty());

        let seated = state
            .enter_quick_play(third, "third".to_string(), false, 1, Opponents::Humans)
            .await;
        let QuickPlayOutcome::Seated { lobby, .. } = seated else {
            panic!("expected a seat in the open lobby");
        };

        assert_eq!(lobby.players().len(), 3);
    }

    #[tokio::test]
    async fn quick_play_host_migrates_on_leave() {
        let first = test_addr(1);
        let second = test_addr(2);
        let state = state_with_clients(&[first, second]).await;

        state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        state
            .enter_quick_play(second, "second".to_string(), false, 1, Opponents::Humans)
            .await;

        state
            .remove_from_lobby(first, crate::state::lobby::Departure::Left)
            .await
            .unwrap();

        let lobbies = state.lobbies.lock().await;
        let lobby = lobbies.first().unwrap();

        assert_eq!(lobby.players().len(), 1);
        assert!(lobby
            .players()
            .iter()
            .any(|p| p.is_host() && p.addr() == second.to_string()));
    }

    #[tokio::test]
    async fn quick_play_guards_double_entry_and_exit() {
        let first = test_addr(1);
        let second = test_addr(2);
        let state = state_with_clients(&[first, second]).await;

        state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        let requeued = state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(
            requeued,
            QuickPlayOutcome::Queued(QueueCounts {
                standard: 1,
                wide: 0
            })
        ));

        assert_eq!(state.exit_quick_play(first).await, QueueCounts::default());

        state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        state
            .enter_quick_play(second, "second".to_string(), false, 1, Opponents::Humans)
            .await;

        let in_lobby = state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(in_lobby, QuickPlayOutcome::Failed { .. }));
    }

    #[tokio::test]
    async fn quick_play_never_mixes_wide_and_standard() {
        let first = test_addr(1);
        let second = test_addr(2);
        let third = test_addr(3);
        let state = state_with_clients(&[first, second, third]).await;

        let queued = state
            .enter_quick_play(first, "first".to_string(), true, 1, Opponents::Humans)
            .await;
        assert!(matches!(
            queued,
            QuickPlayOutcome::Queued(QueueCounts {
                standard: 0,
                wide: 1
            })
        ));

        let still_queued = state
            .enter_quick_play(second, "second".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(
            still_queued,
            QuickPlayOutcome::Queued(QueueCounts {
                standard: 1,
                wide: 1
            })
        ));

        let paired = state
            .enter_quick_play(third, "third".to_string(), true, 1, Opponents::Humans)
            .await;
        let QuickPlayOutcome::Paired {
            lobby,
            partner_addr,
            ..
        } = paired
        else {
            panic!("expected the two wide players to pair");
        };

        assert_eq!(partner_addr, first.to_string());
        assert!(lobby_is_wide(&lobby));
        assert_eq!(state.exit_quick_play(second).await, QueueCounts::default());
    }

    async fn enter(state: &AppState, addr: SocketAddr, rules: &str) -> QuickPlayOutcome {
        state
            .enter_quick_play_queue(addr, "p".to_string(), false, 1, Opponents::Humans, Rules::parse(rules))
            .await
    }

    #[tokio::test]
    async fn quick_play_queues_with_other_rules_never_meet() {
        let addrs: Vec<SocketAddr> = (1..=6).map(test_addr).collect();
        let state = state_with_clients(&addrs).await;
        let one = QueueCounts { standard: 1, wide: 0 };

        assert!(matches!(enter(&state, addrs[0], "tfex").await, QuickPlayOutcome::Queued(c) if c == one));
        // The other queue: alone in it, and told so.
        assert!(matches!(enter(&state, addrs[1], "hyperfold").await, QuickPlayOutcome::Queued(c) if c == one));

        let QuickPlayOutcome::Paired { lobby: tfex, partner_addr, .. } = enter(&state, addrs[2], "TFEX").await else {
            panic!("two players of the TF.EX queue pair");
        };
        assert_eq!(partner_addr, addrs[0].to_string());
        assert_eq!(Rules::of(&tfex), Rules::TfEx);

        // An open lobby of the other rules is not joined, at once nor by the tick.
        assert!(matches!(enter(&state, addrs[1], "hyperfold").await, QuickPlayOutcome::Queued(_)));
        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await[0].has_member(&addrs[1].to_string()));

        // A client that says nothing is in our queue.
        let QuickPlayOutcome::Paired { lobby: ours, partner_addr, .. } = enter(&state, addrs[3], "").await else {
            panic!("two players of our queue pair");
        };
        assert_eq!(partner_addr, addrs[1].to_string());
        assert_eq!(Rules::of(&ours), Rules::Hyperfold);
        assert!(ours.mods().is_empty(), "nothing changes for our queue");

        // Each open lobby takes the latecomer of its own rules.
        let QuickPlayOutcome::Seated { lobby, .. } = enter(&state, addrs[4], "tfex").await else { panic!("seated") };
        assert_eq!(lobby.room_id(), tfex.room_id());
        let QuickPlayOutcome::Seated { lobby, .. } = enter(&state, addrs[5], "hyperfold").await else { panic!("seated") };
        assert_eq!(lobby.room_id(), ours.room_id());
    }

    #[tokio::test]
    async fn quick_play_auto_starts_after_grace() {
        let first = test_addr(1);
        let second = test_addr(2);
        let state = state_with_clients(&[first, second]).await;

        state
            .enter_quick_play(first, "first".to_string(), false, 1, Opponents::Humans)
            .await;
        state
            .enter_quick_play(second, "second".to_string(), false, 1, Opponents::Humans)
            .await;

        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await.first().unwrap().in_game());

        {
            let mut lobbies = state.lobbies.lock().await;
            let lobby = lobbies.first_mut().unwrap();
            lobby.set_all_ready();
            lobby.backdate_membership(QUICK_PLAY_AUTO_START_GRACE_SECS);
        }

        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await.first().unwrap().in_game());

        let second_peer = {
            let mut lobbies = state.lobbies.lock().await;
            let lobby = lobbies.first_mut().unwrap();
            lobby.backdate_ready(QUICK_PLAY_AUTO_START_GRACE_SECS);

            lobby
                .players()
                .iter()
                .find(|p| p.addr() == second.to_string())
                .unwrap()
                .room_peer_id()
        };

        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await.first().unwrap().in_game());

        state.record_peer_measured(first, second_peer).await;
        state.quick_play_tick().await;

        let lobbies = state.lobbies.lock().await;
        let lobby = lobbies.first().unwrap();

        assert!(lobby.in_game());
        assert!(lobby.end_game_choice().is_some());
    }

    #[tokio::test]
    async fn quick_play_pairs_only_devices_whose_seats_fit() {
        let trio = test_addr(1);
        let duo = test_addr(2);
        let solo = test_addr(3);
        let state = state_with_clients(&[trio, duo, solo]).await;

        state
            .enter_quick_play(trio, "trio".to_string(), false, 3, Opponents::Humans)
            .await;

        let still_queued = state
            .enter_quick_play(duo, "duo".to_string(), false, 2, Opponents::Humans)
            .await;
        assert!(matches!(
            still_queued,
            QuickPlayOutcome::Queued(QueueCounts {
                standard: 2,
                wide: 0
            })
        ));

        let paired = state
            .enter_quick_play(solo, "solo".to_string(), false, 1, Opponents::Humans)
            .await;
        let QuickPlayOutcome::Paired {
            lobby,
            partner_addr,
            ..
        } = paired
        else {
            panic!("expected the solo player to pair with the trio");
        };

        assert_eq!(partner_addr, trio.to_string());
        assert_eq!(lobby.players().len(), 4);
        assert_eq!(lobby.peer_count(), 2);
        assert_eq!(lobby.players().iter().filter(|p| p.is_guest()).count(), 2);
    }

    fn ranked_state_addrs(n: u8) -> Vec<SocketAddr> {
        (1..=n).map(test_addr).collect()
    }

    async fn ranked_state(addrs: &[SocketAddr]) -> (AppState, std::sync::Arc<crate::quickplay_ranking::QuickPlayRanking>) {
        let ranking = std::sync::Arc::new(crate::quickplay_ranking::QuickPlayRanking::in_memory());
        let state = state_with_clients(addrs).await.with_ranking(ranking.clone());
        (state, ranking)
    }

    fn backdate_queue(queue: &mut [QuickplayQueued], secs: u64) {
        for q in queue.iter_mut() {
            q.queued_at = Instant::now()
                .checked_sub(std::time::Duration::from_secs(secs))
                .unwrap();
        }
    }

    #[test]
    fn quick_play_is_headhunters_at_two_and_three() {
        use crate::constants::HEAD_HUNTERS_MODE;
        let mut two = crate::state::lobby::LobbyBuilder::new().name("QP".into()).room_id("r2".into())
            .game_data(GameData { map_id: 3, mode: 3, match_length: 2, variants: vec![], seed: 1, best_of: 0 })
            .players(vec![Player::new("a".into(), "1".into(), "p1".into(), true), Player::new("b".into(), "2".into(), "p2".into(), false)])
            .kind(LobbyKind::QuickPlay).build();
        two.set_quick_play_mode();
        assert_eq!(two.game_data().mode, HEAD_HUNTERS_MODE);
        assert_eq!(two.game_data().map_id, -1);
        let mut three = crate::state::lobby::LobbyBuilder::new().name("QP".into()).room_id("r3".into())
            .game_data(GameData { map_id: 3, mode: 3, match_length: 2, variants: vec![], seed: 1, best_of: 0 })
            .players(vec![Player::new("a".into(), "1".into(), "p1".into(), true), Player::new("b".into(), "2".into(), "p2".into(), false), Player::new("c".into(), "3".into(), "p3".into(), false)])
            .kind(LobbyKind::QuickPlay).build();
        three.set_quick_play_mode();
        assert_eq!(three.game_data().mode, HEAD_HUNTERS_MODE);
    }

    #[test]
    fn opponents_default_to_humans() {
        assert_eq!(Opponents::parse("bots"), Opponents::Bots);
        assert_eq!(Opponents::parse("ANY"), Opponents::Any);
        assert_eq!(Opponents::parse("humans"), Opponents::Humans);
        assert_eq!(Opponents::parse(""), Opponents::Humans);
        assert_eq!(Opponents::parse("bot:1000"), Opponents::Bot(1000));
        assert_eq!(Opponents::parse("BOT:667"), Opponents::Bot(667));
        // Any strength of the site's ranking; not a number nobody has.
        assert_eq!(Opponents::parse("bot:1650"), Opponents::Bot(1650));
        assert_eq!(Opponents::parse("bot:400"), Opponents::Bot(400));
        assert_eq!(Opponents::parse("bot:2600"), Opponents::Bot(2600));
        assert_eq!(Opponents::parse("bot:399"), Opponents::Humans);
        assert_eq!(Opponents::parse("bot:2601"), Opponents::Humans);
        assert_eq!(Opponents::parse("bot:"), Opponents::Humans);

        let msg: crate::msg::ClientMsg =
            serde_json::from_str(r#"{"EnterQuickPlay":{"name":"A","is_wide":false}}"#).unwrap();
        assert!(matches!(
            msg,
            crate::msg::ClientMsg::EnterQuickPlay { ref opponents, .. } if opponents == "humans"
        ));
    }

    #[tokio::test]
    async fn no_bot_joins_an_any_searcher_by_itself() {
        // User 17/12: a bot joins only when the player presses Y ("bots"), never after a wait.
        let addrs = ranked_state_addrs(1);
        let (state, _) = ranked_state(&addrs).await;

        let queued = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Any)
            .await;
        assert!(matches!(queued, QuickPlayOutcome::Queued(_)));

        backdate_queue(&mut state.queues.quick_play.lock().await, 10 * bot_after_secs() + 60);
        state.quick_play_tick().await;

        assert!(state.lobbies.lock().await.is_empty(), "no bot without Y");
        assert_eq!(state.queues.quick_play.lock().await.len(), 1, "still searching for players");
    }

    #[tokio::test]
    async fn humans_searcher_never_gets_a_bot() {
        let addrs = ranked_state_addrs(1);
        let (state, _) = ranked_state(&addrs).await;

        state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Humans)
            .await;
        backdate_queue(&mut state.queues.quick_play.lock().await, 10 * bot_after_secs() + 60);
        state.quick_play_tick().await;

        assert!(state.lobbies.lock().await.is_empty());
        assert_eq!(state.queues.quick_play.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn bots_searcher_gets_a_bot_at_once_and_nobody_joins_it() {
        let addrs = ranked_state_addrs(2);
        let (state, _) = ranked_state(&addrs).await;

        let outcome = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bots)
            .await;
        let QuickPlayOutcome::Seated { lobby, .. } = outcome else {
            panic!("expected a bot match at once");
        };
        assert!(lobby.is_bot_match());
        assert_eq!(lobby.max_players(), 2);

        let other = state
            .enter_quick_play(addrs[1], "other".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(other, QuickPlayOutcome::Queued(_)));
    }

    #[tokio::test]
    async fn a_chosen_bot_is_the_one_played() {
        let addrs = ranked_state_addrs(1);
        let (state, _) = ranked_state(&addrs).await;

        let outcome = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bot(1000))
            .await;
        let QuickPlayOutcome::Seated { lobby, .. } = outcome else {
            panic!("expected a bot match at once");
        };
        assert!(lobby.is_bot_match());
        let bot = lobby.ranked_seats().iter().find(|s| s.bot).expect("a bot seat");
        assert_eq!(bot.rating, 1000);
    }

    const STEAM: &str = "steam:0123456789abcdef:touch";

    fn page_key(n: u8) -> crate::identity_keys::Secret {
        crate::identity_keys::Secret::new(format!("{n:02x}").repeat(32))
    }

    /// `addr` says it is STEAM, then wins a bot match.
    async fn wins_as_steam(state: &AppState, addr: SocketAddr, key: Option<u8>) -> Option<crate::identity_keys::Unrated> {
        let key = key.map(page_key);
        let refused = state.identify_client_with_key(addr, STEAM.into(), "LILI".into(), key.as_ref()).await.unwrap();
        let outcome = state.enter_quick_play(addr, "LILI".into(), false, 1, Opponents::Bots).await;
        assert!(matches!(outcome, QuickPlayOutcome::Seated { .. }), "it plays, refused or not");
        state.lobbies.lock().await.first_mut().unwrap().set_all_ready();
        state.quick_play_tick().await;
        state.handle_match_report(addr, 0, None, None, None, None, None).await;
        state.lobbies.lock().await.clear();
        refused
    }

    #[tokio::test]
    async fn another_browser_does_not_play_a_steam_accounts_rated_matches() {
        use crate::identity_keys::Unrated;
        let addrs = ranked_state_addrs(3);
        let (state, ranking) = ranked_state(&addrs).await;
        let matches = || ranking.rating_of(STEAM).map_or(0, |r| r.matches);

        assert_eq!(wins_as_steam(&state, addrs[0], Some(1)).await, None);
        assert_eq!(matches(), 1);
        assert_eq!(wins_as_steam(&state, addrs[1], Some(2)).await, Some(Unrated::OtherKey));
        assert_eq!(matches(), 1, "another key");
        assert_eq!(wins_as_steam(&state, addrs[2], None).await, Some(Unrated::NoKey));
        assert_eq!(matches(), 1, "no key");
        assert_eq!(wins_as_steam(&state, addrs[0], Some(1)).await, None);
        assert_eq!(matches(), 2, "the owner goes on with its rating");
    }

    #[tokio::test]
    async fn a_refused_client_does_not_rename_the_account() {
        let addrs = ranked_state_addrs(2);
        let (state, ranking) = ranked_state(&addrs).await;
        state.identify_client_with_key(addrs[0], STEAM.into(), "LILI".into(), Some(&page_key(1))).await.unwrap();
        state.identify_client_with_key(addrs[1], STEAM.into(), "THIEF".into(), Some(&page_key(2))).await.unwrap();
        assert_eq!(ranking.rating_of(STEAM).unwrap().name, "LILI");
    }

    #[tokio::test]
    async fn the_first_key_ends_the_claims_made_without_one() {
        let addrs = ranked_state_addrs(3);
        let (state, _) = ranked_state(&addrs).await;
        let (sender, mut told) = tokio::sync::mpsc::channel(8);
        state.add_connexion(addrs[0], sender).await.unwrap();
        state.identify_client(addrs[0], "steam:0123456789abcdef:keyboard".into(), "OLD".into()).await.unwrap();
        state.identify_client(addrs[2], "steam:fedcba9876543210:touch".into(), "OTHER".into()).await.unwrap();
        state.identify_client_with_key(addrs[1], STEAM.into(), "LILI".into(), Some(&page_key(1))).await.unwrap();

        let clients = state.clients.lock().await;
        let id = |a: SocketAddr| clients.get(&(a, None)).unwrap().player_id.clone();
        assert_eq!(id(addrs[0]), None, "the older page plays on, unrated");
        assert_eq!(id(addrs[1]).as_deref(), Some(STEAM));
        assert_eq!(id(addrs[2]).as_deref(), Some("steam:fedcba9876543210:touch"), "another account");
        let Ok(axum_typed_websockets::Message::Item(crate::msg::ServerMsg::Notice { text })) = told.try_recv() else { panic!("it is not told") };
        assert_eq!(text, "Not rated: reload the page");
    }

    #[tokio::test]
    async fn a_removed_device_stops_playing_for_the_account_in_its_match() {
        const ACCOUNT: &str = "steam:0123456789abcdef";
        let addrs = ranked_state_addrs(3);
        let (state, ranking) = ranked_state(&addrs).await;
        let matches = || ranking.rating_of(STEAM).map_or(0, |r| r.matches);
        wins_as_steam(&state, addrs[0], Some(1)).await;
        let code = crate::identity_keys::Secret::new(state.identity_keys().new_code(ACCOUNT, &page_key(1)).unwrap());
        assert!(state.identity_keys().link(ACCOUNT, &page_key(2), &code, "second"));
        assert_eq!(wins_as_steam(&state, addrs[1], Some(2)).await, None);
        assert_eq!(matches(), 2, "linked, it is rated");

        let (sender, mut told) = tokio::sync::mpsc::channel(64);
        state.add_connexion(addrs[1], sender).await.unwrap();
        let (sender, mut owner_told) = tokio::sync::mpsc::channel(64);
        state.add_connexion(addrs[0], sender).await.unwrap();
        // The same browser, on another identity: it is not concerned.
        state.identify_client_with_key(addrs[2], "steam:fedcba9876543210:touch".into(), "TWO".into(), Some(&page_key(2))).await.unwrap();
        state.enter_quick_play(addrs[1], "LILI".into(), false, 1, Opponents::Bots).await;
        state.lobbies.lock().await.first_mut().unwrap().set_all_ready();
        state.quick_play_tick().await;
        while told.try_recv().is_ok() {}
        while owner_told.try_recv().is_ok() {}

        let id = state.identity_keys().devices(ACCOUNT, &page_key(2), "").unwrap().into_iter().find(|d| d.this).unwrap().id;
        state.remove_device(ACCOUNT, &page_key(1), &id).await.unwrap();
        assert!(matches!(told.try_recv(), Ok(axum_typed_websockets::Message::Item(crate::msg::ServerMsg::Notice { .. }))));
        assert!(matches!(told.try_recv(), Ok(axum_typed_websockets::Message::Close(None))));
        assert!(owner_told.try_recv().is_err(), "the owner's session goes on");
        state.handle_match_report(addrs[1], 0, None, None, None, None, None).await;
        assert_eq!(matches(), 2, "the match under way counts for nobody's rating");

        let refused = state.identify_client_with_key(addrs[1], STEAM.into(), "LILI".into(), Some(&page_key(2))).await.unwrap();
        assert_eq!(refused, Some(crate::identity_keys::Unrated::OtherKey), "it does not come back");
        let clients = state.clients.lock().await;
        assert_eq!(clients.get(&(addrs[2], None)).unwrap().player_id.as_deref(), Some("steam:fedcba9876543210:touch"));
        assert_eq!(clients.get(&(addrs[0], None)).unwrap().player_id.as_deref(), Some(STEAM));
    }

    #[tokio::test]
    async fn everyone_shares_the_test_account_when_no_page_gives_a_key() {
        let addrs = ranked_state_addrs(2);
        let (state, ranking) = ranked_state(&addrs).await;
        assert_eq!(wins_as_steam(&state, addrs[0], None).await, None);
        assert_eq!(wins_as_steam(&state, addrs[1], None).await, None);
        assert_eq!(ranking.rating_of(STEAM).unwrap().matches, 2);
    }

    #[tokio::test]
    async fn with_the_keys_off_the_shared_account_is_rated_as_before() {
        let addrs = ranked_state_addrs(3);
        let (state, ranking) = ranked_state(&addrs).await;
        let state = state.with_identity_keys(crate::identity_keys::IdentityKeys::turned_off());
        for (n, (addr, key)) in addrs.iter().zip([Some(1), None, Some(2)]).enumerate() {
            assert_eq!(wins_as_steam(&state, *addr, key).await, None);
            assert_eq!(ranking.rating_of(STEAM).unwrap().matches, n as u32 + 1);
        }
        let view = ranking.leaderboard_view(Some(STEAM));
        assert_eq!((view.total, view.own.unwrap().matches), (1, 3));
    }

    #[tokio::test]
    async fn bot_match_starts_on_ready_and_rates_the_human_by_half() {
        let addrs = ranked_state_addrs(1);
        let (state, ranking) = ranked_state(&addrs).await;
        state
            .identify_client(addrs[0], "hf:LILI#14a67b".to_string(), "LILI".to_string())
            .await
            .unwrap();

        state
            .enter_quick_play(addrs[0], "LILI".to_string(), false, 1, Opponents::Bots)
            .await;
        {
            let mut lobbies = state.lobbies.lock().await;
            lobbies.first_mut().unwrap().set_all_ready();
        }
        state.quick_play_tick().await;
        assert!(state.lobbies.lock().await.first().unwrap().in_game());

        state
            .handle_match_report(addrs[0], 0, None, None, None, None, None)
            .await;

        let rating = ranking.rating_of("hf:LILI#14a67b").unwrap();
        let full = crate::glicko::Glicko::default().updated(&[crate::glicko::GameResult {
            opponent_rating: 1000.0,
            opponent_rd: crate::quickplay_ranking::BOT_RD,
            score: 1.0,
        }]);
        assert!((rating.glicko.rating - (crate::glicko::START_RATING + (full.rating - crate::glicko::START_RATING) / 2.0)).abs() < 1e-9);
        assert_eq!(rating.matches, 1);

        let lobbies = state.lobbies.lock().await;
        let seats = lobbies.first().unwrap().ranked_seats().to_vec();
        let human = seats.iter().find(|s| s.seat == 0).unwrap();
        let bot = seats.iter().find(|s| s.seat == 1).unwrap();
        assert!(human.delta.unwrap() > 0 && human.provisional && !human.bot);
        assert_eq!((bot.rating, bot.delta, bot.bot), (1000, None, true));
    }

    #[tokio::test]
    async fn hf_secret_never_reaches_other_clients() {
        let addrs = ranked_state_addrs(2);
        let (state, _) = ranked_state(&addrs).await;
        state
            .identify_client(addrs[0], "hf:LILI#14a67b".to_string(), "LILI#14a67b".to_string())
            .await
            .unwrap();
        state
            .identify_client(addrs[1], "hf:BOB#zz9zz9".to_string(), "BOB".to_string())
            .await
            .unwrap();
        assert!(state
            .identify_client(addrs[1], "hf:BOB#ZZ".to_string(), "BOB".to_string())
            .await
            .is_err());

        state
            .enter_quick_play(addrs[0], "LILI#14a67b".to_string(), false, 1, Opponents::Humans)
            .await;
        let QuickPlayOutcome::Paired { lobby, .. } = state
            .enter_quick_play(addrs[1], "BOB#zz9zz9".to_string(), false, 1, Opponents::Humans)
            .await
        else {
            panic!("expected a pair");
        };

        let mut sent: Vec<String> = vec![serde_json::to_string(&ServerMsg::QuickPlayMatchFound {
            lobby,
            room_peer_id: String::new(),
        })
        .unwrap()];

        {
            let mut lobbies = state.lobbies.lock().await;
            let lobby = lobbies.first_mut().unwrap();
            lobby.set_all_ready();
            lobby.set_in_game(true);
        }
        state.handle_match_report(addrs[0], 1, None, None, None, None, None).await;
        state.handle_match_report(addrs[1], 1, None, None, None, None, None).await;

        let lobby = state.lobbies.lock().await.first().unwrap().clone();
        assert_eq!(lobby.ranked_seats().len(), 2);
        sent.push(serde_json::to_string(&ServerMsg::LobbyUpdate { lobby }).unwrap());
        let view = state.leaderboard_for(addrs[1]).await.unwrap();
        sent.push(
            serde_json::to_string(&ServerMsg::Leaderboard {
                entries: view.entries,
                own: view.own,
                around: view.around,
                total: view.total,
            })
            .unwrap(),
        );
        let profile = state.player_profile_for(addrs[1], Some(2)).await;
        sent.push(serde_json::to_string(&ServerMsg::PlayerProfile { rank: Some(2), profile }).unwrap());

        for json in &sent {
            assert!(!json.contains("14a67b"), "{json}");
            assert!(!json.contains("zz9zz9"), "{json}");
            assert!(!json.contains("hf:"), "{json}");
        }
        assert!(sent[1].contains("\"LILI\"") && sent[1].contains("\"BOB\""));
        assert!(sent[2].contains("\"rank\":2,\"name\":\"LILI\""), "{}", sent[2]);
    }

    #[tokio::test]
    async fn own_profile_works_for_hf_ids() {
        let addrs = ranked_state_addrs(1);
        let (state, _) = ranked_state(&addrs).await;
        state
            .identify_client(addrs[0], "hf:LILI#14a67b".to_string(), "LILI".to_string())
            .await
            .unwrap();

        let profile = state.player_profile_for(addrs[0], None).await.unwrap();
        assert_eq!(profile.rating, Some(1000));
        assert_eq!(profile.provisional, Some(true));
        assert_eq!(profile.matches, Some(0));
        let json = serde_json::to_string(&ServerMsg::PlayerProfile { rank: None, profile: Some(profile) }).unwrap();
        assert!(json.contains("\"provisional\":true") && json.contains("\"matches\":0"));
    }

    /// A launcher that writes its QP_ environment to `out` (the command is split on spaces).
    fn recording_launcher(out: &std::path::Path) -> crate::state::online_bot::OnlineBotConfig {
        let script = out.with_extension("sh");
        std::fs::write(&script, "env | grep '^QP_' | sort > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n").unwrap();
        crate::state::online_bot::OnlineBotConfig::new(
            &format!("sh {} {}", script.display(), out.display()),
            std::time::Duration::from_secs(15),
            Some("ws://127.0.0.1:3170".to_string()),
        )
        .unwrap()
    }

    async fn online_bot_state(
        addrs: &[SocketAddr],
    ) -> (AppState, std::path::PathBuf, std::sync::Arc<crate::quickplay_ranking::QuickPlayRanking>) {
        let out = std::env::temp_dir().join(format!("qp-online-bot-{}", uuid::Uuid::new_v4()));
        let (state, ranking) = ranked_state(addrs).await;
        let state = state.with_online_bot(Some(recording_launcher(&out)));
        (state, out, ranking)
    }

    async fn read_launch(out: &std::path::Path) -> String {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(out) {
                let _ = std::fs::remove_file(out);
                let _ = std::fs::remove_file(out.with_extension("sh"));
                return text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the online bot launcher never ran");
    }

    #[tokio::test]
    async fn online_bot_command_gets_the_match_in_its_environment() {
        let addrs = ranked_state_addrs(1);
        let (state, out, _) = online_bot_state(&addrs).await;

        let QuickPlayOutcome::Seated { lobby, .. } = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bot(833))
            .await
        else {
            panic!("expected the bot match at once");
        };
        assert!(!lobby.is_bot_match(), "no lobby bot while the online bot comes");
        assert_eq!(lobby.players().len(), 1);
        assert_eq!(lobby.free_seats(), 0, "the kept seat is not free");
        let kept = lobby.ranked_seats().iter().find(|s| s.seat == 1).expect("the kept seat shows its rating");
        assert_eq!((kept.rating, kept.bot), (833, true));

        let map_id = lobby.game_data().map_id;
        assert!(
            crate::state::online_bot::DEFAULT_ONLINE_BOT_MAPS.contains(&map_id),
            "a concrete tower of the bot's list, not {}",
            map_id
        );

        let env = read_launch(&out).await;
        let expected = format!(
            "QP_BOT_RATING=833\nQP_IS_WIDE=false\nQP_LOCAL_PLAYERS=1\nQP_MAP_ID={}\nQP_MM_URL=ws://127.0.0.1:3170\nQP_MODE=4\nQP_ROOM_ID={}\n",
            map_id,
            lobby.room_id()
        );
        assert_eq!(env, expected);
    }

    #[test]
    fn online_bot_maps_come_from_the_list_or_the_default() {
        use crate::state::online_bot::{OnlineBotConfig, DEFAULT_ONLINE_BOT_MAPS};
        let config = OnlineBotConfig::new("bot", std::time::Duration::from_secs(1), None).unwrap();
        assert_eq!(config.maps, DEFAULT_ONLINE_BOT_MAPS.to_vec());
        assert_eq!(config.clone().with_maps(Some(" 7, x,-1 ,9")).maps, vec![7, 9]);
        assert_eq!(config.clone().with_maps(Some("")).maps, DEFAULT_ONLINE_BOT_MAPS.to_vec());
        assert_eq!(config.clone().with_maps(None).maps, DEFAULT_ONLINE_BOT_MAPS.to_vec());
        let one = config.with_maps(Some("7"));
        assert!((0..20).all(|_| one.pick_map() == 7));
    }

    #[tokio::test]
    async fn online_bot_match_keeps_its_tower_when_it_starts() {
        let addrs = ranked_state_addrs(2);
        let out = std::env::temp_dir().join(format!("qp-online-bot-{}", uuid::Uuid::new_v4()));
        let (state, _) = ranked_state(&addrs).await;
        let state = state.with_online_bot(Some(recording_launcher(&out).with_maps(Some("10"))));
        state
            .identify_client(addrs[1], "local:tfbot-0123456789abcdef".to_string(), "TFBOT".to_string())
            .await
            .unwrap();

        let QuickPlayOutcome::Seated { lobby, .. } = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bots)
            .await
        else {
            panic!("expected the bot match at once");
        };
        assert_eq!(lobby.game_data().map_id, 10);
        assert!(read_launch(&out).await.contains("QP_MAP_ID=10\n"));

        state
            .join_lobby(lobby.room_id(), addrs[1], "TFBOT".to_string(), true, 1)
            .await
            .expect("the network bot takes the kept seat");
        let mut lobbies = state.lobbies.lock().await;
        let lobby = lobbies.first_mut().unwrap();
        lobby.set_quick_play_mode();
        assert_eq!(lobby.game_data().map_id, 10, "the online bot's tower at the start");
        assert_eq!(lobby.game_data().mode, crate::constants::HEAD_HUNTERS_MODE);
    }

    #[tokio::test]
    async fn online_bot_seat_refuses_humans_and_other_local_clients() {
        let addrs = ranked_state_addrs(3);
        let (state, out, _) = online_bot_state(&addrs).await;
        state
            .identify_client(addrs[2], "local:someone".to_string(), "OTHER".to_string())
            .await
            .unwrap();

        let QuickPlayOutcome::Seated { lobby, .. } = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bots)
            .await
        else {
            panic!("expected the bot match at once");
        };
        read_launch(&out).await;

        let searching = state
            .enter_quick_play(addrs[1], "human".to_string(), false, 1, Opponents::Humans)
            .await;
        assert!(matches!(searching, QuickPlayOutcome::Queued(_)), "a searcher never gets the kept seat");
        state.exit_quick_play(addrs[1]).await;

        for addr in [addrs[1], addrs[2]] {
            let joined = state
                .join_lobby(lobby.room_id(), addr, "intruder".to_string(), true, 1)
                .await;
            assert!(joined.is_err(), "only a network bot takes the kept seat");
        }
        let lobbies = state.lobbies.lock().await;
        assert_eq!(lobbies.first().unwrap().players().len(), 1);
    }

    #[tokio::test]
    async fn online_bot_takes_its_seat_and_is_rated_as_a_network_bot() {
        let addrs = ranked_state_addrs(2);
        let (state, out, ranking) = online_bot_state(&addrs).await;
        state
            .identify_client(addrs[0], "hf:LILI#14a67b".to_string(), "LILI".to_string())
            .await
            .unwrap();
        state
            .identify_client(addrs[1], "local:tfbot-0123456789abcdef".to_string(), "TFBOT".to_string())
            .await
            .unwrap();

        let QuickPlayOutcome::Seated { lobby, .. } = state
            .enter_quick_play(addrs[0], "LILI".to_string(), false, 1, Opponents::Bot(667))
            .await
        else {
            panic!("expected the bot match at once");
        };
        read_launch(&out).await;

        let (joined, _) = state
            .join_lobby(lobby.room_id(), addrs[1], "TFBOT".to_string(), true, 1)
            .await
            .expect("the network bot takes the kept seat");
        let bot = joined.players().into_iter().find(|p| p.addr() == addrs[1].to_string()).unwrap();
        assert_eq!(bot.seat(), 1);
        assert!(joined.is_full() && !joined.is_bot_match());
        let shown = joined.ranked_seats().iter().find(|s| s.seat == 1).unwrap();
        assert_eq!((shown.rating, shown.bot), (667, true), "the asked rating until the bot is rated");

        // Seated, it is never replaced by the lobby bot.
        state.lobbies.lock().await.first_mut().unwrap().backdate_online_bot_seat(3600);
        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await.first().unwrap().is_bot_match());

        {
            let mut lobbies = state.lobbies.lock().await;
            let lobby = lobbies.first_mut().unwrap();
            lobby.set_all_ready();
            lobby.set_in_game(true);
        }
        state.handle_match_report(addrs[0], 0, None, None, None, None, None).await;
        state.handle_match_report(addrs[1], 0, None, None, None, None, None).await;

        let human = ranking.rating_of("hf:LILI#14a67b").unwrap();
        let bot = ranking.rating_of("local:tfbot-0123456789abcdef").unwrap();
        assert_eq!((human.matches, bot.matches), (1, 1));
        let human_gain = human.glicko.rating - crate::glicko::START_RATING;
        let bot_loss = crate::glicko::START_RATING - bot.glicko.rating;
        assert!(human_gain > 0.0 && (human_gain - 4.0 * bot_loss).abs() < 1e-9, "the quarter rule");

        let lobbies = state.lobbies.lock().await;
        let shown = lobbies.first().unwrap().ranked_seats().iter().find(|s| s.seat == 1).unwrap().clone();
        assert_eq!(shown.rating, bot.display_rating(), "its own rating once it has one");
        assert!(!shown.bot);
    }

    #[tokio::test]
    async fn lobby_bot_plays_when_no_online_bot_came() {
        let addrs = ranked_state_addrs(1);
        let (state, out, _) = online_bot_state(&addrs).await;

        state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bot(1000))
            .await;
        read_launch(&out).await;
        state.lobbies.lock().await.first_mut().unwrap().set_all_ready();

        state.quick_play_tick().await;
        assert!(!state.lobbies.lock().await.first().unwrap().is_bot_match(), "still waiting");

        state
            .lobbies
            .lock()
            .await
            .first_mut()
            .unwrap()
            .backdate_online_bot_seat(crate::state::online_bot::DEFAULT_ONLINE_BOT_WAIT_SECS);
        state.quick_play_tick().await;

        let lobbies = state.lobbies.lock().await;
        let lobby = lobbies.first().unwrap();
        assert!(lobby.is_bot_match(), "the lobby bot after the wait");
        assert!(lobby.in_game(), "the ready player starts with the lobby bot");
        assert!(lobby.online_bot_waiting().is_none());
        assert_eq!(lobby.game_data().map_id, -1, "the lobby bot plays a random tower");
        let bot = lobby.ranked_seats().iter().find(|s| s.bot).unwrap();
        assert_eq!((bot.seat, bot.rating), (1, 1000));
    }

    #[tokio::test]
    async fn without_online_bot_command_the_lobby_bot_plays_at_once() {
        let addrs = ranked_state_addrs(1);
        let (state, _) = ranked_state(&addrs).await;
        assert!(state.online_bot().is_none());

        let QuickPlayOutcome::Seated { lobby, .. } = state
            .enter_quick_play(addrs[0], "solo".to_string(), false, 1, Opponents::Bots)
            .await
        else {
            panic!("expected the bot match at once");
        };
        assert!(lobby.is_bot_match());
        assert!(!lobby.has_online_bot_seat());
        assert_eq!(lobby.players().len(), 2);
        assert_eq!(lobby.game_data().map_id, -1, "a random tower");

        state.lobbies.lock().await.first_mut().unwrap().set_all_ready();
        state.quick_play_tick().await;
        let lobbies = state.lobbies.lock().await;
        let lobby = lobbies.first().unwrap();
        assert!(lobby.in_game());
        assert_eq!(lobby.game_data().map_id, -1, "still a random tower at the start");
    }
}
