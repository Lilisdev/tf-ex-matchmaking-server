use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::identity_keys::Secret;
use crate::state::lobby::{GameData, Lobby, Mod, Player};

#[derive(Debug, Serialize, Clone)]
pub enum ServerMsg {
    KeepAlive {},
    GetLobbiesResponse {
        lobbies: Vec<Lobby>,
    },
    Leaderboard {
        entries: Vec<LeaderboardEntry>,
        own: Option<LeaderboardEntry>,
        around: Vec<LeaderboardEntry>,
        total: u32,
    },
    PlayerProfile {
        rank: Option<u32>,
        profile: Option<PlayerProfile>,
    },
    CreateLobbyResponse {
        success: bool,
        message: String,
        lobby: Option<Lobby>,
    },
    JoinLobbyResponse {
        success: bool,
        message: String,
        room_peer_id: String,
        lobby: Option<Lobby>,
    },
    LobbyUpdate {
        lobby: Lobby,
    },
    LeaveLobbyResponse {
        success: bool,
        message: String,
    },
    RematchLobby {},
    StartLobby {},
    ArcherSelectLobby {},
    SeriesLobby {},
    PrivateJoinResult {
        success: bool,
        message: String,
        room_peer_id: String,
        lobby: Option<Lobby>,
    },
    QuickPlayStatus {
        queued: bool,
        searching_standard: u32,
        searching_wide: u32,
        message: String,
    },
    QuickPlayMatchFound {
        lobby: Lobby,
        room_peer_id: String,
    },
    RankedStatus {
        queued: bool,
        searching_standard: u32,
        searching_wide: u32,
        message: String,
    },
    RankedMatchFound {
        lobby: Lobby,
        room_peer_id: String,
    },
    RankedReady {},
    SpectatorJoined {
        room_peer_id: String,
    },
    SkinChunk {
        chunk: SkinChunk,
        from: String,
    },
    KickedFromLobby {
        reason: String,
    },
    /// Hyperfold: this seat was voted out of the match, everyone goes on without it.
    SeatVotedOut {
        seat: usize,
        room_peer_id: String,
    },
    Notice {
        text: String,
    },
    UpdateRequired {
        version: String,
    },
}

impl ServerMsg {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::KeepAlive {} => "KeepAlive",
            Self::GetLobbiesResponse { .. } => "GetLobbiesResponse",
            Self::Leaderboard { .. } => "Leaderboard",
            Self::PlayerProfile { .. } => "PlayerProfile",
            Self::CreateLobbyResponse { .. } => "CreateLobbyResponse",
            Self::JoinLobbyResponse { .. } => "JoinLobbyResponse",
            Self::LobbyUpdate { .. } => "LobbyUpdate",
            Self::LeaveLobbyResponse { .. } => "LeaveLobbyResponse",
            Self::RematchLobby {} => "RematchLobby",
            Self::StartLobby {} => "StartLobby",
            Self::ArcherSelectLobby {} => "ArcherSelectLobby",
            Self::SeriesLobby {} => "SeriesLobby",
            Self::PrivateJoinResult { .. } => "PrivateJoinResult",
            Self::QuickPlayStatus { .. } => "QuickPlayStatus",
            Self::QuickPlayMatchFound { .. } => "QuickPlayMatchFound",
            Self::RankedStatus { .. } => "RankedStatus",
            Self::RankedMatchFound { .. } => "RankedMatchFound",
            Self::RankedReady {} => "RankedReady",
            Self::SpectatorJoined { .. } => "SpectatorJoined",
            Self::SkinChunk { .. } => "SkinChunk",
            Self::KickedFromLobby { .. } => "KickedFromLobby",
            Self::SeatVotedOut { .. } => "SeatVotedOut",
            Self::Notice { .. } => "Notice",
            Self::UpdateRequired { .. } => "UpdateRequired",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinChunk {
    pub bundle_id: String,
    pub custom_archer_id: String,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub data: String,
}

#[derive(Debug, Deserialize)]
pub enum ClientMsg {
    KeepAlive {},
    Identify {
        player_id: String,
        name: String,
        /// Hyperfold: the page's secret key (identity_keys.rs). Pages up to 0.31.0 and TF.EX have none.
        #[serde(default)]
        key: Option<Secret>,
    },
    GetLobbies {},
    GetLeaderboard {},
    GetPlayerProfile {
        #[serde(default)]
        rank: Option<u32>,
    },
    CreateLobby {
        lobby: Lobby,
        #[serde(default = "default_local_player")]
        local_players: usize,
    },
    JoinLobby {
        #[serde(default)]
        bot_ticket: Option<String>,
        room_id: String,
        name: String,
        is_player: bool,
        #[serde(default = "default_local_player")]
        local_players: usize,
    },
    UpdatePlayer {
        player: Player,
    },
    UpdateLobbySettings {
        max_players: usize,
        game_data: GameData,
        mods: Vec<Mod>,
    },
    LeaveLobby {
        #[serde(default)]
        link_lost: bool,
    },
    RematchLobbyChoice {},
    StartLobbyChoice {},
    ArcherSelectChoice {},
    SeriesContinueChoice {},
    SeriesPickMap {
        map_id: i32,
    },
    MatchEnded {
        #[serde(default)]
        winner_seat: Option<i32>,
        #[serde(default)]
        frame: Option<i32>,
        #[serde(default)]
        checksum: Option<String>,
        #[serde(default)]
        scores: Option<Vec<i32>>,
        #[serde(default)]
        stats: Option<Vec<SeatStats>>,
        #[serde(default)]
        tower: Option<i32>,
    },
    JoinPrivate {
        code: String,
        name: String,
        is_player: bool,
        #[serde(default = "default_local_player")]
        local_players: usize,
    },
    EnterQuickPlay {
        name: String,
        #[serde(default)]
        is_wide: bool,
        #[serde(default = "default_local_player")]
        local_players: usize,
        /// Hyperfold: "humans" (default, never a bot), "bots" (a bot at once) or "any" (a bot
        /// after `QP_BOT_AFTER_SECS` without a human).
        #[serde(default = "default_opponents")]
        opponents: String,
        /// Hyperfold: the queue, by its network rules: "hyperfold" (default, what a client that says nothing gets) or
        /// "tfex". Two queues never meet.
        #[serde(default)]
        rules: String,
    },
    ExitQuickPlay {},
    EnterRanked {
        name: String,
        #[serde(default)]
        is_wide: bool,
    },
    ExitRanked {},
    SkinChunk {
        chunk: SkinChunk,
    },
    PeerMeasured {
        room_peer_id: String,
    },
    /// Hyperfold: the host opened (true) or left (false) its lobby settings.
    SetHostEditing {
        editing: bool,
    },
    /// Hyperfold: the host closes or reopens an empty seat.
    SetSeatClosed {
        seat: usize,
        closed: bool,
    },
    /// Hyperfold: this device, on a new connection, goes back to the match it was cut from.
    ResumeLobby {
        room_id: String,
        room_peer_id: String,
        /// It was in the lobby, not in its match.
        #[serde(default)]
        in_lobby: bool,
        /// The key its page gave with SetResumeKey. Pages up to 0.30.0 have none.
        #[serde(default)]
        key: Option<String>,
    },
    /// Hyperfold: the key this page will show to take its seat back.
    SetResumeKey {
        key: String,
    },
    /// Hyperfold: vote to remove a player who does not come back to the match.
    VoteOut {
        seat: usize,
    },
    /// Hyperfold: the host sends away the device sitting on a seat (not its own).
    KickSeat {
        seat: usize,
    },
    /// Hyperfold: the host gives the crown to the device sitting on a seat (its main player).
    GiveCrown {
        seat: usize,
    },
    /// Hyperfold: the host makes its lobby "public", "private" or "off".
    SetVisibility {
        visibility: String,
    },
    /// Hyperfold: the host asks for a new code, or gives one (`code`, readable letters only).
    SetJoinCode {
        #[serde(default)]
        code: Option<String>,
    },
    /// Hyperfold: the host adds a bot on a free seat. The bot is one more local player of the
    /// host's device (its inputs are sent like the host's own), named BOT.
    AddServerBot {
        seat: usize,
        bot: String,
        /// Its reaction time (`versus_bot::REACTIONS_MS`); none from a page that does not offer it: 0.
        #[serde(default)]
        reaction_ms: Option<i64>,
    },
    AddBot {
        seat: usize,
        #[serde(default)]
        bot: Option<String>,
    },
    /// Hyperfold: another controller of this device takes the first free seat (any device of the lobby, not only the host's).
    AddGuest {},
    /// Hyperfold: that controller gives its seat back.
    RemoveGuest {
        seat: usize,
    },
    /// Hyperfold: the host removes a bot of its own device from a seat.
    RemoveBot {
        seat: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatStats {
    pub seat: i32,
    pub archer: i32,
    pub archer_alt: i32,
    #[serde(default)]
    pub custom_archer_id: String,
    #[serde(default)]
    pub awards: Vec<i32>,
    #[serde(default)]
    pub raw_stats: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeaderboardEntry {
    pub rank: u32,
    pub name: String,
    pub rating: i32,
    pub matches: i64,
    /// Hyperfold Quick Play: fewer than 10 rated matches.
    pub provisional: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LeaderboardView {
    pub entries: Vec<LeaderboardEntry>,
    pub own: Option<LeaderboardEntry>,
    pub around: Vec<LeaderboardEntry>,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlayerProfile {
    pub rank: Option<u32>,
    pub rating: Option<i32>,
    pub series: Option<i64>,
    /// Hyperfold Quick Play: fewer than 10 rated matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provisional: Option<bool>,
    /// Hyperfold Quick Play: rated matches played.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<i64>,
    #[serde(flatten)]
    pub history: PlayerHistory,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatTotal {
    pub total: f64,
    pub best: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArcherPlays {
    pub archer: i32,
    pub archer_alt: i32,
    pub custom_archer_id: String,
    pub games: i64,
    pub wins: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TowerPlays {
    pub map_id: i32,
    pub games: i64,
    pub wins: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AwardCount {
    pub award: i32,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MonthSummary {
    pub month: i32,
    pub games: i64,
    pub wins: i64,
    pub kills: i64,
    pub deaths: i64,
    pub seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlayerHistory {
    pub name: String,
    pub games: i64,
    pub wins: i64,
    pub kills: i64,
    pub deaths: i64,
    pub seconds: f64,
    pub months: Vec<MonthSummary>,
    pub ranked_months: Vec<MonthSummary>,
    pub casual_months: Vec<MonthSummary>,
    pub archers: Vec<ArcherPlays>,
    pub best_towers: Vec<TowerPlays>,
    pub awards: Vec<AwardCount>,
    pub stats: BTreeMap<String, StatTotal>,
}

fn default_local_player() -> usize {
    1
}

fn default_opponents() -> String {
    "humans".to_string()
}
