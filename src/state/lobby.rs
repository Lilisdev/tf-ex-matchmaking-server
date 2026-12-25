use std::collections::{HashMap, HashSet};
use std::time::Instant;

use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::identity::public_name;
use crate::constants::{MAX_LOCAL_PLAYERS, MAX_PLAYERS, SERIES_TEAM_SIZE, TEAM_DEATHMATCH_MODE};
use crate::services::geoip::Location;
use crate::state::connectivity::{peers_of, Connectivity, ConnectivityUpdate, PeerPair};
use crate::state::series::Series;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum EndGameChoice {
    Rematch,
    Archer,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct EndGameVote {
    #[serde(skip)]
    pub addr: String,
    #[serde(default)]
    pub room_peer_id: String,
    pub choice: EndGameChoice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Mod {
    name: String,
    data: HashMap<String, String>,
}

impl Mod {
    pub fn new(name: String, data: HashMap<String, String>) -> Self {
        Self { name, data }
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn data(&self) -> HashMap<String, String> {
        self.data.clone()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum LobbyKind {
    #[default]
    Standard,
    QuickPlay,
    Private,
    Ranked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Departure {
    Left,
    Disconnected,
    LinkLost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RankedSeat {
    pub seat: usize,
    pub rating: i32,
    pub provisional: bool,
    pub delta: Option<i32>,
    /// Hyperfold: a bot seat (fixed reference rating, never updated).
    #[serde(default)]
    pub bot: bool,
}

/// Hyperfold: a Quick Play bot's fixed reference rating, by seat.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickPlayBot {
    pub seat: usize,
    pub rating: i32,
}

/// Hyperfold: a Quick Play bot seat kept for an online bot (a `local:tfbot-` client) the server
/// launched (`QP_ONLINE_BOT_CMD`): only such a client takes it; the ladder rating it was asked
/// for is shown on it while it is empty.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnlineBotSeat {
    pub seat: usize,
    pub rating: i32,
    pub requested_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Lobby {
    name: String,
    room_id: String,
    #[serde(default)]
    max_players: usize,
    players: Vec<Player>,
    spectators: Vec<Player>,
    game_data: GameData,
    end_game_choice: Option<Vec<EndGameVote>>,
    #[serde(default)]
    in_game: bool,
    #[serde(default)]
    match_players: Vec<Player>,
    mods: Vec<Mod>,
    #[serde(default)]
    kind: LobbyKind,
    #[serde(default)]
    join_code: Option<String>,
    #[serde(default)]
    series: Option<Series>,
    #[serde(default)]
    ranked_seats: Vec<RankedSeat>,
    #[serde(default)]
    relayed_pairs: Vec<PeerPair>,
    #[serde(default)]
    is_checking_connections: bool,
    #[serde(default)]
    is_report_enabled: bool,
    #[serde(default)]
    is_spectator_hosted: bool,
    /// Hyperfold: the host is on its lobby settings screen (the others show it waiting).
    #[serde(default)]
    host_editing: bool,
    /// Hyperfold: seats the host closed (nobody joins them; they count as taken).
    #[serde(default)]
    closed_seats: Vec<usize>,
    /// Hyperfold: the code kept while the lobby is OFF (no code, nobody joins).
    #[serde(skip)]
    kept_code: Option<String>,
    /// Hyperfold: the fixed ratings of the bots the server seated in this Quick Play lobby.
    #[serde(skip)]
    quick_play_bots: Vec<QuickPlayBot>,
    /// Hyperfold: the seat kept for an online bot (until the lobby bot replaces it).
    #[serde(skip)]
    online_bot_seat: Option<OnlineBotSeat>,
    #[serde(skip)]
    pub(super) versus_pending: Option<super::versus_bot::Reservation>,
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    server_bots: Vec<String>,
    /// Hyperfold: the devices that lost the connection in this match, and the votes to remove them.
    #[serde(skip)]
    away: Vec<super::away::Away>,
    #[serde(skip)]
    removal_votes: Vec<super::away::RemovalVote>,
    /// Players who just came back: their link to the others may still be missing, nobody votes against them for a while.
    #[serde(skip)]
    returned: Vec<(String, Instant)>,
    #[serde(skip)]
    origin: Option<Location>,
    #[serde(skip)]
    membership_changed_at: Option<Instant>, //When a player deselect, select, change archers,...
    #[serde(skip)]
    all_ready_since: Option<Instant>,
    #[serde(skip)]
    in_game_since: Option<Instant>,
    #[serde(skip)]
    connectivity: Connectivity,
    #[serde(skip)]
    connection_switched_at: Option<Instant>,
    #[serde(skip)]
    is_connectivity_settled: bool,
}

impl Lobby {
    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn game_data(&self) -> GameData {
        self.game_data.clone()
    }

    pub fn players(&self) -> Vec<Player> {
        self.players.clone()
    }

    pub fn spectators(&self) -> Vec<Player> {
        self.spectators.clone()
    }

    pub fn has_spectator(&self, room_peer_id: &str) -> bool {
        self.spectators
            .iter()
            .any(|spectator| spectator.room_peer_id == room_peer_id)
    }

    pub fn room_id(&self) -> String {
        self.room_id.clone()
    }

    pub fn mods(&self) -> Vec<Mod> {
        self.mods.clone()
    }

    pub fn in_game(&self) -> bool {
        self.in_game
    }

    pub fn match_players(&self) -> &[Player] {
        &self.match_players
    }

    pub fn kind(&self) -> LobbyKind {
        self.kind
    }

    #[cfg(test)]
    pub fn set_kind(&mut self, kind: LobbyKind) {
        self.kind = kind;
    }

    pub fn join_code(&self) -> Option<String> {
        self.join_code.clone()
    }

    pub fn is_spectator_hosted(&self) -> bool {
        self.is_spectator_hosted
    }

    pub fn is_awaiting_players(&self) -> bool {
        self.is_spectator_hosted && self.players.is_empty() && !self.spectators.is_empty()
    }

    pub fn is_hostless(&self) -> bool {
        !self.is_awaiting_players() && !self.players.iter().any(|p| p.is_host)
    }

    pub fn origin(&self) -> Option<Location> {
        self.origin.clone()
    }

    pub fn relayed_pairs(&self) -> &[PeerPair] {
        &self.relayed_pairs
    }

    pub fn is_checking_connections(&self) -> bool {
        self.connectivity
            .is_checking(&self.player_peers(), &peers_of(&self.relayed_pairs))
    }

    pub fn is_connectivity_settled(&self) -> bool {
        self.is_connectivity_settled
    }

    pub fn has_working_routes(&self) -> bool {
        self.connectivity
            .has_working_routes(&self.player_peers(), &self.relayed_pairs)
    }

    pub fn record_measured(&mut self, addr: &str, peer: &str) -> bool {
        let Some(own) = self
            .players
            .iter()
            .find(|p| p.addr == addr)
            .map(|p| p.room_peer_id.clone())
        else {
            return false;
        };

        if own == peer || !self.players.iter().any(|p| p.room_peer_id == peer) {
            return false;
        }

        self.connectivity.record_reached(&own, peer);

        self.refresh_checking_connections()
    }

    pub fn update_connectivity(
        &mut self,
        is_relay_available: bool,
        relay_confirmed: &HashSet<String>,
    ) -> ConnectivityUpdate {
        let now = Instant::now();
        let peers = self.player_peers();

        let failed_pairs = self
            .connectivity
            .update_direct(&peers, now)
            .into_iter()
            .filter_map(|(a, b)| Some((self.addr_of_peer(&a)?, self.addr_of_peer(&b)?)))
            .collect();

        let relayed_pairs = if is_relay_available {
            self.connectivity.failed_pairs(&peers)
        } else {
            vec![]
        };

        let relay_peers = peers_of(&relayed_pairs);

        let unreachable_peers = if relay_peers.is_empty() {
            self.connectivity.clear_relay();
            vec![]
        } else {
            self.connectivity
                .update_relay(&relay_peers, relay_confirmed, now);
            self.connectivity.relay_unreachable()
        };

        let relayed_pairs: Vec<PeerPair> = relayed_pairs
            .into_iter()
            .filter(|(a, b)| !unreachable_peers.contains(a) && !unreachable_peers.contains(b))
            .collect();

        let unreachable: Vec<String> = unreachable_peers
            .iter()
            .filter_map(|peer| self.addr_of_peer(peer))
            .collect();

        for addr in &unreachable {
            self.remove_player_or_spectator(addr.clone());
        }

        if !unreachable.is_empty() {
            self.promote_host_if_needed();
        }

        let has_relayed_pairs_changed = relayed_pairs != self.relayed_pairs;
        self.relayed_pairs = relayed_pairs;

        if has_relayed_pairs_changed {
            self.connection_switched_at = Some(now);
        }

        let update = ConnectivityUpdate {
            failed_pairs,
            unreachable,
            has_relayed_pairs_changed,
            has_checking_changed: self.refresh_checking_connections(),
            is_relay_down: self.connectivity.should_report_relay_down(),
        };

        self.is_connectivity_settled = self
            .connectivity
            .is_settled(&self.player_peers(), &peers_of(&self.relayed_pairs));

        update
    }

    fn refresh_checking_connections(&mut self) -> bool {
        let is_checking = self.is_checking_connections();
        let has_changed = is_checking != self.is_checking_connections;

        self.is_checking_connections = is_checking;

        has_changed
    }

    fn player_peers(&self) -> Vec<String> {
        let mut peers: Vec<String> = vec![];

        for player in &self.players {
            if !peers.contains(&player.room_peer_id) {
                peers.push(player.room_peer_id.clone());
            }
        }

        peers
    }

    pub fn peer_count(&self) -> usize {
        self.player_peers().len()
    }

    pub fn seats_from(&self, addr: &str) -> Vec<usize> {
        self.players
            .iter()
            .filter(|p| p.addr == addr)
            .map(|p| p.seat)
            .collect()
    }

    pub fn free_seats(&self) -> usize {
        self.max_players()
            .saturating_sub(self.players.len())
            .saturating_sub(self.closed_empty_seats())
            .saturating_sub(usize::from(self.online_bot_waiting().is_some()))
    }

    fn addr_of_peer(&self, peer: &str) -> Option<String> {
        self.players
            .iter()
            .find(|p| p.room_peer_id == peer)
            .map(|p| p.addr.clone())
    }

    pub fn series(&self) -> Option<&Series> {
        self.series.as_ref()
    }

    pub fn series_mut(&mut self) -> Option<&mut Series> {
        self.series.as_mut()
    }

    pub fn is_series_lobby(&self) -> bool {
        self.game_data.best_of > 0
    }

    pub fn series_in_progress(&self) -> bool {
        self.series.as_ref().is_some_and(|s| s.is_in_progress())
    }

    pub fn is_live(&self) -> bool {
        self.in_game || self.series_in_progress()
    }

    pub fn all_players_ready(&self) -> bool {
        !self.players.is_empty() && self.players.iter().all(|p| p.ready)
    }

    pub fn is_team_mode(&self) -> bool {
        self.game_data.mode == TEAM_DEATHMATCH_MODE
    }

    pub fn start_series(&mut self) -> Result<(), String> {
        let sides = self.series_sides()?;

        self.series = Some(Series::new(self.game_data.best_of as u32, sides));

        Ok(())
    }

    fn series_sides(&self) -> Result<Vec<Vec<usize>>, String> {
        let mut seats: Vec<usize> = self.players.iter().map(|p| p.seat).collect();
        seats.sort_unstable();

        if seats.len() == 2 {
            return Ok(seats.into_iter().map(|seat| vec![seat]).collect());
        }

        if !self.is_team_mode() || seats.len() != 2 * SERIES_TEAM_SIZE {
            return Err("A series needs a 1v1 or a 2v2 team deathmatch".to_string());
        }

        let sides: Vec<Vec<usize>> = (0..2)
            .map(|team| {
                let mut side: Vec<usize> = self
                    .players
                    .iter()
                    .filter(|p| p.team == team)
                    .map(|p| p.seat)
                    .collect();
                side.sort_unstable();
                side
            })
            .collect();

        if sides.iter().any(|side| side.len() != SERIES_TEAM_SIZE) {
            return Err("A 2v2 series needs two full teams".to_string());
        }

        Ok(sides)
    }

    pub fn begin_series_game(&mut self) -> Option<i32> {
        let map_id = self.series.as_mut()?.begin_game()?;
        self.game_data.map_id = map_id;

        Some(map_id)
    }

    pub fn abort_series(&mut self, reason: &str) -> bool {
        match self.series.as_mut() {
            Some(series) if series.is_in_progress() => {
                series.abort(reason);
                true
            }
            _ => false,
        }
    }

    pub fn ranked_seats(&self) -> &[RankedSeat] {
        &self.ranked_seats
    }

    pub fn set_ranked_seats(&mut self, seats: Vec<RankedSeat>) {
        self.ranked_seats = seats;
    }

    pub fn set_ranked_result(&mut self, seat: usize, rating: f64, provisional: bool, delta: f64) {
        if let Some(entry) = self.ranked_seats.iter_mut().find(|s| s.seat == seat) {
            entry.rating = rating.round() as i32;
            entry.provisional = provisional;
            entry.delta = Some(delta.round() as i32);
        }
    }

    /// Hyperfold: seats a Quick Play bot (a ready bot of the host's device) with a fixed rating.
    pub fn add_quick_play_bot(&mut self, seat: usize, rating: i32) -> Result<(), String> {
        self.add_bot(seat)?;
        if let Some(bot) = self.players.iter_mut().find(|p| p.seat == seat) {
            bot.ready = true;
        }
        self.quick_play_bots.retain(|b| b.seat != seat);
        self.quick_play_bots.push(QuickPlayBot { seat, rating });
        Ok(())
    }

    /// Hyperfold: keeps an empty seat for an online bot asked for at `rating` (nobody else
    /// takes it; `seat_online_bot` seats the bot, `replace_online_bot` the lobby bot). The match
    /// plays the tower `map_id` (the bot's engine starts only from a concrete tower), kept at the
    /// start by `set_quick_play_mode` while the seat is the online bot's.
    pub fn reserve_online_bot_seat(&mut self, seat: usize, rating: i32, map_id: i32) -> Result<(), String> {
        if seat >= self.max_players() {
            return Err(format!("No seat {}", seat));
        }
        if self.players.iter().any(|p| p.seat == seat) {
            return Err(format!("Seat {} is taken", seat));
        }
        self.online_bot_seat = Some(OnlineBotSeat {
            seat,
            rating,
            requested_at: Instant::now(),
        });
        self.game_data.map_id = map_id;
        Ok(())
    }

    /// A lobby with a seat kept for an online bot (filled or not): nobody else joins it.
    pub fn has_online_bot_seat(&self) -> bool {
        self.online_bot_seat.is_some()
    }

    /// The seat kept for an online bot (filled or not).
    pub fn online_bot_seat(&self) -> Option<OnlineBotSeat> {
        self.online_bot_seat
    }

    /// The seat kept for an online bot while nobody sits on it.
    pub fn online_bot_waiting(&self) -> Option<OnlineBotSeat> {
        self.online_bot_seat
            .filter(|kept| !self.players.iter().any(|p| p.seat == kept.seat))
    }

    /// Seats the online bot's main player on the kept seat.
    pub fn seat_online_bot(&mut self, mut member: Player) -> Result<(), String> {
        let kept = self
            .online_bot_waiting()
            .ok_or("No seat waits for an online bot".to_string())?;
        member.seat = kept.seat;
        member.server_bot = true;
        self.players.push(member);
        self.membership_changed_at = Some(Instant::now());
        self.is_connectivity_settled = false;
        self.refresh_checking_connections();
        Ok(())
    }

    /// The fallback: the lobby bot of the host's device (`add_quick_play_bot`) on the seat that
    /// still waits for an online bot. Returns false when no seat waits.
    pub fn replace_online_bot(&mut self) -> Result<bool, String> {
        let Some(kept) = self.online_bot_waiting() else {
            return Ok(false);
        };
        self.online_bot_seat = None;
        // The lobby bot plays a random tower, as without an online bot.
        self.game_data.map_id = -1;
        // The players who readied while waiting stay ready (add_bot unreadies them).
        let ready: Vec<usize> = self.players.iter().filter(|p| p.ready).map(|p| p.seat).collect();
        self.add_quick_play_bot(kept.seat, kept.rating)?;
        for p in self.players.iter_mut().filter(|p| ready.contains(&p.seat)) {
            p.ready = true;
        }
        Ok(true)
    }

    #[cfg(test)]
    pub fn backdate_online_bot_seat(&mut self, secs: u64) {
        if let Some(kept) = self.online_bot_seat.as_mut() {
            kept.requested_at = Instant::now() - std::time::Duration::from_secs(secs);
        }
    }

    /// A Quick Play match the server made against a bot (nobody else joins it).
    /// Hyperfold (user, 11/12): Quick Play plays a random Versus tower at once, in
    /// `QUICK_PLAY_MODE`. Called when the match starts. An online
    /// bot match keeps the concrete tower `reserve_online_bot_seat` chose.
    pub fn set_quick_play_mode(&mut self) {
        self.game_data.mode = QUICK_PLAY_MODE;
        if self.online_bot_seat.is_none() {
            self.game_data.map_id = -1;
        }
    }

    pub fn is_bot_match(&self) -> bool {
        !self.quick_play_bots.is_empty()
    }

    /// Bots are always ready (their device's player readies only itself).
    pub fn ready_bots(&mut self) {
        for p in self.players.iter_mut().filter(|p| p.is_bot()) {
            p.ready = true;
        }
    }

    /// Seats of bots with their fixed rating (bots the host added itself rate `default_rating`).
    pub fn bot_ratings(&self, default_rating: i32) -> Vec<QuickPlayBot> {
        self.players
            .iter()
            .filter(|p| p.is_bot())
            .map(|p| QuickPlayBot {
                seat: p.seat,
                rating: self
                    .quick_play_bots
                    .iter()
                    .find(|b| b.seat == p.seat)
                    .map(|b| b.rating)
                    .unwrap_or(default_rating),
            })
            .collect()
    }

    pub fn secs_since_membership_change(&self) -> u64 {
        self.membership_changed_at
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(u64::MAX)
    }

    pub fn secs_since_connection_switch(&self) -> u64 {
        self.connection_switched_at
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(u64::MAX)
    }

    pub fn secs_since_all_ready(&mut self) -> Option<u64> {
        if self.players.is_empty() || self.players.iter().any(|p| !p.ready) {
            self.all_ready_since = None;
            return None;
        }

        let started = *self.all_ready_since.get_or_insert_with(Instant::now);

        Some(started.elapsed().as_secs())
    }

    pub fn promote_host_if_needed(&mut self) {
        // Hyperfold: every lobby keeps a host. When the host's device leaves, the crown goes to
        // the main player of the device on the lowest seat (as TowerReFall), not only in Quick
        // Play and Ranked lobbies.
        if self.players.is_empty()
            || self.players.iter().any(|p| p.is_host)
        {
            return;
        }

        if let Some(lowest) = self
            .players
            .iter_mut()
            .filter(|p| !p.is_guest())
            .min_by_key(|p| p.seat)
        {
            lowest.is_host = true;
        }
    }

    pub fn set_in_game(&mut self, in_game: bool) {
        if in_game {
            self.host_editing = false;
        }
        self.in_game_since = in_game.then(Instant::now);
        self.in_game = in_game;
        self.match_players = if in_game {
            self.players.clone()
        } else {
            vec![]
        };
    }

    pub fn match_duration_secs(&self) -> Option<f64> {
        self.in_game_since
            .map(|since| since.elapsed().as_secs_f64())
    }

    pub fn take_match_duration_secs(&mut self) -> Option<f64> {
        self.in_game_since
            .take()
            .map(|since| since.elapsed().as_secs_f64())
    }

    pub fn end_game_choice(&self) -> Option<Vec<EndGameVote>> {
        self.end_game_choice.clone()
    }

    pub fn live_end_game_votes(&self) -> Vec<EndGameVote> {
        self.end_game_choice
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|vote| self.players.iter().any(|p| p.addr() == vote.addr))
            .collect()
    }

    pub fn players_without_choice(&self) -> Vec<String> {
        let votes = self.live_end_game_votes();
        let mut addrs: Vec<String> = vec![];

        for addr in self.players.iter().map(|p| p.addr()) {
            if !votes.iter().any(|vote| vote.addr == addr) && !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }

        addrs
    }

    pub fn update_player(&mut self, addr: &str, player: Player) {
        let index = self
            .players
            .iter()
            .position(|p| p.addr == addr && p.seat == player.seat)
            .or_else(|| {
                self.players
                    .iter()
                    .position(|p| p.addr == addr && !p.is_guest())
            });

        let Some(p) = index.map(|index| &mut self.players[index]) else {
            return;
        };

        let custom_variants = if player.custom_variants.is_empty() {
            std::mem::take(&mut p.custom_variants)
        } else {
            player.custom_variants.clone()
        };

        let name = if p.is_guest() {
            std::mem::take(&mut p.name)
        } else {
            public_name(&player.name)
        };

        *p = Player {
            name,
            addr: std::mem::take(&mut p.addr),
            room_peer_id: std::mem::take(&mut p.room_peer_id),
            is_host: p.is_host,
            server_bot: p.server_bot,
            bot_kind: p.bot_kind.take(),
            seat: p.seat,
            local_index: p.local_index,
            custom_variants,
            ..player
        };
    }

    /// A player lost the connection. False: nothing to keep (a spectator, a bot; in a lobby: nobody else, Quick Play, a series).
    pub fn mark_away(&mut self, addr: &str) -> bool {
        if !self.players.iter().any(|p| p.addr == addr && !p.server_bot) {
            return false;
        }
        if !self.in_game {
            let shared = matches!(self.kind, LobbyKind::Standard | LobbyKind::Private) && self.series.is_none()
                && self.players.iter().any(|p| p.addr != addr && !p.server_bot);
            if !shared {
                return false;
            }
            self.players.iter_mut().filter(|p| p.addr == addr).for_each(|p| p.ready = false);
        }
        if !self.away.iter().any(|a| a.addr == addr) {
            // Votes from an earlier trouble do not count against this absence.
            self.removal_votes.retain(|v| v.target != addr || v.renewed.elapsed() < super::away::VOTE_LASTS);
            self.away.push(super::away::Away { addr: addr.to_string(), since: Instant::now(), in_match: self.in_game });
        }
        true
    }

    pub fn back(&mut self, addr: &str) {
        let lost = self.away.len();
        self.away.retain(|a| a.addr != addr);
        self.removal_votes.retain(|v| v.target != addr);
        self.returned.retain(|(back, at)| back != addr && at.elapsed() < super::away::VOTE_AFTER);
        if self.away.len() < lost {
            self.returned.push((addr.to_string(), Instant::now()));
        }
    }

    pub fn has_people(&self) -> bool {
        self.players.iter().any(|p| !p.server_bot)
    }

    pub fn away_addrs(&self) -> Vec<String> {
        self.away.iter().map(|a| a.addr.clone()).collect()
    }

    pub fn addr_of_person(&self, room_peer_id: &str) -> Option<String> {
        self.players.iter().find(|p| p.room_peer_id == room_peer_id && !p.server_bot).map(|p| p.addr.clone())
    }

    /// The same device on another connection.
    pub fn move_member(&mut self, old: &str, new: &str) {
        for p in self.players.iter_mut().chain(self.match_players.iter_mut()).filter(|p| p.addr == old) {
            p.addr = new.to_string();
        }
        for v in self.end_game_choice.iter_mut().flatten().filter(|v| v.addr == old) {
            v.addr = new.to_string();
        }
        for a in self.away.iter_mut().filter(|a| a.addr == old) {
            a.addr = new.to_string();
        }
        for v in self.removal_votes.iter_mut() {
            if v.target == old { v.target = new.to_string(); }
            if v.voter == old { v.voter = new.to_string(); }
        }
    }

    /// The devices of people who are here now.
    fn present(&self) -> Vec<&str> {
        let mut here: Vec<&str> = self.players.iter()
            .filter(|p| !p.server_bot && !self.away.iter().any(|a| a.addr == p.addr)).map(|p| p.addr.as_str()).collect();
        here.sort_unstable();
        here.dedup();
        here
    }

    /// True once more than half of the other people present want `target` out.
    pub fn vote_out(&mut self, voter: &str, target: &str) -> Result<bool, String> {
        if !self.in_game || voter == target || !self.present().contains(&voter) {
            return Err("No vote here".into());
        }
        if self.players.iter().any(|p| p.addr == target && p.server_bot) {
            return Err("Not a player".into());
        }
        // Its connection to the server may be fine and only the game's link lost: the devices measure that themselves.
        if self.away.iter().any(|a| a.addr == target && a.since.elapsed() < super::away::VOTE_AFTER) {
            return Err("Too early".into());
        }
        if self.returned.iter().any(|(back, at)| back == target && at.elapsed() < super::away::VOTE_AFTER) {
            return Err("Just came back".into());
        }
        // Still connected: only the game's link may be lost, and the server cannot see it. The voters must then insist: a vote
        // not sent again is forgotten, and nothing is decided before the first has stood as long as an absence.
        let connected = !self.away.iter().any(|a| a.addr == target);
        if connected {
            self.removal_votes.retain(|v| v.target != target || v.renewed.elapsed() < super::away::VOTE_LASTS);
        }
        let now = Instant::now();
        match self.removal_votes.iter_mut().find(|v| v.target == target && v.voter == voter) {
            Some(vote) => vote.renewed = now,
            None => self.removal_votes.push(super::away::RemovalVote { target: target.to_string(), voter: voter.to_string(), since: now, renewed: now }),
        }
        if connected && !self.removal_votes.iter().any(|v| v.target == target && v.since.elapsed() >= super::away::VOTE_AFTER) {
            return Ok(false);
        }
        let voters: Vec<&str> = self.present().into_iter().filter(|a| *a != target).collect();
        let votes = self.removal_votes.iter().filter(|v| v.target == target && voters.contains(&v.voter.as_str())).count();
        Ok(votes * 2 > voters.len())
    }

    /// Lost players nobody waits for: their match is over, or nobody else has been there for a minute; in a lobby, a minute.
    pub fn no_longer_awaited(&self) -> Vec<String> {
        let alone = self.present().is_empty();
        self.away.iter().filter(|a| if a.in_match {
            !self.in_game || (alone && a.since.elapsed() >= super::away::ALONE_FOR)
        } else {
            a.since.elapsed() >= super::away::LOBBY_FOR
        }).map(|a| a.addr.clone()).collect()
    }

    #[cfg(test)]
    pub fn set_quick_play_kind(&mut self) { self.kind = LobbyKind::QuickPlay; }

    #[cfg(test)]
    pub fn age_away(&mut self, by: std::time::Duration) {
        for a in self.away.iter_mut() { a.since -= by; }
        for (_, at) in self.returned.iter_mut() { *at -= by; }
    }

    #[cfg(test)]
    pub fn age_votes(&mut self, since: std::time::Duration, renewed: std::time::Duration) {
        for v in self.removal_votes.iter_mut() { v.since -= since; v.renewed -= renewed; }
    }

    pub fn has_member(&self, addr: &str) -> bool {
        self.players.iter().any(|p| p.addr() == addr)
            || self.spectators.iter().any(|p| p.addr() == addr)
    }

    pub fn add_player(&mut self, mut player: Player) {
        player.seat = self.first_free_seat();
        self.players.push(player);
        self.membership_changed_at = Some(Instant::now());
        self.is_connectivity_settled = false;
        self.refresh_checking_connections();
    }

    pub fn add_guests(&mut self, owner: &Player, local_players: usize) {
        for local_index in 1..local_players {
            self.add_player(Player::guest_from(owner, local_index));
        }
    }

    pub fn add_player_device(&mut self, owner: Player, local_players: usize) {
        let guests_owner = owner.clone();

        self.add_player(owner);
        self.add_guests(&guests_owner, local_players);
    }

    fn first_free_seat(&self) -> usize {
        (0..MAX_PLAYERS)
            .find(|seat| {
                !self.players.iter().any(|p| p.seat == *seat) && !self.closed_seats.contains(seat)
            })
            .or_else(|| (0..MAX_PLAYERS).find(|seat| !self.players.iter().any(|p| p.seat == *seat)))
            .unwrap_or(self.players.len())
    }

    /// Closed seats nobody sits on, below the lobby's size.
    fn closed_empty_seats(&self) -> usize {
        let max = self.max_players();
        self.closed_seats
            .iter()
            .filter(|seat| **seat < max && !self.players.iter().any(|p| p.seat == **seat))
            .count()
    }

    pub fn is_host_addr(&self, addr: &str) -> bool {
        self.players.iter().any(|p| p.addr == addr && p.is_host)
    }

    pub fn host_editing(&self) -> bool {
        self.host_editing
    }

    pub fn set_host_editing(&mut self, editing: bool) {
        self.host_editing = editing;
    }

    /// Hyperfold: "public" (listed, joined by its code too), "private" (joined by its code only)
    /// or "off" (nobody joins).
    pub fn visibility(&self) -> &'static str {
        match (self.kind, self.join_code.is_some()) {
            (LobbyKind::Private, false) => "off",
            (LobbyKind::Private, true) => "private",
            _ => "public",
        }
    }

    /// Hyperfold: sets the visibility; `fresh` gives a code when the lobby has none to restore.
    pub fn set_visibility(&mut self, visibility: &str, fresh: impl FnOnce() -> String) -> Result<(), String> {
        if !matches!(self.kind, LobbyKind::Standard | LobbyKind::Private) {
            return Err("This lobby's visibility can't change".to_string());
        }
        match visibility {
            "off" => {
                if self.join_code.is_some() {
                    self.kept_code = self.join_code.take();
                }
                self.kind = LobbyKind::Private;
            }
            "public" | "private" => {
                if self.join_code.is_none() {
                    self.join_code = Some(self.kept_code.take().unwrap_or_else(fresh));
                }
                self.kind = if visibility == "public" { LobbyKind::Standard } else { LobbyKind::Private };
            }
            _ => return Err(format!("Unknown visibility {}", visibility)),
        }
        Ok(())
    }

    /// Hyperfold: a new code (the old one stops working). Not while OFF.
    pub fn set_join_code(&mut self, code: String) -> Result<(), String> {
        if self.join_code.is_none() {
            return Err("The lobby is closed".to_string());
        }
        self.join_code = Some(code);
        Ok(())
    }

    pub fn closed_seats(&self) -> &[usize] {
        &self.closed_seats
    }

    /// Closes or reopens a seat. A seat someone sits on can't be closed (kick first).
    pub fn set_seat_closed(&mut self, seat: usize, closed: bool) -> Result<(), String> {
        if self.versus_busy() { return Err("Server duel already reserved".into()); }
        if seat >= self.max_players() {
            return Err(format!("No seat {}", seat));
        }
        if closed {
            if self.players.iter().any(|p| p.seat == seat) {
                return Err(format!("Seat {} is taken", seat));
            }
            if !self.closed_seats.contains(&seat) {
                self.closed_seats.push(seat);
                self.closed_seats.sort_unstable();
            }
        } else {
            self.closed_seats.retain(|s| *s != seat);
        }
        Ok(())
    }

    /// A bot on a free open seat: one more local player of the host's device (the host plays it).
    pub fn add_bot(&mut self, seat: usize) -> Result<(), String> {
        self.add_device_bot(seat, None)
    }

    pub fn versus_busy(&self) -> bool {
        self.versus_pending.is_some() || (self.kind != LobbyKind::QuickPlay && self.players.iter().any(|p| p.server_bot))
    }

    /// Quest or Dark World (`TowerFall.Modes`).
    pub fn is_coop(&self) -> bool {
        matches!(self.game_data.mode, 0 | 1)
    }

    /// More bots the host may ask this server for.
    pub(super) fn offer_server_bots(&mut self, ids: Vec<String>) {
        self.server_bots.extend(ids);
    }

    pub(super) fn mark_versus_bot(&mut self, peer: &str, seat: usize, kind: String) {
        let player = self.players.iter_mut().find(|p| p.room_peer_id == peer).expect("newly seated peer");
        player.seat = seat;
        player.server_bot = true;
        player.bot_kind = Some(kind);
    }

    pub fn add_device_bot(&mut self, seat: usize, kind: Option<String>) -> Result<(), String> {
        if self.versus_busy() { return Err("Server duel already reserved".into()); }
        if let Some(id) = kind.as_deref() {
            if id.is_empty() || id.len() > 48 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
                return Err("Invalid bot identifier".into());
            }
        }
        if seat >= self.max_players() {
            return Err(format!("No seat {}", seat));
        }
        if self.online_bot_waiting().map(|kept| kept.seat) == Some(seat) {
            return Err(format!("Seat {} waits for an online bot", seat));
        }
        if self.players.iter().any(|p| p.seat == seat) {
            return Err(format!("Seat {} is taken", seat));
        }
        let host = self.players.iter().find(|p| p.is_host).cloned().ok_or("No host".to_string())?;
        let next = self.players.iter().filter(|p| p.addr == host.addr).map(|p| p.local_index).max().unwrap_or(0) + 1;
        let mut bot = Player::guest_from(&host, next);
        bot.name = BOT_NAME.to_string();
        bot.bot_kind = kind;
        bot.seat = seat;
        self.closed_seats.retain(|s| *s != seat);
        self.players.push(bot);
        self.membership_changed_at = Some(Instant::now());
        self.unready_all_but_bots();
        Ok(())
    }

    /// Removes the host's bot on a seat; the host's other local players keep their order
    /// (local indices 1, 2, ... again).
    pub fn remove_bot(&mut self, seat: usize) -> Result<(), String> {
        let host_addr = self.players.iter().find(|p| p.is_host).map(|p| p.addr.clone()).ok_or("No host".to_string())?;
        let index = self
            .players
            .iter()
            .position(|p| p.seat == seat && p.addr == host_addr && p.is_guest() && p.name == BOT_NAME)
            .ok_or(format!("No bot on seat {}", seat))?;
        self.remove_local(index);
        Ok(())
    }

    /// Another controller of a device already here: one more local player on the first free seat.
    pub fn add_guest(&mut self, addr: &str) -> Result<(), String> {
        if self.versus_busy() { return Err("Server duel already reserved".into()); }
        if !matches!(self.kind, LobbyKind::Standard | LobbyKind::Private) {
            return Err("Not in this kind of lobby".into());
        }
        let owner = self.players.iter().find(|p| p.addr == addr && !p.is_guest()).cloned().ok_or("Not in the lobby".to_string())?;
        if self.players.iter().filter(|p| p.addr == addr && !p.is_bot()).count() >= MAX_LOCAL_PLAYERS {
            return Err("Too many players on this device".into());
        }
        if self.free_seats() == 0 {
            return Err("No free seat".into());
        }
        let next = self.players.iter().filter(|p| p.addr == addr).map(|p| p.local_index).max().unwrap_or(0) + 1;
        self.add_player(Player::guest_from(&owner, next));
        self.unready_all_but_bots();
        Ok(())
    }

    /// That controller leaves; its device's other local players keep their order.
    pub fn remove_guest(&mut self, addr: &str, seat: usize) -> Result<(), String> {
        let index = self
            .players
            .iter()
            .position(|p| p.seat == seat && p.addr == addr && p.is_guest() && !p.is_bot())
            .ok_or(format!("No guest of this device on seat {}", seat))?;
        self.remove_local(index);
        Ok(())
    }

    fn remove_local(&mut self, index: usize) {
        let addr = self.players.remove(index).addr;
        let mut guests: Vec<&mut Player> = self.players.iter_mut().filter(|p| p.addr == addr && p.is_guest()).collect();
        guests.sort_by_key(|p| p.local_index);
        for (i, guest) in guests.into_iter().enumerate() {
            guest.local_index = i + 1;
        }
        self.membership_changed_at = Some(Instant::now());
    }

    fn unready_all_but_bots(&mut self) {
        for p in self.players.iter_mut().filter(|p| p.name != BOT_NAME) {
            p.ready = false;
        }
    }

    /// The device (address) sitting on a seat.
    /// Hyperfold: the host gives the crown to the main player of another device (the player on
    /// `seat`, or that device's main player when a guest sits there).
    pub fn give_crown(&mut self, from: &str, seat: usize) -> Result<(), String> {
        let target = self.players.iter().find(|p| p.seat == seat).map(|p| p.addr.clone()).ok_or(format!("Nobody on seat {}", seat))?;
        if target == from {
            return Err("Already the host".to_string());
        }
        if !self.players.iter().any(|p| p.addr == target && !p.is_guest() && !p.server_bot) {
            return Err("No main player on that device".to_string());
        }
        for p in self.players.iter_mut() {
            p.is_host = p.addr == target && !p.is_guest();
        }
        self.host_editing = false;
        Ok(())
    }

    pub fn addr_on_seat(&self, seat: usize) -> Option<String> {
        self.players.iter().find(|p| p.seat == seat).map(|p| p.addr.clone())
    }

    pub fn add_spectator(&mut self, player: Player) {
        self.spectators.push(player);
    }

    pub fn remove_player_or_spectator(&mut self, addr: String) {
        if self.is_host_addr(&addr) { self.versus_pending = None; }
        let seated_before = self.players.len();
        self.players.retain(|p| p.addr() != addr);
        self.spectators.retain(|p| p.addr() != addr);
        self.away.retain(|a| a.addr != addr);
        self.removal_votes.retain(|v| v.target != addr && v.voter != addr);
        self.membership_changed_at = Some(Instant::now());

        if !self.players.iter().any(|p| p.is_host) {
            self.host_editing = false;
        }

        if self.players.len() != seated_before {
            self.abort_series("PLAYER LEFT");
            self.is_connectivity_settled = false;
            self.refresh_checking_connections();
        }
    }

    pub fn update_seed(&mut self, seed: i32) {
        self.game_data.seed = seed;
    }

    pub fn update_settings(&mut self, max_players: usize, game_data: GameData, mods: Vec<Mod>) {
        let seed = self.game_data.seed;

        self.max_players = max_players.clamp(self.min_max_players(), MAX_PLAYERS);
        self.game_data = game_data;
        self.game_data.seed = seed;
        self.mods = mods;
        self.series = None;

        self.unready_all();
    }

    pub fn unready_all(&mut self) {
        self.players.iter_mut().for_each(|p| p.ready = false);
        self.membership_changed_at = Some(Instant::now());
    }

    pub fn initialize_end_game_choice(&mut self) {
        self.end_game_choice = Some(vec![]);
    }

    pub fn rematch(&mut self, addr: String) {
        self.record_choice(addr, EndGameChoice::Rematch);
    }

    /// The server's bots are always ready for a rematch: the people decide. True when a bot voted. Not in Quick Play,
    /// whose online bot plays one match and leaves.
    pub fn rematch_server_bots(&mut self) -> bool {
        if self.kind == LobbyKind::QuickPlay {
            return false;
        }
        let bots: Vec<String> = self.players.iter().filter(|p| p.server_bot).map(|p| p.addr.clone()).collect();
        for addr in &bots {
            self.record_choice(addr.clone(), EndGameChoice::Rematch);
        }
        !bots.is_empty()
    }

    pub fn archer_select_choice(&mut self, addr: String) {
        self.record_choice(addr, EndGameChoice::Archer);
    }

    pub fn continue_choice(&mut self, addr: String) {
        self.record_choice(addr, EndGameChoice::Continue);
    }

    fn record_choice(&mut self, addr: String, choice: EndGameChoice) {
        let Some(room_peer_id) = self
            .players
            .iter()
            .find(|p| p.addr == addr)
            .map(|p| p.room_peer_id())
        else {
            return;
        };

        let Some(end_game_choice) = &mut self.end_game_choice else {
            error!("No end game choice meaning the game is not over or already over");
            return;
        };

        match end_game_choice.iter_mut().find(|vote| vote.addr == addr) {
            Some(vote) => vote.choice = choice,
            None => end_game_choice.push(EndGameVote {
                addr,
                room_peer_id,
                choice,
            }),
        }
    }

    pub fn reset(&mut self) {
        self.players.iter_mut().for_each(|p| p.ready = false);
        self.end_game_choice = Some(vec![]);
        self.update_seed(rand::thread_rng().gen_range(0..100000));
    }

    pub fn ready_all(&mut self) -> usize {
        let forced = self.players.iter().filter(|p| !p.ready).count();
        self.players.iter_mut().for_each(|p| p.ready = true);
        forced
    }

    pub fn set_all_ready(&mut self) {
        self.ready_all();
    }

    pub fn backdate_membership(&mut self, secs: u64) {
        self.membership_changed_at =
            Instant::now().checked_sub(std::time::Duration::from_secs(secs));
    }

    pub fn backdate_ready(&mut self, secs: u64) {
        self.all_ready_since = Instant::now().checked_sub(std::time::Duration::from_secs(secs));
    }

    pub fn max_players(&self) -> usize {
        self.max_players.clamp(2, MAX_PLAYERS)
    }

    pub fn is_full(&self) -> bool {
        self.players.len() >= self.max_players()
    }

    fn min_max_players(&self) -> usize {
        let largest_device = self
            .players
            .iter()
            .map(|p| p.local_index + 1)
            .max()
            .unwrap_or(1);

        self.players.len().max(largest_device + 1).max(2)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GameData {
    pub map_id: i32,
    pub mode: i32,
    pub match_length: i32,
    pub variants: Vec<String>,
    pub seed: i32,
    /// 0 for single match; 1, 3, 5, 7 for the series length
    #[serde(default)]
    pub best_of: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Player {
    name: String,
    #[serde(skip)]
    addr: String,
    archer_index: i32,
    archer_alt_index: i32,
    ready: bool,
    room_peer_id: String,
    is_host: bool,
    #[serde(default)]
    seat: usize,
    #[serde(default = "neutral_team")]
    team: i32,
    #[serde(default)]
    custom_archer_id: String,
    #[serde(default)]
    archer_mods: Vec<String>,
    #[serde(default)]
    starts_without_hat: Option<bool>,
    #[serde(default)]
    custom_variants: Vec<String>,
    #[serde(default)]
    use_instant_replay: bool,
    #[serde(default)]
    have_modified_game_files: bool,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    input_delay: Option<i32>,
    #[serde(default)]
    local_index: usize,
    // Authoritative placement; never accept either field from a client's UpdatePlayer.
    #[serde(skip_deserializing, default)]
    server_bot: bool,
    #[serde(skip_deserializing, default, skip_serializing_if = "Option::is_none")]
    bot_kind: Option<String>,
}

/// The name of a lobby bot (AddBot): its device's players know it by it.
pub const BOT_NAME: &str = "BOT";

/// The mode of every Quick Play match, whatever the number of archers (user, 22/12: Headhunters, 10 points to
/// win, tournament rules; the game's side sets the goal and the rules).
pub const QUICK_PLAY_MODE: i32 = crate::constants::HEAD_HUNTERS_MODE;

pub fn is_valid_local_players(local_players: usize) -> bool {
    (1..=MAX_LOCAL_PLAYERS).contains(&local_players)
}

fn neutral_team() -> i32 {
    -1
}

impl Player {
    pub fn new(name: String, addr: String, room_peer_id: String, is_host: bool) -> Self {
        Self {
            name: public_name(&name),
            addr,
            archer_index: 0,
            archer_alt_index: 0,
            room_peer_id,
            ready: false,
            is_host,
            seat: 0,
            team: neutral_team(),
            custom_archer_id: String::new(),
            archer_mods: Vec::new(),
            starts_without_hat: None,
            custom_variants: Vec::new(),
            use_instant_replay: false,
            have_modified_game_files: false,
            platform: String::new(),
            input_delay: None,
            local_index: 0,
            server_bot: false,
            bot_kind: None,
        }
    }

    pub fn seat(&self) -> usize {
        self.seat
    }

    pub fn local_index(&self) -> usize {
        self.local_index
    }

    pub fn is_guest(&self) -> bool {
        self.local_index > 0
    }

    /// A bot the server runs (a device of its own).
    pub fn is_server_bot(&self) -> bool {
        self.server_bot
    }

    /// A lobby bot (AddBot or a Quick Play bot): a guest of its device named BOT.
    pub fn is_bot(&self) -> bool {
        self.is_guest() && self.name == BOT_NAME
    }

    pub fn guest_from(owner: &Player, local_index: usize) -> Self {
        let mut guest = Player::new(
            format!("{} {}", owner.name, local_index + 1),
            owner.addr.clone(),
            owner.room_peer_id.clone(),
            false,
        );

        guest.local_index = local_index;
        guest.custom_variants = owner.custom_variants.clone();
        guest.use_instant_replay = owner.use_instant_replay;
        guest.have_modified_game_files = owner.have_modified_game_files;
        guest.platform = owner.platform.clone();

        guest
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn team(&self) -> i32 {
        self.team
    }

    pub fn set_team(&mut self, team: i32) {
        self.team = team;
    }

    pub fn set_seat(&mut self, seat: usize) {
        self.seat = seat;
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    /// A name sent by a client is shown without a Hyperfold secret (`LILI#14a67b` -> `LILI`).
    pub fn hide_secret_in_name(&mut self) {
        self.name = public_name(&self.name);
    }

    pub fn is_host(&self) -> bool {
        self.is_host
    }

    pub fn addr(&self) -> String {
        self.addr.clone()
    }

    pub fn update_addr(&mut self, addr: String) {
        self.addr = addr;
    }

    pub fn room_peer_id(&self) -> String {
        self.room_peer_id.clone()
    }

    pub fn update_room_peer_id(&mut self, room_peer_id: String) {
        self.room_peer_id = room_peer_id;
    }
}

#[derive(Default)]
pub struct LobbyBuilder {
    name: Option<String>,
    room_id: Option<String>,
    max_players: Option<usize>,
    players: Option<Vec<Player>>,
    game_data: Option<GameData>,
    mods: Option<Vec<Mod>>,
    kind: Option<LobbyKind>,
    join_code: Option<String>,
    origin: Option<Location>,
    is_report_enabled: bool,
    is_spectator_hosted: bool,
}

impl LobbyBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn name(mut self, name: String) -> Self {
        self.name = Some(public_name(&name));
        self
    }

    pub fn game_data(mut self, game_data: GameData) -> Self {
        self.game_data = Some(game_data);
        self
    }

    pub fn players(mut self, players: Vec<Player>) -> Self {
        self.players = Some(players);
        self
    }

    pub fn room_id(mut self, room_id: String) -> Self {
        self.room_id = Some(room_id);
        self
    }

    pub fn max_players(mut self, max_players: usize) -> Self {
        self.max_players = Some(max_players.clamp(2, MAX_PLAYERS));
        self
    }

    pub fn mods(mut self, mods: Vec<Mod>) -> Self {
        self.mods = Some(mods);
        self
    }

    pub fn kind(mut self, kind: LobbyKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn join_code(mut self, join_code: Option<String>) -> Self {
        self.join_code = join_code;
        self
    }

    pub fn origin(mut self, origin: Option<Location>) -> Self {
        self.origin = origin;
        self
    }

    pub fn is_report_enabled(mut self, is_report_enabled: bool) -> Self {
        self.is_report_enabled = is_report_enabled;
        self
    }

    pub fn is_spectator_hosted(mut self, is_spectator_hosted: bool) -> Self {
        self.is_spectator_hosted = is_spectator_hosted;
        self
    }

    pub fn build(self) -> Lobby {
        Lobby {
            name: self.name.expect("lobby name is required"),
            game_data: self.game_data.expect("lobby game data is required"),
            players: self.players.unwrap_or_default(),
            room_id: self.room_id.expect("lobby room id is required"),
            max_players: self.max_players.unwrap_or(MAX_PLAYERS),
            spectators: vec![],
            end_game_choice: None,
            in_game: false,
            match_players: vec![],
            mods: self.mods.unwrap_or_default(),
            kind: self.kind.unwrap_or_default(),
            join_code: self.join_code,
            series: None,
            ranked_seats: vec![],
            relayed_pairs: vec![],
            is_checking_connections: false,
            is_report_enabled: self.is_report_enabled,
            is_spectator_hosted: self.is_spectator_hosted,
            host_editing: false,
            closed_seats: vec![],
            kept_code: None,
            quick_play_bots: vec![],
            online_bot_seat: None,
            versus_pending: None,
            server_bots: super::versus_bot::catalogue(),
            away: vec![],
            removal_votes: vec![],
            returned: vec![],
            origin: self.origin,
            membership_changed_at: None,
            all_ready_since: None,
            in_game_since: None,
            connectivity: Connectivity::default(),
            connection_switched_at: None,
            is_connectivity_settled: false,
        }
    }
}
