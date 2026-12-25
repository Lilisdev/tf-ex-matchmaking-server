# Hyperfold Quick Play: ratings and bots (client protocol)

Server side of the Hyperfold Quick Play ratings (branch `hyperfold/quickplay-elo`).

## Wire format

The `/ws` matchmaking socket carries **JSON text frames** (`axum-typed-websockets`'
`JsonCodec`; it is not MessagePack). Messages are serde's externally tagged enums:
`{"MessageName": { ...fields }}`. Field names are exactly as written below. Message fields
are snake_case, and `Lobby` and its children are PascalCase, as in the existing protocol.

## 1. Identity: `Identify`

```json
{"Identify": {"player_id": "hf:LILI#14a67b", "name": "LILI"}}
```

- `player_id` = `"hf:" + NAME + "#" + secret`. The secret is exactly 6 characters from
  `[a-z0-9]`, and the whole id is at most 64 characters. The full id is the rating key: the
  same NAME with another secret is another player.
- `steam:...` and `local:...` ids still work as before. Any other id is refused (the server
  logs it and the client stays unidentified, so its games are not rated).
- The secret is never sent to anyone. Wherever other players see a name (lobby `Players[].Name`,
  leaderboard, profile), the server sends NAME only. Lobby names are also cleaned: a `#`
  followed by exactly 6 letters or digits is removed. Sending `"LILI#14a67b"` as a lobby name
  therefore shows `LILI`, but the client should send NAME only anyway.
- When two leaderboard players share a NAME, each is shown as `NAME (xx)`, where `xx` is
  2 hex characters of a hash (FNV-1a) of the full id. The secret cannot be recovered from it.

## 2. Searching: `EnterQuickPlay`

```json
{"EnterQuickPlay": {"name": "LILI", "is_wide": false, "local_players": 1, "opponents": "humans"}}
```

`opponents` is new and optional (old clients leave it out, which means `"humans"`):

| value      | meaning                                                                                  |
| ---------- | ---------------------------------------------------------------------------------------- |
| `"humans"` | Other players only. Never a bot, however long the wait (the default).                    |
| `"bots"`   | A match against a bot at once.                                                            |
| `"bot:R"`  | A match at once against a bot worth R (400 to 2600), which the page takes from the site's ranking. |
| `"any"`    | Other players only (user 17/12: no bot joins by itself; a bot comes only with Y, `"bots"`). |

What happens with a bot:
- the searcher gets `QuickPlayMatchFound { lobby, room_peer_id }`. For `"bots"` it arrives
  right away (a bot comes only that way: Y, "bots" or "bot:R"). This is the same message as a
  human match;
- the lobby is a normal `QuickPlay` lobby with `MaxPlayers` = local players + 1. The searcher's
  device is the host, and the bot is on the seat after the device's own players (seat 1 for a
  single player). It is the existing lobby bot, the same as `AddBot`: a `Players[]` entry with
  `Name: "BOT"`, the same `RoomPeerId` as the host, and `LocalIndex` = next local index, so the
  host's device plays it;
- nobody else is ever seated in a bot match;
- the bot is always `Ready: true`. The match starts (`StartLobby`) as soon as the searcher's
  players are ready: there is no 5 s grace, because there is one device only;
- at the end, the device sends `MatchEnded { winner_seat, ... }` as usual (seat of the bot if
  the bot won). With one device, its report alone decides the result.

### Online bots (`QP_ONLINE_BOT_CMD`, user 18/12)

When the server has `QP_ONLINE_BOT_CMD` set, the bot of a bot match is a network peer (tfbot-net
on the dedicated server, a player like any other) instead of the host's lobby bot:
- the lobby is the same (`MaxPlayers` = local players + 1), but the bot seat stays empty and is
  kept: no Quick Play searcher is seated in that lobby, and `JoinLobby` on it is refused to
  everybody but one device identified as a network bot (`Identify` player id starting with
  `local:tfbot-`, `local_players` 1). `AddBot` on the kept seat is refused too;
- the lobby plays a concrete tower instead of a random one: the server picks one of
  `QP_ONLINE_BOT_MAPS` (TF.EX Versus map ids, default `0,3,10,4`: SACRED GROUND, FLIGHT,
  TOWERFORGE, MIRAGE, the towers the bot's engine plays through; THORNWOOD 5 and BACKFIRE 2 can be
  added once their moving platforms and jump pads are ported) at random, puts it
  in `GameData.MapId` and keeps it when the match starts (a bot's engine cannot start from the
  random tower, `-1`). TF.EX's netplay map screen selects the lobby's `MapId` (`-1` = the random
  button) and confirms it, so both devices play that tower;
- the server runs the command at once (see the launcher contract below);
- the network bot joins with `JoinLobby { room_id, is_player: true, local_players: 1 }` and sits
  on the kept seat. The match is then a two-device Quick Play match: it starts as a human match
  (every player ready, connections measured, 5 s grace or full lobby: it is full) and each
  device sends its `MatchEnded`;
- if no network bot sits within `QP_ONLINE_BOT_WAIT_SECS` (15 s), the host's lobby bot takes
  the seat exactly as without the setting (`MapId` back to `-1`, a random tower), and the lobby
  gets a `LobbyUpdate`; a player who is
  already ready starts at once. The same happens if the command cannot start, or if the
  network bot leaves the lobby before the match and the wait is over;
- ratings: the network bot is a rated player (`local:tfbot-...`), so the human gets the whole
  Glicko-2 change (not the half of a lobby bot match) and the bot a quarter of its own change
  (section 4). On `RankedSeats`, the kept seat shows the ladder rating that was asked for, with
  `Bot: true`, while it is empty and while its bot has no rated match yet; once the bot has a
  rating, the seat shows it (`Bot: false`, like any rated player).

Launcher contract. `QP_ONLINE_BOT_CMD` is split on whitespace into a program and its arguments
(no shell, no quoting) and started detached for each bot match, stdin closed, each line of its
stdout / stderr written to the server log (`online bot <room id>: ...`). The match is passed in
its environment only:

| env                | value                                                                    |
| ------------------ | ------------------------------------------------------------------------ |
| `QP_ROOM_ID`       | The room to join.                                                        |
| `QP_BOT_RATING`    | The ladder rating asked for (667, 833 or 1000): the bot strength to run. |
| `QP_MODE`          | The mode the match plays: always 4, Headhunters (10 points to win).    |
| `QP_LOCAL_PLAYERS` | The searcher's local players (the bot is the archer after them).         |
| `QP_IS_WIDE`       | `true` for a WiderSet lobby, else `false`.                               |
| `QP_MAP_ID`        | The TF.EX Versus map id the match plays (one of `QP_ONLINE_BOT_MAPS`, the lobby's `MapId`). |
| `QP_MM_URL`        | The server's websocket base, the `QP_MM_URL` of the server, else `ws://127.0.0.1:$PORT`. |

The launched process must, within the wait: connect to `$QP_MM_URL/ws?version=...`, send
`Identify { player_id: "local:tfbot-...", name }`, then `JoinLobby { room_id: $QP_ROOM_ID,
name, is_player: true, local_players: 1 }` directly (a Quick Play lobby is not listed by
`GetLobbies` before it starts, so tfbot-net's `--join-lobby` search by name does not find it),
ready up and play as a joining peer, and send its `MatchEnded`. Its exit status is only logged.

## 3. Ratings on the lobby: `Lobby.RankedSeats`

Every Quick Play `Lobby` (in `QuickPlayMatchFound`, `LobbyUpdate`, ...) carries
`RankedSeats`:

```json
"RankedSeats": [
  {"Seat": 0, "Rating": 1523, "Provisional": true, "Delta": 23, "Bot": false},
  {"Seat": 1, "Rating": 1500, "Provisional": false, "Delta": null, "Bot": true}
]
```

- These are filled when the match starts (the server sends a `LobbyUpdate` just before
  `StartLobby`) and right after a rated result (`LobbyUpdate`, now with `Delta` = change of the
  shown rating for each rated seat). On a rematch they are refreshed without deltas.
- `Bot: true` marks a bot seat. A bot's `Rating` is its fixed reference rating (1200, 1500 or
  1800) and never changes.
- Local guests and unidentified players have no entry. `Bot` is new; older clients ignore it.

## 4. Own rating / leaderboard

Own rating (for the search screen):

```json
{"GetPlayerProfile": {}}            // or {"GetPlayerProfile": {"rank": null}}
```

Answer (`rank` is the leaderboard rank, null before the first rated match):

```json
{"PlayerProfile": {"rank": null, "profile": {
  "rank": null, "rating": 1500, "series": null, "provisional": true, "matches": 0,
  "name": "LILI", "games": 0, "wins": 0, "kills": 0, "deaths": 0, "seconds": 0.0,
  "months": [], "ranked_months": [], "casual_months": [], "archers": [], "best_towers": [],
  "awards": [], "stats": {}}}}
```

- `profile` is null when the client is not identified. The server ignores requests sent
  less than 250 ms apart.
- `{"GetPlayerProfile": {"rank": 3}}` returns the profile of the player at rank 3, by NAME
  only.

Leaderboard:

```json
{"GetLeaderboard": {}}
```

Answer: `{"Leaderboard": {"entries": [...top 50...], "own": {...} | null, "around": [...], "total": N}}`.
Each entry is `{"rank": 1, "name": "LILI", "rating": 1612, "matches": 14, "provisional": false}`.
`around` lists the 2 players above and below the asker, plus the asker. Only players with at
least one rated match are listed. The server ignores requests sent less than 2 s apart.

## 5. Rating rule

- Glicko-2 uses tau 0.5. New players start at rating 1500, RD 350 and volatility 0.06. The
  shown rating is `round(rating)`. A player is `provisional` while they have fewer than 10
  rated matches.
- Only `QuickPlay` lobbies are rated, and only when every device's `MatchEnded` agrees on
  `winner_seat` and on `scores` (`result_agreed`) and names a seat of the lobby. A match without
  a winner (`winner_seat` < 0) changes nothing.
- Each match is one Glicko-2 rating period per rated player:
  - the winner seat beats every other seat;
  - a loser loses to the winner only, and losers play no game among themselves.
  - Opponents count with their rating from before the match. A bot uses its fixed rating with
    RD 50. A local guest or an unidentified player counts as a new player (1500 / 350) and is
    not rated.
- Rated seats are the identified main players (`steam:`, `local:` or `hf:`). Guests and bots
  are never updated.
- In a match with a bot, each human gets half of the change: rating, RD and volatility each
  move half of the way from the old value to the new Glicko-2 value.
- A bot match takes the bot whose rating (1200 / 1500 / 1800) is nearest the searcher's
  rating.

## Steam identities and their key

A page's Steam identity is `steam:<16 hex digits>:<touch|controller|keyboard>`; the digits hash the account name, so
whoever knows the name can compute it. `Identify` therefore takes an optional `key`, 32 to 64 lowercase hex digits drawn
by the browser (`src/identity_keys.rs`).

- The first key given for an account is linked to it, for its three inputs. The server keeps its SHA-256 only, in
  `$RATINGS_DIR/identity-keys.json`.
- Another key, or none (pages up to 0.31.0), once the account is linked: the client plays unrated and gets a `Notice`.
  While no key is linked, a client without a key is rated as before.
- `hf:`, `local:` and `steam:<SteamID64>` (desktop TF.EX) need no key.
- Another device is linked with a code: `POST /identity/code` on a linked one (8 letters, once, 10 minutes, 5 wrong tries),
  then `POST /identity/link` on the new one. `POST /identity/status` answers `free`, `linked`, `other` or `unavailable`.
  Body: `{"account": "steam:<16 hex>", "key": "...", "code": "..."}`.
- 8 devices for one account; one more replaces the one unused for the longest.
- `POST /identity/devices`, for a linked device only: `{"devices": [{"id", "name", "linked", "used", "this"}]}`, the last
  used first; Unix seconds, or null when not known (linked before this was kept). `name` in the body names the device
  that asks: it is what that device says of itself, not a proof. `used` is its last `Identify`, on the disk within 10 s.
- `POST /identity/remove` with `device` (an `id`), by a linked device: 204. Its key, so also the recovery key shown on it,
  is refused from then on; its open session is told, no longer rated, and closed. 403 not a device of this account, 404 no such
  device, 409 the last device, 429 more than 10 requests in 10 minutes from this device, 503 not written (nothing is removed).
- Any linked device can remove the others: a stolen one must be removed before it does so.
- Unreadable `identity-keys.json`: it is left as it is and no page Steam account is rated until it is repaired.
- To free an account whose keys are all lost: check who asks, stop the server, remove the account's entry from
  `identity-keys.json`, start the server. The next key given takes the account, with its rating.

## 6. Server configuration

| env                 | default | meaning                                                         |
| ------------------- | ------- | --------------------------------------------------------------- |
| `RATINGS_DIR`       | `/data` | The ratings are saved to `$RATINGS_DIR/quickplay-ratings.json`. |
| `IDENTITY_KEYS`     | on      | `off`: Steam identities are believed without a key, for a server where everyone has the same test account. |
| `QP_BOT_AFTER_SECS` | -       | Removed (17/12): no bot joins a search by itself any more.      |
| `QP_ONLINE_BOT_CMD` | unset   | Bot matches wait for an online bot this command launches (section 2). Unset: the lobby bot at once. |
| `QP_ONLINE_BOT_WAIT_SECS` | `15` | Seconds a bot match waits for its online bot before the lobby bot plays. |
| `QP_ONLINE_BOT_MAPS` | `0,3,10,4` | Comma-separated TF.EX Versus map ids an online bot match picks its tower from (invalid entries skipped; none valid: the default). |
| `QP_MM_URL`         | `ws://127.0.0.1:$PORT` | The websocket base given to the online bot launcher. |

- Every rated match saves the file atomically: the server writes `quickplay-ratings.json.tmp`
  and renames it over the old file.
- If the directory can't be written (for example a `--read-only` container without a volume),
  the server logs `Quick Play ratings can't be saved ... kept in memory only` and the ratings
  are lost on restart.
- The production container runs `--read-only --tmpfs /tmp`, so it needs a writable volume on
  `/data`, for instance `-v /var/lib/towerrefall/ratings:/data`. The host directory must be
  writable by the container's user (root in this image).
