//! Hyperfold Quick Play ratings: Glicko-2 per player id (`hf:NAME#secret`, `steam:...`,
//! `local:...`), saved to a JSON file.
//!
//! Rating rule for a Quick Play match whose reports agree on the result (`result_agreed`) and
//! name a winner seat (no winner: nothing changes):
//! - every identified main player (not a local guest, not a bot) is rated, as one Glicko-2
//!   rating period, against the other seats that are in a game with the winner: the winner beats
//!   every other seat; a loser loses to the winner only (losers play no game among themselves);
//! - opponents are rated with their rating before the match; a bot has its fixed reference rating
//!   and `BOT_RD`; an unidentified player or a local guest counts as a new player (START_RATING = 1000 / 350);
//! - bots are never updated;
//! - in a match with a bot, each human gets half of the Glicko-2 change: rating, RD and volatility
//!   each move half of the way from the old to the new value;
//! - Hyperfold (user 17/12: "humans must gain Elo faster than bots, factor x4 and a win-streak
//!   bonus"): a network bot that plays as a player (`local:tfbot-...`, the Rust bots of tfbot-net)
//!   gets a quarter of its Glicko-2 change (`TFBOT_WEIGHT`), so a human moves 4 times as fast; a
//!   human's rating gain on a win grows with the win streak (`streak_bonus`); bots get no bonus.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    glicko::{GameResult, Glicko},
    identity::{parse_hf_id, public_name, public_tag},
    msg::{LeaderboardEntry, LeaderboardView, PlayerHistory, PlayerProfile},
    ranking::Ranking,
    state::{
        client::Client,
        lobby::{Lobby, LobbyKind, RankedSeat},
        match_report::FinishedMatch,
        AppState, IpV4V6,
    },
};

pub const RATINGS_FILE: &str = "quickplay-ratings.json";
pub const DEFAULT_RATINGS_DIR: &str = "/data";
/// A player is provisional until this many rated matches.
pub const PROVISIONAL_MATCHES: u32 = 10;
/// The fixed reference ratings of the Quick Play bots; a bot match takes the nearest one.
/// Hyperfold (user, 11/12: "reset the Elo of the best bots to 1000 and the others in
/// proportion"): the best bot is 1000, the others scaled by the same factor (1200/1500/1800 ×
/// 1000/1800 = 667/833/1000).
pub const BOT_LADDER: [i32; 3] = [667, 833, 1000];
/// What a page may say its bot is worth. The site's bots go from 882 to 1753 (25/12).
pub const BOT_RANGE: std::ops::RangeInclusive<i32> = 400..=2600;
/// The rating deviation a bot is played with (its rating is known and never moves).
pub const BOT_RD: f64 = 50.0;
/// The share of the Glicko-2 change a human gets from a match with a bot.
pub const BOT_MATCH_WEIGHT: f64 = 0.5;
/// The share of the Glicko-2 change a network bot (`local:tfbot-...`) gets: humans move 4 times as fast.
pub const TFBOT_WEIGHT: f64 = 0.25;
/// The player ids of the network bots (tfbot-net: `local:tfbot-<identity hash>`).
pub const TFBOT_PREFIX: &str = "local:tfbot-";
/// Win-streak bonus: a human's rating gain is multiplied by 1 + STREAK_STEP x (streak - 1) for the
/// streak'th win in a row, at most STREAK_MAX (2nd win x1.25, 3rd x1.5, 4th x1.75, then x2).
pub const STREAK_STEP: f64 = 0.25;
pub const STREAK_MAX: f64 = 2.0;
pub const LEADERBOARD_TOP: usize = 50;

/// A network bot's player id.
pub fn is_tfbot(player_id: &str) -> bool {
    player_id.starts_with(TFBOT_PREFIX)
}

/// The multiplier of a human's rating gain for the `streak`'th win in a row (1 for the first).
pub fn streak_bonus(streak: u32) -> f64 {
    (1.0 + STREAK_STEP * streak.saturating_sub(1) as f64).min(STREAK_MAX)
}
pub const LEADERBOARD_AROUND: usize = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayerRating {
    /// The public name (never the `hf:` secret).
    pub name: String,
    pub glicko: Glicko,
    pub matches: u32,
    #[serde(default)]
    pub wins: u32,
    /// Wins in a row (0 after a loss).
    #[serde(default)]
    pub streak: u32,
}

impl PlayerRating {
    fn new(name: String) -> Self {
        Self {
            name,
            glicko: Glicko::default(),
            matches: 0,
            wins: 0,
            streak: 0,
        }
    }

    pub fn display_rating(&self) -> i32 {
        self.glicko.rating.round() as i32
    }

    pub fn is_provisional(&self) -> bool {
        self.matches < PROVISIONAL_MATCHES
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RatingsFile {
    pub players: HashMap<String, PlayerRating>,
}

#[derive(Debug)]
pub struct QuickPlayRanking {
    ratings: Mutex<RatingsFile>,
    path: Option<PathBuf>,
}

/// The name other players see for a player id.
pub fn shown_name(player_id: &str, name: &str) -> String {
    match parse_hf_id(player_id) {
        Some((hf_name, _)) => hf_name.to_string(),
        None => public_name(name),
    }
}

/// The bot of `BOT_LADDER` nearest to a rating.
pub fn nearest_bot_rating(rating: f64) -> i32 {
    *BOT_LADDER
        .iter()
        .min_by(|a, b| {
            (**a as f64 - rating)
                .abs()
                .total_cmp(&(**b as f64 - rating).abs())
        })
        .unwrap()
}

fn player_id_of(clients: &HashMap<IpV4V6, Client>, addr: &str) -> Option<String> {
    clients
        .iter()
        .find(|((ipv4, ipv6), _)| {
            ipv4.to_string() == addr || ipv6.map(|v6| v6.to_string() == addr).unwrap_or(false)
        })
        .and_then(|(_, client)| client.player_id.clone())
}

/// One seat of a finished match, as the rating rule sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum RatedSeat {
    /// An identified main player (rated).
    Player { seat: usize, player_id: String },
    /// A bot with its fixed rating.
    Bot { seat: usize, rating: i32 },
    /// A local guest or an unidentified player (a new player, not rated).
    Unrated { seat: usize },
}

impl RatedSeat {
    fn seat(&self) -> usize {
        match self {
            RatedSeat::Player { seat, .. }
            | RatedSeat::Bot { seat, .. }
            | RatedSeat::Unrated { seat } => *seat,
        }
    }
}

/// The seats of a Quick Play lobby for the rating rule.
pub fn rated_seats(lobby: &Lobby, clients: &HashMap<IpV4V6, Client>) -> Vec<RatedSeat> {
    let bots = lobby.bot_ratings(START_BOT_RATING);
    let mut seats: Vec<RatedSeat> = lobby
        .players()
        .iter()
        .map(|p| {
            if let Some(bot) = bots.iter().find(|b| b.seat == p.seat()) {
                RatedSeat::Bot {
                    seat: bot.seat,
                    rating: bot.rating,
                }
            } else if p.is_guest() {
                RatedSeat::Unrated { seat: p.seat() }
            } else {
                match player_id_of(clients, &p.addr()) {
                    Some(player_id) => RatedSeat::Player {
                        seat: p.seat(),
                        player_id,
                    },
                    None => RatedSeat::Unrated { seat: p.seat() },
                }
            }
        })
        .collect();
    seats.sort_by_key(|s| s.seat());
    seats
}

/// The rating a bot the host added itself (AddBot) is played with (the middle bot, scaled as the
/// ladder).
pub const START_BOT_RATING: i32 = 833;

impl QuickPlayRanking {
    /// Ratings kept in memory only.
    pub fn in_memory() -> Self {
        Self {
            ratings: Mutex::new(RatingsFile::default()),
            path: None,
        }
    }

    /// Ratings saved to `dir/quickplay-ratings.json` (loaded if it exists). When the directory
    /// can't be written, logs a warning and keeps the ratings in memory only.
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(RATINGS_FILE);

        let ratings = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<RatingsFile>(&text) {
                Ok(ratings) => ratings,
                Err(err) => {
                    warn!(
                        "Quick Play ratings in {} unreadable ({}), kept in memory only",
                        path.display(),
                        err
                    );
                    return Self::in_memory();
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RatingsFile::default(),
            Err(err) => {
                warn!(
                    "Quick Play ratings in {} unreadable ({}), kept in memory only",
                    path.display(),
                    err
                );
                return Self::in_memory();
            }
        };

        let ranking = Self {
            ratings: Mutex::new(ratings),
            path: Some(path.clone()),
        };

        if let Err(err) = std::fs::create_dir_all(dir).and_then(|_| ranking.save()) {
            warn!(
                "Quick Play ratings can't be saved to {} ({}), kept in memory only",
                path.display(),
                err
            );
            return Self {
                ratings: Mutex::new(ranking.ratings.into_inner().unwrap()),
                path: None,
            };
        }

        info!(
            "Quick Play ratings saved to {} ({} players)",
            path.display(),
            ranking.ratings.lock().unwrap().players.len()
        );

        ranking
    }

    /// `RATINGS_DIR` (default `/data`).
    pub fn from_env() -> Self {
        let dir = std::env::var("RATINGS_DIR").unwrap_or_else(|_| DEFAULT_RATINGS_DIR.to_string());
        Self::open(Path::new(&dir))
    }

    /// Writes the ratings atomically (a temporary file renamed over the old one).
    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };

        let text = {
            let ratings = self.ratings.lock().unwrap();
            serde_json::to_string(&*ratings).map_err(std::io::Error::other)?
        };

        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }

    fn save_or_warn(&self) {
        if let Err(err) = self.save() {
            warn!("Quick Play ratings not saved : {}", err);
        }
    }

    pub fn rating_of(&self, player_id: &str) -> Option<PlayerRating> {
        self.ratings.lock().unwrap().players.get(player_id).cloned()
    }

    fn note_name(&self, player_id: &str, name: &str) {
        let shown = shown_name(player_id, name);
        let mut ratings = self.ratings.lock().unwrap();
        match ratings.players.get_mut(player_id) {
            Some(rating) => rating.name = shown,
            None => {
                ratings
                    .players
                    .insert(player_id.to_string(), PlayerRating::new(shown));
            }
        }
    }

    /// Applies the rating rule (module doc) to a finished match. Returns the rating change of
    /// every rated seat: (seat, new rating, delta of the displayed rating).
    pub fn rate_match(&self, seats: &[RatedSeat], winner_seat: usize) -> Vec<(usize, PlayerRating, i32)> {
        if !seats.iter().any(|s| s.seat() == winner_seat) {
            return vec![];
        }

        let has_bot = seats.iter().any(|s| matches!(s, RatedSeat::Bot { .. }));
        let mut ratings = self.ratings.lock().unwrap();

        let before = |seat: &RatedSeat, ratings: &RatingsFile| -> Glicko {
            match seat {
                RatedSeat::Player { player_id, .. } => ratings
                    .players
                    .get(player_id)
                    .map(|r| r.glicko)
                    .unwrap_or_default(),
                RatedSeat::Bot { rating, .. } => Glicko {
                    rating: *rating as f64,
                    rd: BOT_RD,
                    ..Glicko::default()
                },
                RatedSeat::Unrated { .. } => Glicko::default(),
            }
        };

        let mut updates: Vec<(usize, String, Glicko, bool)> = vec![];

        for seat in seats {
            let RatedSeat::Player { seat: own, player_id } = seat else {
                continue;
            };
            // One device's main player is rated once (a player id on two seats can't happen).
            if updates.iter().any(|(_, id, _, _)| id == player_id) {
                continue;
            }

            let own_glicko = before(seat, &ratings);
            let games: Vec<GameResult> = seats
                .iter()
                .filter(|other| other.seat() != *own)
                .filter(|other| *own == winner_seat || other.seat() == winner_seat)
                .map(|other| {
                    let opponent = before(other, &ratings);
                    GameResult {
                        opponent_rating: opponent.rating,
                        opponent_rd: opponent.rd,
                        score: if *own == winner_seat { 1.0 } else { 0.0 },
                    }
                })
                .collect();

            let full = own_glicko.updated(&games);
            let won = *own == winner_seat;
            let mut updated = if has_bot {
                own_glicko.weighted_towards(&full, BOT_MATCH_WEIGHT)
            } else {
                full
            };
            if is_tfbot(player_id) {
                updated = own_glicko.weighted_towards(&updated, TFBOT_WEIGHT);
            } else if won && updated.rating > own_glicko.rating {
                // Only the rating gain grows with the streak; RD and volatility move as Glicko-2 says.
                let streak = ratings.players.get(player_id).map(|r| r.streak).unwrap_or(0) + 1;
                updated.rating = own_glicko.rating + (updated.rating - own_glicko.rating) * streak_bonus(streak);
            }

            updates.push((*own, player_id.clone(), updated, won));
        }

        updates
            .into_iter()
            .map(|(seat, player_id, glicko, won)| {
                let entry = ratings
                    .players
                    .entry(player_id)
                    .or_insert_with(|| PlayerRating::new(String::new()));
                let old_display = entry.display_rating();
                entry.glicko = glicko;
                entry.matches += 1;
                if won {
                    entry.wins += 1;
                    entry.streak += 1;
                } else {
                    entry.streak = 0;
                }
                (seat, entry.clone(), entry.display_rating() - old_display)
            })
            .collect()
    }

    /// Players with at least one rated match, best first; names told apart by their tag when
    /// two share one.
    fn ladder(&self) -> Vec<(String, LeaderboardEntry)> {
        let ratings = self.ratings.lock().unwrap();
        let mut rated: Vec<(&String, &PlayerRating)> =
            ratings.players.iter().filter(|(_, r)| r.matches > 0).collect();
        rated.sort_by(|(a_id, a), (b_id, b)| {
            b.glicko
                .rating
                .total_cmp(&a.glicko.rating)
                .then(b.matches.cmp(&a.matches))
                .then(a_id.cmp(b_id))
        });

        let mut name_counts: HashMap<&str, usize> = HashMap::new();
        for (_, r) in &rated {
            *name_counts.entry(r.name.as_str()).or_default() += 1;
        }

        rated
            .iter()
            .enumerate()
            .map(|(index, (player_id, r))| {
                let name = if name_counts[r.name.as_str()] > 1 {
                    format!("{} ({})", r.name, public_tag(player_id))
                } else {
                    r.name.clone()
                };
                (
                    (*player_id).clone(),
                    LeaderboardEntry {
                        rank: index as u32 + 1,
                        name,
                        rating: r.display_rating(),
                        matches: r.matches as i64,
                        provisional: r.is_provisional(),
                    },
                )
            })
            .collect()
    }

    pub fn leaderboard_view(&self, player_id: Option<&str>) -> LeaderboardView {
        let ladder = self.ladder();
        let own_index = player_id.and_then(|id| ladder.iter().position(|(pid, _)| pid == id));

        let around = match own_index {
            Some(index) => ladder
                [index.saturating_sub(LEADERBOARD_AROUND)..(index + LEADERBOARD_AROUND + 1).min(ladder.len())]
                .iter()
                .map(|(_, e)| e.clone())
                .collect(),
            None => vec![],
        };

        LeaderboardView {
            entries: ladder
                .iter()
                .take(LEADERBOARD_TOP)
                .map(|(_, e)| e.clone())
                .collect(),
            own: own_index.map(|index| ladder[index].1.clone()),
            around,
            total: ladder.len() as u32,
        }
    }

    pub fn profile(&self, player_id: Option<&str>, rank: Option<u32>) -> Option<PlayerProfile> {
        let ladder = self.ladder();

        let (player_id, rank) = match rank {
            Some(rank) => {
                let (pid, entry) = ladder.get((rank as usize).checked_sub(1)?)?;
                (pid.clone(), Some(entry.rank))
            }
            None => {
                let pid = player_id?.to_string();
                let rank = ladder.iter().find(|(id, _)| *id == pid).map(|(_, e)| e.rank);
                (pid, rank)
            }
        };

        let rating = self
            .rating_of(&player_id)
            .unwrap_or_else(|| PlayerRating::new(shown_name(&player_id, "")));

        Some(PlayerProfile {
            rank,
            rating: Some(rating.display_rating()),
            series: None,
            provisional: Some(rating.is_provisional()),
            matches: Some(rating.matches as i64),
            history: PlayerHistory {
                name: rating.name.clone(),
                games: rating.matches as i64,
                wins: rating.wins as i64,
                kills: 0,
                deaths: 0,
                seconds: 0.0,
                months: vec![],
                ranked_months: vec![],
                casual_months: vec![],
                archers: vec![],
                best_towers: vec![],
                awards: vec![],
                stats: Default::default(),
            },
        })
    }

    /// The seats shown to clients: rated players with their rating, bots with their fixed one.
    pub fn seats_view(&self, seats: &[RatedSeat]) -> Vec<RankedSeat> {
        seats
            .iter()
            .filter_map(|seat| match seat {
                RatedSeat::Player { seat, player_id } => {
                    let rating = self
                        .rating_of(player_id)
                        .unwrap_or_else(|| PlayerRating::new(String::new()));
                    Some(RankedSeat {
                        seat: *seat,
                        rating: rating.display_rating(),
                        provisional: rating.is_provisional(),
                        delta: None,
                        bot: false,
                    })
                }
                RatedSeat::Bot { seat, rating } => Some(RankedSeat {
                    seat: *seat,
                    rating: *rating,
                    provisional: false,
                    delta: None,
                    bot: true,
                }),
                RatedSeat::Unrated { .. } => None,
            })
            .collect()
    }
}

#[async_trait]
impl Ranking for QuickPlayRanking {
    async fn on_identified(&self, _state: &AppState, player_id: &str, name: &str) -> Result<(), String> {
        self.note_name(player_id, name);
        Ok(())
    }

    async fn leaderboard(&self, _state: &AppState, player_id: Option<String>) -> LeaderboardView {
        self.leaderboard_view(player_id.as_deref())
    }

    async fn player_profile(
        &self,
        _state: &AppState,
        player_id: Option<String>,
        rank: Option<u32>,
    ) -> Option<PlayerProfile> {
        self.profile(player_id.as_deref(), rank)
    }

    async fn on_match_reported(&self, state: &AppState, report: FinishedMatch) {
        if report.kind != LobbyKind::QuickPlay || !report.result_agreed || report.winner_seat < 0 {
            return;
        }

        let winner_seat = report.winner_seat as usize;
        let changed = {
            let mut lobbies = state.lobbies.lock().await;
            let Some(lobby) = lobbies.iter_mut().find(|l| l.room_id() == report.room_id) else {
                return;
            };
            let clients = state.clients.lock().await;
            let seats = rated_seats(lobby, &clients);
            drop(clients);

            let results = self.rate_match(&seats, winner_seat);
            if results.is_empty() {
                return;
            }

            lobby.set_ranked_seats(self.seats_view(&seats));
            for (seat, rating, delta) in &results {
                lobby.set_ranked_result(*seat, rating.glicko.rating, rating.is_provisional(), *delta as f64);
            }

            info!(
                "Quick Play room {} rated : {}",
                report.room_id,
                results
                    .iter()
                    .map(|(seat, r, d)| format!("seat {} {} ({:+})", seat, r.display_rating(), d))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            true
        };

        if changed {
            self.save_or_warn();
            let _ = state.send_lobby_update(report.room_id).await;
        }
    }

    fn quick_play_rating(&self, player_id: &str) -> Option<f64> {
        self.rating_of(player_id).map(|r| r.glicko.rating)
    }

    fn quick_play_seats(&self, lobby: &Lobby, clients: &HashMap<IpV4V6, Client>) -> Vec<RankedSeat> {
        let seats = rated_seats(lobby, clients);
        let mut view = self.seats_view(&seats);
        // Hyperfold (online bots, user 18/12): the seat kept for an online bot shows the ladder
        // rating it was asked for, empty or while its bot has no rated match yet.
        if let Some(kept) = lobby.online_bot_seat() {
            let unrated_bot = match seats.iter().find(|s| s.seat() == kept.seat) {
                None => true,
                Some(RatedSeat::Player { player_id, .. }) => {
                    self.rating_of(player_id).map(|r| r.matches == 0).unwrap_or(true)
                }
                Some(_) => false,
            };
            if unrated_bot {
                view.retain(|s| s.seat != kept.seat);
                view.push(RankedSeat {
                    seat: kept.seat,
                    rating: kept.rating,
                    provisional: false,
                    delta: None,
                    bot: true,
                });
                view.sort_by_key(|s| s.seat);
            }
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(seat: usize, id: &str) -> RatedSeat {
        RatedSeat::Player {
            seat,
            player_id: id.to_string(),
        }
    }

    #[test]
    fn winner_beats_everyone_losers_only_lose_to_the_winner() {
        let ranking = QuickPlayRanking::in_memory();
        let results = ranking.rate_match(
            &[player(0, "hf:A#aaaaaa"), player(1, "hf:B#bbbbbb"), player(2, "hf:C#cccccc")],
            0,
        );

        assert_eq!(results.len(), 3);
        let a = ranking.rating_of("hf:A#aaaaaa").unwrap();
        let b = ranking.rating_of("hf:B#bbbbbb").unwrap();
        let c = ranking.rating_of("hf:C#cccccc").unwrap();
        assert!(a.glicko.rating > crate::glicko::START_RATING);
        assert!(b.glicko.rating < crate::glicko::START_RATING);
        assert_eq!(b.glicko.rating, c.glicko.rating);
        assert_eq!((a.matches, a.wins, b.wins), (1, 1, 0));
        assert!(a.is_provisional());
    }

    #[test]
    fn bot_match_counts_half_and_bot_never_rated() {
        let alone = QuickPlayRanking::in_memory();
        let full_vs_fixed = Glicko::default().updated(&[GameResult {
            opponent_rating: 1000.0,
            opponent_rd: BOT_RD,
            score: 1.0,
        }]);

        let results = alone.rate_match(
            &[
                player(0, "hf:A#aaaaaa"),
                RatedSeat::Bot {
                    seat: 1,
                    rating: 1000,
                },
            ],
            0,
        );

        assert_eq!(results.len(), 1, "only the human is rated");
        let a = alone.rating_of("hf:A#aaaaaa").unwrap();
        assert!((a.glicko.rating - (crate::glicko::START_RATING + (full_vs_fixed.rating - crate::glicko::START_RATING) / 2.0)).abs() < 1e-9);
        assert!((a.glicko.rd - (350.0 + (full_vs_fixed.rd - 350.0) / 2.0)).abs() < 1e-9);
        assert_eq!(alone.ratings.lock().unwrap().players.len(), 1, "no bot entry");

        // The bot winning: the human loses half, the bot stays out of the ratings.
        alone.rate_match(
            &[
                player(0, "hf:A#aaaaaa"),
                RatedSeat::Bot {
                    seat: 1,
                    rating: 1000,
                },
            ],
            1,
        );
        assert_eq!(alone.ratings.lock().unwrap().players.len(), 1);
        assert_eq!(alone.rating_of("hf:A#aaaaaa").unwrap().matches, 2);
    }

    #[test]
    fn humans_move_four_times_as_fast_as_network_bots() {
        let ranking = QuickPlayRanking::in_memory();
        // A human and a network bot, both new, each beat a new unrated player once.
        ranking.rate_match(&[player(0, "hf:A#aaaaaa"), RatedSeat::Unrated { seat: 1 }], 0);
        ranking.rate_match(&[player(0, "local:tfbot-0123456789abcdef"), RatedSeat::Unrated { seat: 1 }], 0);
        let human = ranking.rating_of("hf:A#aaaaaa").unwrap().glicko.rating - crate::glicko::START_RATING;
        let bot = ranking.rating_of("local:tfbot-0123456789abcdef").unwrap().glicko.rating - crate::glicko::START_RATING;
        assert!(bot > 0.0);
        assert!((human - 4.0 * bot).abs() < 1e-9, "human {human}, bot {bot}");

        // Losses too: the bot loses a quarter of what a human would.
        let alone = QuickPlayRanking::in_memory();
        alone.rate_match(&[player(0, "hf:B#bbbbbb"), RatedSeat::Unrated { seat: 1 }], 1);
        alone.rate_match(&[player(0, "local:tfbot-fedcba9876543210"), RatedSeat::Unrated { seat: 1 }], 1);
        let h = crate::glicko::START_RATING - alone.rating_of("hf:B#bbbbbb").unwrap().glicko.rating;
        let b = crate::glicko::START_RATING - alone.rating_of("local:tfbot-fedcba9876543210").unwrap().glicko.rating;
        assert!((h - 4.0 * b).abs() < 1e-9);
    }

    #[test]
    fn human_vs_network_bot_both_rated_bot_at_a_quarter() {
        let ranking = QuickPlayRanking::in_memory();
        let results = ranking.rate_match(&[player(0, "hf:A#aaaaaa"), player(1, "local:tfbot-0123456789abcdef")], 0);
        assert_eq!(results.len(), 2);
        let human = ranking.rating_of("hf:A#aaaaaa").unwrap().glicko.rating - crate::glicko::START_RATING;
        let bot = crate::glicko::START_RATING - ranking.rating_of("local:tfbot-0123456789abcdef").unwrap().glicko.rating;
        assert!((human - 4.0 * bot).abs() < 1e-9, "same start: the bot loses a quarter of the human's gain");
    }

    #[test]
    fn win_streak_grows_a_humans_gain_and_resets_on_a_loss() {
        assert_eq!((streak_bonus(1), streak_bonus(2), streak_bonus(3), streak_bonus(5), streak_bonus(9)), (1.0, 1.25, 1.5, 2.0, 2.0));

        // Same rating, RD and volatility before the 2nd win: the streak player gains 1.25 times as much.
        let streak = QuickPlayRanking::in_memory();
        streak.rate_match(&[player(0, "hf:A#aaaaaa"), RatedSeat::Unrated { seat: 1 }], 0);
        let before = streak.rating_of("hf:A#aaaaaa").unwrap();
        assert_eq!(before.streak, 1);
        streak.rate_match(&[player(0, "hf:A#aaaaaa"), RatedSeat::Unrated { seat: 1 }], 0);
        let after = streak.rating_of("hf:A#aaaaaa").unwrap();
        assert_eq!(after.streak, 2);
        let plain = before.glicko.updated(&[GameResult { opponent_rating: crate::glicko::START_RATING, opponent_rd: crate::glicko::START_RD, score: 1.0 }]);
        assert!((after.glicko.rating - before.glicko.rating - 1.25 * (plain.rating - before.glicko.rating)).abs() < 1e-9);
        assert!((after.glicko.rd - plain.rd).abs() < 1e-9, "the bonus moves the rating only");

        // A loss resets the streak; the next win has no bonus.
        streak.rate_match(&[player(0, "hf:A#aaaaaa"), RatedSeat::Unrated { seat: 1 }], 1);
        assert_eq!(streak.rating_of("hf:A#aaaaaa").unwrap().streak, 0);

        // Network bots never get the bonus (their streak is counted, their gain stays a quarter).
        let bots = QuickPlayRanking::in_memory();
        let id = "local:tfbot-0123456789abcdef";
        bots.rate_match(&[player(0, id), RatedSeat::Unrated { seat: 1 }], 0);
        let b1 = bots.rating_of(id).unwrap();
        bots.rate_match(&[player(0, id), RatedSeat::Unrated { seat: 1 }], 0);
        let b2 = bots.rating_of(id).unwrap();
        let plain = b1.glicko.updated(&[GameResult { opponent_rating: crate::glicko::START_RATING, opponent_rd: crate::glicko::START_RD, score: 1.0 }]);
        assert!((b2.glicko.rating - b1.glicko.rating - 0.25 * (plain.rating - b1.glicko.rating)).abs() < 1e-9);
    }

    #[test]
    fn unknown_winner_seat_rates_nobody() {
        let ranking = QuickPlayRanking::in_memory();
        assert!(ranking
            .rate_match(&[player(0, "hf:A#aaaaaa"), player(1, "hf:B#bbbbbb")], 3)
            .is_empty());
        assert!(ranking.rating_of("hf:A#aaaaaa").is_none());
    }

    #[test]
    fn provisional_until_ten_matches() {
        let ranking = QuickPlayRanking::in_memory();
        for _ in 0..PROVISIONAL_MATCHES {
            assert!(ranking.rating_of("hf:A#aaaaaa").map(|r| r.is_provisional()).unwrap_or(true));
            ranking.rate_match(&[player(0, "hf:A#aaaaaa"), RatedSeat::Unrated { seat: 1 }], 0);
        }
        assert!(!ranking.rating_of("hf:A#aaaaaa").unwrap().is_provisional());
    }

    #[test]
    fn nearest_bot_follows_the_ladder() {
        assert_eq!(nearest_bot_rating(600.0), 667);
        assert_eq!(nearest_bot_rating(850.0), 833);
        assert_eq!(nearest_bot_rating(1500.0), 1000);
    }

    #[test]
    fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("qp-ratings-{}", uuid::Uuid::new_v4()));

        let ranking = QuickPlayRanking::open(&dir);
        ranking.note_name("hf:LILI#14a67b", "LILI#14a67b");
        ranking.rate_match(&[player(0, "hf:LILI#14a67b"), player(1, "steam:1")], 0);
        ranking.save_or_warn();
        let saved = ranking.rating_of("hf:LILI#14a67b").unwrap();
        assert_eq!(saved.name, "LILI");
        assert!(!dir.join("quickplay-ratings.json.tmp").exists());

        let reopened = QuickPlayRanking::open(&dir);
        assert_eq!(reopened.rating_of("hf:LILI#14a67b"), Some(saved));
        assert_eq!(reopened.rating_of("steam:1").unwrap().matches, 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unwritable_dir_keeps_ratings_in_memory() {
        let file = std::env::temp_dir().join(format!("qp-not-a-dir-{}", uuid::Uuid::new_v4()));
        std::fs::write(&file, "x").unwrap();

        let ranking = QuickPlayRanking::open(&file.join("sub"));
        assert!(ranking.path.is_none());
        ranking.rate_match(&[player(0, "hf:A#aaaaaa"), player(1, "hf:B#bbbbbb")], 0);
        assert_eq!(ranking.rating_of("hf:A#aaaaaa").unwrap().matches, 1);

        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn leaderboard_hides_secrets_and_tells_namesakes_apart() {
        let ranking = QuickPlayRanking::in_memory();
        ranking.note_name("hf:LILI#14a67b", "LILI#14a67b");
        ranking.note_name("hf:LILI#zzzzzz", "LILI");
        ranking.note_name("hf:BOB#bbbbbb", "BOB");
        ranking.rate_match(&[player(0, "hf:LILI#14a67b"), player(1, "hf:LILI#zzzzzz")], 0);
        ranking.rate_match(&[player(0, "hf:BOB#bbbbbb"), player(1, "hf:LILI#zzzzzz")], 0);

        let view = ranking.leaderboard_view(Some("hf:LILI#zzzzzz"));
        assert_eq!(view.total, 3);
        let names: Vec<String> = view.entries.iter().map(|e| e.name.clone()).collect();
        assert!(names.contains(&"BOB".to_string()));
        assert!(names.iter().filter(|n| n.starts_with("LILI (")).count() == 2);
        assert_eq!(view.own.as_ref().unwrap().rank, 3);
        assert_eq!(view.around.len(), 3);

        let json = serde_json::to_string(&crate::msg::ServerMsg::Leaderboard {
            entries: view.entries,
            own: view.own,
            around: view.around,
            total: view.total,
        })
        .unwrap();
        assert!(!json.contains("14a67b") && !json.contains("zzzzzz") && !json.contains("hf:"));

        let profile = ranking.profile(Some("hf:LILI#14a67b"), None).unwrap();
        assert_eq!(profile.history.name, "LILI");
        assert_eq!(profile.matches, Some(1));
        assert_eq!(profile.provisional, Some(true));
        let by_rank = ranking.profile(None, Some(1)).unwrap();
        assert_eq!(by_rank.rank, Some(1));
        let json = serde_json::to_string(&by_rank).unwrap();
        assert!(!json.contains("14a67b") && !json.contains("hf:"));
    }

    #[test]
    fn own_profile_before_any_match_is_the_start_rating() {
        let ranking = QuickPlayRanking::in_memory();
        ranking.note_name("hf:NEW#abc123", "NEW");
        let profile = ranking.profile(Some("hf:NEW#abc123"), None).unwrap();
        assert_eq!(profile.rating, Some(1000));
        assert_eq!(profile.provisional, Some(true));
        assert_eq!(profile.matches, Some(0));
        assert_eq!(profile.rank, None);
        assert!(ranking.profile(None, None).is_none());
    }
}
