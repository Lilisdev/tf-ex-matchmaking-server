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
//! - `QP_MM_URL`: the server's websocket base URL (`QP_MM_URL` of the server, else
//!   `ws://127.0.0.1:<PORT>`).

use std::{process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
};
use tracing::{info, warn};

/// Seconds a Quick Play bot match waits for its online bot before the lobby bot plays.
pub const DEFAULT_ONLINE_BOT_WAIT_SECS: u64 = 15;

/// What the online bot launcher is told about the match it must join.
#[derive(Debug, Clone, PartialEq)]
pub struct OnlineBotRequest {
    pub room_id: String,
    pub bot_rating: i32,
    pub mode: i32,
    pub local_players: usize,
    pub is_wide: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnlineBotConfig {
    /// The program and its arguments (`QP_ONLINE_BOT_CMD` split on whitespace).
    pub command: Vec<String>,
    pub wait: Duration,
    pub mm_url: Option<String>,
}

impl OnlineBotConfig {
    /// From `QP_ONLINE_BOT_CMD`, `QP_ONLINE_BOT_WAIT_SECS` and `QP_MM_URL` / `PORT`; None (the
    /// lobby bot at once) when no command is set.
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
        Self::new(&command, Duration::from_secs(wait_secs), mm_url)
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
        })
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
