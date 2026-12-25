# Private Versus duel smoke test

This feature is off unless `VS_BOT_ROOT` is configured. It is independent of Quick Play, the ratings database and the Quick Play launcher. Use a disposable matchmaking instance, loopback-only listeners (including relay and metrics), fresh data directories and a test browser profile. Do not point a test peer at public matchmaking.

## Server prerequisites

Set `VS_BOT_ROOT` to an absolute, operator-controlled directory outside the web root. The matchmaking account needs read/execute access, not write access. Its layout is:

- `target/release/tfbot-net`: a trusted executable supporting the `VS_BOT_TICKET` join and `--game-dir`. **Do not use a legacy peer**: normal player joins cannot claim this seat.
- `game/Content`: the server's private, licensed game data, never included in the repository or the client download. The launcher clears the environment, so a peer cannot rely on its usual home-relative game path.
- `bots/`: install any of `warden.tfbot`, `oracle.tfbot`, `sledge.tfbot`, `berserk.tfbot`, `swirl.tfbot`. Only these fixed names are resolved. Install the matching files, not user uploads.

The peer connects to loopback on the matchmaking `PORT` (default 3000). No TURN configuration is forwarded. Direct connectivity in this test does not prove connectivity across the Internet. Two concurrent peers per process at most. Configure a separate process group supervisor for shutdown. Do not log request bodies, child environments or join tickets.

`VS_BOT_LEARN_DIR` (optional, absolute, written by the bots): where the bots keep what they learn. Without it none learns; with it, only those its `settings.json` names (tfbot-net, docs/learning.md). Install a tfbot-net that knows `--learn-dir` first: an older one would not start.

## Protocol and limits

`ServerBots` is an optional catalogue of IDs on the lobby. Omission means there is no server selector. The host can send `{"AddServerBot":{"seat":1,"bot":"lili.warden"}}` (zero-based). An optional `"reaction_ms"` (0, 50 or 100; 0 without it) is given to the peer as `--reaction-ms`, except 0; any other number is refused. The server reserves a place for 20 seconds, starts the peer and accepts its single-use ticket on a loopback `JoinLobby`. The host never receives the ticket. `ServerBot` and `BotKind` come from matchmaking; a nickname is not evidence that a bot is hosted. No fallback to a local bot occurs. A refusal is logged and shown to the host as a `Notice` (all places taken: "All server bots are busy, try again later").

Only one human host and one server peer, Standard or Private, Last Man Standing or Headhunters, no series, normal width. Variants: those that only change what is drawn (SECRET ARROWS, SHOW DODGE COOLDOWN, SHOW TREASURE SPAWNS, BIG HEADS, STEALTH ARCHERS), and NO AUTOBALANCE with SYMMETRICAL TREASURE together; any other is refused by name. Random resolves once to tower 0, 3 or 10 when the peer joins. An explicit tower is preserved. The leader's own tower (`Hyperfold.Tower` in the mods) keeps `MapId` -1: the peer downloads it from the leader. The server asks the program first (`tfbot-net --features` must print `own-tower`, within 3 seconds); any other peer is refused on such a tower. Remove the bot before changing settings. The peer keeps its seat after a match and gets ready again. After `VS_BOT_IDLE_SECS` (default 300) without a match in the lobby, its seat and its place on the server are given back and the people of the lobby read it in a `Notice`; it is never removed during a match. The server records the peer's rematch vote itself (not in Quick Play): the host decides. In Headhunters the peer sends no result: the people's reports are enough. Mixed guest parties, teams, three or four archers and ranked games are not implemented. Co-op is another bot: below.

## Checks

1. Run `cargo test --locked private_seat_is_exclusive_and_single_use`. Verify the catalogue is absent with the variable unset.
2. Omit `warden.tfbot` from the client package and updates. Create a private Versus room. In Manage Seats choose an open seat, switch from THIS DEVICE to SERVER with left/right and select WARDEN. Check the league rank, the SERVER controller group and the separate remote peer. A built-in bot with the same label is not sufficient proof.
3. Ready the human and start. Verify the gameplay connection, not just ping measurement or `Level`: check increasing received packet counts and changing remote inputs. Play through results. Reject any initialization timeout, early disconnect or desync. Check winner and scores, and compare the two recordings over nonempty common frames if available. A browser process exiting with status zero alone is not a pass.
4. Check the child exits after the match or host departure. Also test removing the bot before start, then adding it again. Do not enable on live matchmaking solely on the strength of the loopback test.

## The co-op bot

One bot, `hyperfold.coop`, played by TowerFall itself: a service of its own runs the game (Hyperfold's repository, `server/coop-bot`), never this process. Off unless `COOP_BOT_PORT` names the service's port on this machine. Every 10 s the server asks it which modes it plays; a new lobby lists `hyperfold.coop` (Quest) and `hyperfold.coop.darkworld` in `ServerBots` only while it answers.

`{"AddServerBot":{"seat":1,"bot":"hyperfold.coop"}}`: one human host alone, Standard or Private, Quest or Dark World, an open seat. The seat is kept 120 s (a whole game starts), the host reads a `Notice` meanwhile, and another if the bot does not come. The ticket, the loopback join and the seat are the Versus bots'. One connection to the service is one game: it is closed, and the game stopped, when the bot is removed, the host leaves, the lobby disappears or after `COOP_BOT_IDLE_SECS` (default 300) without a match. A co-op tower ends without a winner, so no countdown opens: the bot's RESTART vote is recorded with the first person's.

Tests: `cargo test --locked coop_bot`.
