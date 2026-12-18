//! Hyperfold Quick Play online bots (user 18/12: "Quick play doit jouer des bots en ligne"):
//! when `QP_ONLINE_BOT_CMD` is set, a Quick Play bot match keeps the bot's seat free for a
//! network bot (tfbot-net, player id `local:tfbot-...`) and launches that command so the bot
//! joins the room with `JoinLobby`. If no online bot sits within `QP_ONLINE_BOT_WAIT_SECS`, the
//! host's lobby bot takes the seat as without the setting.
//!
//! Launcher contract: the command line is split on whitespace (no shell, no quoting) and run
//! with these environment variables (the data never goes through a shell):
//! - `QP_ROOM_ID`: the room to join (`JoinLobby { room_id, is_player: true, local_players: 1 }`),
//! - `QP_BOT_RATING`: the ladder rating asked for (one of `BOT_LADDER`),
//! - `QP_MODE`: the game mode the match will play (3 Last Man Standing, 4 Headhunters),
//! - `QP_LOCAL_PLAYERS`: the searcher's local players,
//! - `QP_IS_WIDE`: `true` for a WiderSet lobby,
//! - `QP_MAP_ID`: the Versus tower the match plays (one of `QP_ONLINE_BOT_MAPS`, kept as the
//!   lobby's `map_id`: the bot's engine starts only from a concrete tower),
//! - `QP_MM_URL`: the server's websocket base URL (`QP_MM_URL` of the server, else
//!   `ws://127.0.0.1:<PORT>`).

use std::{process::Stdio, time::Duration};

use rand::seq::SliceRandom;

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
};
use tracing::{info, warn};

/// Seconds a Quick Play bot match waits for its online bot before the lobby bot plays.
pub const DEFAULT_ONLINE_BOT_WAIT_SECS: u64 = 15;

/// TF.EX Versus map ids an online bot match may play (`QP_ONLINE_BOT_MAPS`): the towers the
/// bot's engine plays through (SACRED GROUND, FLIGHT, TOWERFORGE, MIRAGE). THORNWOOD (5) and
/// BACKFIRE (2) load but their moving platforms / jump pads still stop the engine mid-match.
pub const DEFAULT_ONLINE_BOT_MAPS: [i32; 4] = [0, 3, 10, 4];

/// What the online bot launcher is told about the match it must join.
#[derive(Debug, Clone, PartialEq)]
pub struct OnlineBotRequest {
    pub room_id: String,
    pub bot_rating: i32,
    pub mode: i32,
    pub local_players: usize,
    pub is_wide: bool,
    pub map_id: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnlineBotConfig {
    /// The program and its arguments (`QP_ONLINE_BOT_CMD` split on whitespace).
    pub command: Vec<String>,
    pub wait: Duration,
    pub mm_url: Option<String>,
    /// The towers an online bot match picks from (never empty).
    pub maps: Vec<i32>,
}

impl OnlineBotConfig {
    /// From `QP_ONLINE_BOT_CMD`, `QP_ONLINE_BOT_WAIT_SECS`, `QP_ONLINE_BOT_MAPS` and `QP_MM_URL` /
    /// `PORT`; None (the lobby bot at once) when no command is set.
    pub fn from_env() -> Option<Self> {
        let command = std::env::var("QP_ONLINE_BOT_CMD").ok()?;
        let wait_secs = std::env::var("QP_ONLINE_BOT_WAIT_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(DEFAULT_ONLINE_BOT_WAIT_SECS);
        let mm_url = std::env::var("QP_MM_URL").ok().or_else(|| {
            let port = std::env::var("PORT")
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(3000);
            Some(format!("ws://127.0.0.1:{}", port))
        });
        let maps = std::env::var("QP_ONLINE_BOT_MAPS").ok();
        Self::new(&command, Duration::from_secs(wait_secs), mm_url)
            .map(|config| config.with_maps(maps.as_deref()))
    }

    pub fn new(command: &str, wait: Duration, mm_url: Option<String>) -> Option<Self> {
        let command: Vec<String> = command.split_whitespace().map(str::to_string).collect();
        if command.is_empty() {
            return None;
        }
        Some(Self {
            command,
            wait,
            mm_url,
            maps: DEFAULT_ONLINE_BOT_MAPS.to_vec(),
        })
    }

    /// The towers from a comma-separated list of map ids (`QP_ONLINE_BOT_MAPS`); entries that are
    /// not ids >= 0 are skipped, and no valid entry keeps `DEFAULT_ONLINE_BOT_MAPS`.
    pub fn with_maps(mut self, list: Option<&str>) -> Self {
        let maps: Vec<i32> = list
            .unwrap_or("")
            .split(',')
            .filter_map(|id| id.trim().parse::<i32>().ok())
            .filter(|id| *id >= 0)
            .collect();
        self.maps = if maps.is_empty() {
            DEFAULT_ONLINE_BOT_MAPS.to_vec()
        } else {
            maps
        };
        self
    }

    /// A random tower of `maps` for one online bot match.
    pub fn pick_map(&self) -> i32 {
        *self
            .maps
            .choose(&mut rand::thread_rng())
            .unwrap_or(&DEFAULT_ONLINE_BOT_MAPS[0])
    }

    /// Starts the launcher for one match, detached: its output goes to the log and it is
    /// reaped when it exits. An error means it could not start.
    pub fn launch(&self, request: &OnlineBotRequest) -> Result<(), String> {
        let mut command = Command::new(&self.command[0]);
        command
            .args(&self.command[1..])
            .env("QP_ROOM_ID", &request.room_id)
            .env("QP_BOT_RATING", request.bot_rating.to_string())
            .env("QP_MODE", request.mode.to_string())
            .env("QP_LOCAL_PLAYERS", request.local_players.to_string())
            .env("QP_IS_WIDE", request.is_wide.to_string())
            .env("QP_MAP_ID", request.map_id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        match &self.mm_url {
            Some(url) => command.env("QP_MM_URL", url),
            None => command.env_remove("QP_MM_URL"),
        };

        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start {}: {}", self.command[0], err))?;

        let label = format!("online bot {}", request.room_id);
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(log_lines(stdout, label.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(log_lines(stderr, label.clone()));
        }
        tokio::spawn(async move {
            match child.wait().await {
                Ok(status) => info!("{} exited: {}", label, status),
                Err(err) => warn!("{} lost: {}", label, err),
            }
        });

        Ok(())
    }
}

async fn log_lines(stream: impl AsyncRead + Unpin, label: String) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        info!("{}: {}", label, line);
    }
}
