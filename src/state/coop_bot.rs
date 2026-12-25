//! The co-op bot played by the server: TowerFall itself, run by a service of its own on this machine (Hyperfold, server/coop-bot), not by
//! this process. One connection to the service is one game: closed, the game is stopped; the service closes it when the game is over.
//! The seat, its ticket and the way it is given back are those of the Versus bots (`versus_bot.rs`).
use std::{net::SocketAddr, sync::{Arc, Mutex}, time::{Duration, Instant}};

use serde_json::{json, Value};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, net::TcpStream};
use tracing::{info, warn};
use uuid::Uuid;

use super::{lobby::{Lobby, LobbyKind}, versus_bot::{idle_limit, Reservation}, AppState};
use crate::msg::ServerMsg;

/// The bot's id on its seat, as the game names it. Said by a lobby (`ServerBots`), it means: for Quest.
pub const KIND: &str = "hyperfold.coop";
const DARK_WORLD_OFFER: &str = "hyperfold.coop.darkworld";
pub const NAME: &str = "BOT";
/// `TowerFall.Modes`.
const QUEST_MODE: i32 = 0;
const DARK_WORLD_MODE: i32 = 1;
/// A whole game starts first: about half a minute, more on a busy machine.
const WAIT: Duration = Duration::from_secs(120);
const ANSWER_WAIT: Duration = Duration::from_secs(5);

const STARTING: &str = "The server's bot is coming, it may take a minute";
const NOT_COMING: &str = "The server's bot could not come, try again";
pub const BUSY: &str = "The server's co-op bot is busy, try again later";

#[derive(Debug)]
pub struct CoopBots {
    service: SocketAddr,
    idle: Duration,
    /// The modes the service answered last; none while it does not answer.
    modes: Mutex<Vec<i32>>,
}

impl CoopBots {
    /// `COOP_BOT_PORT`: the service, always on this machine.
    pub fn from_env() -> Option<Self> {
        let port = std::env::var("COOP_BOT_PORT").ok()?.trim().parse::<u16>().ok()?;
        Some(Self::new(port, idle_limit(std::env::var("COOP_BOT_IDLE_SECS").ok().as_deref())))
    }

    fn new(port: u16, idle: Duration) -> Self {
        Self { service: SocketAddr::from(([127, 0, 0, 1], port)), idle, modes: Mutex::new(vec![]) }
    }

    fn plays(&self, mode: i32) -> bool {
        self.modes.lock().unwrap().contains(&mode)
    }

    /// One question, one line back. The connection is the game's life when the question was to run one.
    async fn ask(&self, question: Value) -> Result<(Value, BufReader<TcpStream>), String> {
        let exchange = async {
            let mut stream = BufReader::new(TcpStream::connect(self.service).await?);
            stream.write_all(format!("{question}\n").as_bytes()).await?;
            stream.flush().await?;
            let mut line = String::new();
            (&mut stream).take(1024).read_line(&mut line).await?;
            let answer = serde_json::from_str::<Value>(&line)?;
            Ok::<_, std::io::Error>((answer, stream))
        };
        match tokio::time::timeout(ANSWER_WAIT, exchange).await {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err("no answer".into()),
        }
    }
}

fn reserve(lobby: &mut Lobby, host: SocketAddr, seat: usize, plays: impl Fn(i32) -> bool) -> Result<Uuid, String> {
    let game = lobby.game_data();
    if !matches!(game.mode, QUEST_MODE | DARK_WORLD_MODE) || game.map_id < 0 {
        return Err("This bot plays co-op only".into());
    }
    if !plays(game.mode) {
        return Err("The server's bot does not play this mode".into());
    }
    if !lobby.is_host_addr(&host.to_string()) || !matches!(lobby.kind(), LobbyKind::Standard | LobbyKind::Private)
        || lobby.in_game() || lobby.is_series_lobby() || lobby.versus_busy() || lobby.players().len() != 1
        || seat >= lobby.max_players() || lobby.closed_seats().contains(&seat) || lobby.addr_on_seat(seat).is_some() {
        return Err("A server bot needs an open seat and one player".into());
    }
    let ticket = Uuid::new_v4();
    lobby.versus_pending = Some(Reservation { ticket, seat, host, kind: KIND.into(), created: Instant::now(), wait: WAIT });
    Ok(ticket)
}

impl AppState {
    pub fn with_coop_bots(mut self, coop_bots: Option<CoopBots>) -> Self {
        self.coop_bots = coop_bots.map(Arc::new);
        self
    }

    /// What a new lobby says it can ask for.
    pub(super) fn coop_bot_offers(&self) -> Vec<String> {
        let Some(bots) = &self.coop_bots else { return vec![] };
        [(QUEST_MODE, KIND), (DARK_WORLD_MODE, DARK_WORLD_OFFER)].into_iter().filter(|(mode, _)| bots.plays(*mode)).map(|(_, id)| id.to_owned()).collect()
    }

    /// Every few seconds: does the service answer, and for which modes?
    pub async fn coop_bot_tick(&self) {
        let Some(bots) = &self.coop_bots else { return };
        let modes: Vec<i32> = match bots.ask(json!({"op": "hello"})).await {
            Ok((answer, _)) => answer["modes"].as_array().map(|m| m.iter().filter_map(|v| v.as_i64()).map(|v| v as i32).collect()).unwrap_or_default(),
            Err(_) => vec![],
        };
        let mut known = bots.modes.lock().unwrap();
        if *known != modes {
            info!("Co-op bot service: modes {modes:?}");
            *known = modes;
        }
    }

    pub(super) async fn request_coop_bot(&self, host: SocketAddr, seat: usize) -> Result<(), String> {
        if self.is_draining() { return Err("Server restarting".into()); }
        let bots = self.coop_bots.clone().ok_or("Server bots disabled")?;
        let (room, ticket) = {
            let mut lobbies = self.lobbies.lock().await;
            let lobby = lobbies.iter_mut().find(|l| l.is_host_addr(&host.to_string())).ok_or("Only the host can add bots")?;
            (lobby.room_id(), reserve(lobby, host, seat, |mode| bots.plays(mode))?)
        };
        let port = std::env::var("PORT").ok().and_then(|s| s.parse::<u16>().ok()).unwrap_or(3000);
        let mut game = match bots.ask(json!({"op": "run", "room": room, "ticket": ticket.to_string(), "port": port})).await {
            Ok((answer, stream)) if answer["ok"] == true => stream,
            refused => {
                warn!("Co-op bot for room {room} refused: {}", refused.map_or_else(|e| e, |(answer, _)| answer["why"].to_string()));
                self.forget_ticket(&room, ticket).await;
                return Err(BUSY.into());
            }
        };
        self.send_msg_to_addrs(&[host.to_string()], ServerMsg::Notice { text: STARTING.into() }).await;
        let state = self.clone();
        tokio::spawn(async move {
            let left = {
                // The service says why in one line, then closes.
                let over = async {
                    let mut why = String::new();
                    let _ = (&mut game).take(1024).read_line(&mut why).await;
                    info!("Co-op bot of room {room}: {}", why.trim());
                };
                state.follow_server_bot(&room, seat, ticket, bots.idle, over).await
            };
            drop(game);   // still running: this stops it
            if !left.seated {
                let waiting = state.lobbies.lock().await.iter().any(|l| l.room_id() == room && l.is_host_addr(&host.to_string()));
                if waiting { state.send_msg_to_addrs(&[host.to_string()], ServerMsg::Notice { text: NOT_COMING.into() }).await; }
            }
            state.server_bot_left(&room, ticket, left, bots.idle).await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::*;
    use axum_typed_websockets::Message;
    use tokio::{net::TcpListener, sync::mpsc};

    /// A service that answers `answer` to a run, tells what it was asked, then `end` when the lobby server hangs up.
    /// `ends`: it closes by itself after that long.
    async fn service(answer: &'static str, ends: Option<Duration>) -> (u16, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (told, asked) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let told = told.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    if line.contains("hello") {
                        stream.write_all(b"{\"ok\":true,\"modes\":[0],\"places\":1,\"free\":1}\n").await.unwrap();
                        return;
                    }
                    told.send(line).unwrap();
                    stream.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
                    let mut byte = [0];
                    match ends {
                        Some(after) => tokio::time::sleep(after).await,
                        None => { let _ = stream.read(&mut byte).await; told.send("end".into()).unwrap(); }
                    }
                });
            }
        });
        (port, asked)
    }

    struct Table { state: AppState, host: SocketAddr, bot: SocketAddr, room: String, inbox: mpsc::Receiver<Message<ServerMsg>> }

    async fn quest_lobby(port: u16, idle: Duration) -> Table {
        let (host, bot) = (test_addr(1), "127.0.0.1:38010".parse().unwrap());
        let state = state_with_clients(&[host, bot]).await.with_coop_bots(Some(CoopBots::new(port, idle)));
        state.coop_bot_tick().await;
        let mut lobby = lobby_payload(LobbyKind::Private, "coop");
        let mut game = lobby.game_data();
        (game.mode, game.map_id) = (QUEST_MODE, 4);
        lobby.update_settings(2, game, vec![]);
        let room = state.add_lobby(&mut lobby, host, 1).await.unwrap().room_id();
        let (sender, inbox) = mpsc::channel(64);
        state.add_connexion(host, sender).await.unwrap();
        Table { state, host, bot, room, inbox }
    }

    fn notices(inbox: &mut mpsc::Receiver<Message<ServerMsg>>) -> Vec<String> {
        std::iter::from_fn(|| inbox.try_recv().ok()).filter_map(|m| match m { Message::Item(ServerMsg::Notice { text }) => Some(text), _ => None }).collect()
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..100 {
            if done() { return; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what}");
    }

    fn said_by(lobby: &Lobby) -> Vec<String> {
        serde_json::from_value(serde_json::to_value(lobby).unwrap().get("ServerBots").cloned().unwrap_or(json!([]))).unwrap()
    }

    #[tokio::test]
    async fn the_coop_bot_is_offered_only_while_its_service_answers() {
        let (port, _asked) = service("", None).await;
        let t = quest_lobby(port, Duration::from_secs(60)).await;
        assert_eq!(said_by(&t.state.lobbies.lock().await[0]), [KIND], "Quest only: what the service says it plays");
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let mut t = quest_lobby(closed, Duration::from_secs(60)).await;
        assert!(said_by(&t.state.lobbies.lock().await[0]).is_empty());
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        assert_eq!(notices(&mut t.inbox).len(), 1, "asked all the same: refused, and said");
        assert!(!t.state.lobbies.lock().await[0].versus_busy());
    }

    #[tokio::test]
    async fn the_coop_bot_sits_restarts_and_its_game_stops_when_removed() {
        let (port, mut asked) = service("{\"ok\":true}", None).await;
        let mut t = quest_lobby(port, Duration::from_secs(60)).await;
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        let run: Value = serde_json::from_str(&asked.recv().await.unwrap()).unwrap();
        assert_eq!((run["op"].as_str(), run["room"].as_str()), (Some("run"), Some(t.room.as_str())));
        assert_eq!(notices(&mut t.inbox), [STARTING]);
        let ticket = run["ticket"].as_str().unwrap().to_owned();
        assert!(t.state.join_versus_bot(&t.room, t.bot, "wrong").await.is_err());
        t.state.lobbies.lock().await[0].versus_pending.as_mut().unwrap().created -= Duration::from_secs(60);
        let (lobby, _) = t.state.join_versus_bot(&t.room, t.bot, &ticket).await.expect("a whole game takes longer to start than a Versus bot");
        let seat = lobby.players().into_iter().find(|p| p.seat() == 1).unwrap();
        assert_eq!((seat.name().as_str(), seat.is_server_bot(), lobby.game_data().map_id), (NAME, true, 4));

        // The end of a co-op tower: the person's RESTART alone starts it again, each time.
        for _ in 0..2 {
            {
                let l = &mut t.state.lobbies.lock().await[0];
                if l.end_game_choice().is_none() { l.initialize_end_game_choice(); }
                l.set_in_game(true);
            }
            let seed = t.state.lobbies.lock().await[0].game_data().seed;
            t.state.rematch_lobby(t.host).await.unwrap();
            t.state.end_game_action(t.room.clone()).await;
            let l = t.state.lobbies.lock().await[0].clone();
            assert!(l.in_game() && l.live_end_game_votes().is_empty(), "started again, the votes counted");
            assert_ne!(l.game_data().seed, seed);
        }

        t.state.lobbies.lock().await[0].set_in_game(false);
        assert!(asked.try_recv().is_err(), "the game runs until it is no longer wanted");
        t.state.kick_seat(t.host, 1).await.unwrap();
        let mut last = String::new();
        until("the game is stopped", || { last = asked.try_recv().unwrap_or_default(); last == "end" }).await;
        assert!(!t.state.lobbies.lock().await[0].versus_busy());
    }

    #[tokio::test]
    async fn the_coop_bots_game_stops_with_the_lobby() {
        let (port, mut asked) = service("{\"ok\":true}", None).await;
        let t = quest_lobby(port, Duration::from_secs(60)).await;
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        asked.recv().await.unwrap();
        t.state.lobbies.lock().await.clear();
        until("the game is stopped", || asked.try_recv().is_ok_and(|e| e == "end")).await;
    }

    #[tokio::test]
    async fn an_idle_coop_bot_gives_its_seat_back() {
        let (port, mut asked) = service("{\"ok\":true}", None).await;
        let mut t = quest_lobby(port, Duration::from_secs(1)).await;
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        let run: Value = serde_json::from_str(&asked.recv().await.unwrap()).unwrap();
        t.state.join_versus_bot(&t.room, t.bot, run["ticket"].as_str().unwrap()).await.unwrap();
        until("the game is stopped", || asked.try_recv().is_ok_and(|e| e == "end")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(t.state.lobbies.lock().await[0].players().len(), 1);
        assert!(notices(&mut t.inbox).iter().any(|n| n.contains("without a match")));
    }

    #[tokio::test]
    async fn a_coop_bot_that_does_not_come_is_said_and_can_be_asked_again() {
        let (port, _asked) = service("{\"ok\":false,\"why\":\"busy\"}", None).await;
        let mut t = quest_lobby(port, Duration::from_secs(60)).await;
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        assert_eq!(notices(&mut t.inbox), [BUSY]);
        assert!(!t.state.lobbies.lock().await[0].versus_busy());

        let (port, _asked) = service("{\"ok\":true}", Some(Duration::from_millis(200))).await;   // the game dies before it joins
        let mut t = quest_lobby(port, Duration::from_secs(60)).await;
        t.state.add_server_bot(t.host, 1, KIND, None).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(notices(&mut t.inbox), [STARTING, NOT_COMING]);
        assert!(!t.state.lobbies.lock().await[0].versus_busy());
    }

    #[tokio::test]
    async fn only_the_host_alone_in_a_coop_lobby_gets_the_coop_bot() {
        let (port, _asked) = service("{\"ok\":true}", None).await;
        let t = quest_lobby(port, Duration::from_secs(60)).await;
        let quest = |mode: i32| mode == QUEST_MODE;
        let l = &mut t.state.lobbies.lock().await[0];
        assert!(reserve(l, t.bot, 1, quest).is_err(), "not the host");
        assert!(reserve(l, t.host, 0, quest).is_err(), "its own seat");
        assert!(reserve(l, t.host, 2, quest).is_err(), "Quest has two seats");
        for (mode, map) in [(3, 4), (DARK_WORLD_MODE, 0), (QUEST_MODE, -1)] {
            let mut game = l.game_data();
            (game.mode, game.map_id) = (mode, map);
            l.update_settings(2, game, vec![]);
            assert!(reserve(l, t.host, 1, quest).is_err(), "mode {mode}, tower {map}");
        }
        let mut game = l.game_data();
        (game.mode, game.map_id) = (QUEST_MODE, 0);
        l.update_settings(2, game, vec![]);
        assert!(reserve(l, t.host, 1, quest).is_ok());
        assert!(reserve(l, t.host, 1, quest).is_err(), "one at a time");
    }
}
