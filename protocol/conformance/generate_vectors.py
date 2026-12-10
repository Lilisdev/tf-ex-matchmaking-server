"""Reference generator for the TF.Net v1 test vectors (protocol/vectors).

This script is the third, independent implementation of the rules in docs/protocol.md
§10.5 (canonical JSON, SHA-256 hashes: NetConfig, state schema, DLL set, agreement),
§11.2 (light digest encoding, xxHash64) and §11.4 (desync state machine). C# (tests/TF.Net.Tests)
and Rust (mm-tfnet src/protocol_vectors.rs) check the files it writes.

Usage:
  python3 -I protocol/conformance/generate_vectors.py protocol           # rewrite protocol/vectors/*.json
  python3 -I protocol/conformance/generate_vectors.py protocol --check   # fail if a file differs
Standard library only.
"""
import hashlib
import json
import pathlib
import struct
import sys

# ---------------------------------------------------------------- canonical JSON (§10.5)

MAX_SAFE = 2**53 - 1


def canonical(value):
    """Keys sorted by code point, no whitespace, integers only, UTF-8, minimal escapes."""
    check_canonical(value)
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def check_canonical(value):
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return
    if isinstance(value, int):
        if not -MAX_SAFE <= value <= MAX_SAFE:
            raise ValueError(f"integer out of range: {value}")
        return
    if isinstance(value, float):
        raise ValueError(f"floats are not allowed: {value}")
    if isinstance(value, list):
        for item in value:
            check_canonical(item)
        return
    if isinstance(value, dict):
        for key, item in value.items():
            check_canonical(item)
        return
    raise ValueError(f"not JSON: {value!r}")


def sha256_text(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def hash_json(value) -> str:
    return sha256_text(canonical(value).encode("utf-8"))


# ---------------------------------------------------------------- agreement (§10.1, §10.5)


def sort_agreement_sets(agreement):
    """The unordered sets of the agreement, sorted before hashing (lists stay in order elsewhere)."""
    a = json.loads(json.dumps(agreement))
    if "mods" in a:
        a["mods"] = sorted(a["mods"], key=lambda m: m["id"].encode())
    schema = a.get("state_schema")
    if schema and "extensions" in schema:
        schema["extensions"] = sorted(schema["extensions"], key=lambda e: e["id"].encode())
    rng = a.get("rng")
    if rng and "streams" in rng:
        rng["streams"] = sorted(rng["streams"], key=lambda s: s["name"].encode())
    content = a.get("content")
    if content and "dlc" in content:
        content["dlc"] = sorted(content["dlc"], key=lambda d: d.encode())
    return a


def agreement_hash(agreement):
    a = sort_agreement_sets(agreement)
    a.pop("hash", None)
    return canonical(a), hash_json(a)


def agreement_parts(agreement):
    a = sort_agreement_sets(agreement)
    return {
        "net": hash_json(a["net"]),
        "state_schema": a["state_schema"]["hash"],
        "mods": hash_json(a["mods"]),
        "dlls": a["dlls"]["set"],
        "content": hash_json(a["content"]),
        "rng": hash_json(a["rng"]),
        "platform": hash_json(a["platform"]),
    }


# ---------------------------------------------------------------- state schema (§11.1)


def extension_declaration(mod_id, key, version, fields):
    return {"id": f"{mod_id}/{key}", "version": version, "fields": fields}


def extension_entry(declaration):
    return {"id": declaration["id"], "version": declaration["version"], "hash": hash_json(declaration)}


def schema_hash(base, entries):
    return hash_json({"base": base, "extensions": sorted(entries, key=lambda e: e["id"].encode())})


def mod_schema_ext(entries):
    if not entries:
        return None
    return hash_json(sorted(entries, key=lambda e: e["id"].encode()))


# ---------------------------------------------------------------- DLL set (§10.4)


def dll_set(entries):
    lines = sorted({f"{e['name']}:{e['version']}:{e['sha256']}\n" for e in entries}, key=lambda l: l.encode())
    text = "".join(lines)
    return lines, sha256_text(text.encode("utf-8")), len(lines)


# ---------------------------------------------------------------- xxHash64 and the light digest (§11.2)

P1, P2, P3, P4, P5 = (11400714785074694791, 14029467366897019727, 1609587929392839161,
                      9650029242287828579, 2870177450012600261)
M64 = 2**64 - 1


def _rotl(x, r):
    return ((x << r) | (x >> (64 - r))) & M64


def _round(acc, lane):
    acc = (acc + lane * P2) & M64
    return (_rotl(acc, 31) * P1) & M64


def _merge(acc, val):
    acc ^= _round(0, val)
    return (acc * P1 + P4) & M64


def xxh64(data: bytes, seed=0) -> int:
    n, i = len(data), 0
    if n >= 32:
        v = [(seed + P1 + P2) & M64, (seed + P2) & M64, seed & M64, (seed - P1) & M64]
        while i + 32 <= n:
            for k in range(4):
                v[k] = _round(v[k], struct.unpack_from("<Q", data, i + 8 * k)[0])
            i += 32
        h = (_rotl(v[0], 1) + _rotl(v[1], 7) + _rotl(v[2], 12) + _rotl(v[3], 18)) & M64
        for k in range(4):
            h = _merge(h, v[k])
    else:
        h = (seed + P5) & M64
    h = (h + n) & M64
    while i + 8 <= n:
        h ^= _round(0, struct.unpack_from("<Q", data, i)[0])
        h = (_rotl(h, 27) * P1 + P4) & M64
        i += 8
    if i + 4 <= n:
        h ^= (struct.unpack_from("<I", data, i)[0] * P1) & M64
        h = (_rotl(h, 23) * P2 + P3) & M64
        i += 4
    while i < n:
        h ^= (data[i] * P5) & M64
        h = (_rotl(h, 11) * P1) & M64
        i += 1
    h ^= h >> 33
    h = (h * P2) & M64
    h ^= h >> 29
    h = (h * P3) & M64
    h ^= h >> 32
    return h


assert xxh64(b"") == 0xEF46DB3751D8E999
assert xxh64(b"abc") == 0x44BC2CF5AD770999

NULL_LENGTH = 0xFFFFFFFF
PRIMITIVES = {"bool", "int32", "uint32", "int64", "uint64", "float", "double", "string", "bytes", "vector2"}


def _float32(x):
    if x != x:
        return struct.pack("<I", 0x7FC00000)
    if x == 0:
        x = 0.0
    return struct.pack("<f", x)


def _float64(x):
    if x != x:
        return struct.pack("<Q", 0x7FF8000000000000)
    if x == 0:
        x = 0.0
    return struct.pack("<d", x)


def encode_value(structs, type_name, of, value, out):
    if type_name == "bool":
        out += b"\x01" if value else b"\x00"
    elif type_name == "int32":
        out += struct.pack("<i", value)
    elif type_name == "uint32":
        out += struct.pack("<I", value)
    elif type_name == "int64":
        out += struct.pack("<q", value)
    elif type_name == "uint64":
        out += struct.pack("<Q", value)
    elif type_name == "float":
        out += _float32(value)
    elif type_name == "double":
        out += _float64(value)
    elif type_name in ("string", "bytes"):
        if value is None:
            out += struct.pack("<I", NULL_LENGTH)
        else:
            raw = value.encode("utf-8") if type_name == "string" else bytes.fromhex(value)
            out += struct.pack("<I", len(raw)) + raw
    elif type_name == "vector2":
        out += _float32(value[0]) + _float32(value[1])
    elif type_name == "list":
        if value is None:
            out += struct.pack("<I", NULL_LENGTH)
        else:
            out += struct.pack("<I", len(value))
            element_type = of if of in PRIMITIVES else "struct"
            for item in value:
                encode_value(structs, element_type, of, item, out)
    elif type_name == "struct":
        if value is None:
            out += b"\x00"
        else:
            out += b"\x01"
            encode_struct(structs, of, value, out)
    else:
        raise ValueError(type_name)


def encode_struct(structs, name, value, out):
    for field in structs[name]:
        if field["role"] != "gameplay":
            continue
        encode_value(structs, field["type"], field.get("of"), value[field["name"]], out)


def light_digest(schema, state):
    structs = {s["name"]: s["fields"] for s in schema["structs"]}
    out = bytearray()
    encode_struct(structs, schema["root"], state, out)
    return bytes(out), f"{xxh64(bytes(out)):016x}"


# ---------------------------------------------------------------- desync state machine (§11.4)

RESYNC_TIMEOUT_MS = 5000
REPEAT_WINDOW_MS = 30000


class Desync:
    def __init__(self, config):
        self.policy = config["policy"]
        self.delay = config["input_delay_frames"]
        self.authority = config["authority_seat"]
        self.state = "in_sync"
        self.last_agreed = None
        self.desynced = []
        self.resync_frame = None
        self.resync_started = None
        self.last_resolved = None

    def right_digest(self, digests):
        groups = {}
        for seat, digest in digests.items():
            groups.setdefault(digest, []).append(seat)
        if len(digests) >= 3:
            sizes = sorted((len(v) for v in groups.values()), reverse=True)
            if sizes[0] > sizes[1]:
                return max(groups, key=lambda d: len(groups[d]))
        authority = self.authority if self.authority in digests else min(digests)
        return digests[authority]

    def abort(self, frame, actions):
        actions += [{"type": "report", "phase": "aborted", "frame": frame},
                    {"type": "abort", "reason": "desync", "frame": self.last_agreed}]
        self.state = "aborted"

    def confirmed(self, frame, at, actions):
        actions.append({"type": "report", "phase": "confirmed", "frame": frame})
        if self.policy == "log_only":
            self.state = "confirmed"
        elif self.policy == "abort" or (self.last_resolved is not None and at - self.last_resolved < REPEAT_WINDOW_MS):
            self.abort(frame, actions)
        else:
            self.state = "resyncing"
            self.resync_frame = frame + 2 * self.delay
            self.resync_started = at
            actions.append({"type": "resync", "frame": self.resync_frame, "authority_seat": self.authority})

    def step(self, event):
        actions = []
        at = event["at_ms"]
        kind = event["type"]
        if self.state == "aborted":
            return actions
        if self.state == "resyncing" and at - self.resync_started >= RESYNC_TIMEOUT_MS:
            self.abort(self.resync_frame, actions)
            return actions
        if kind == "digests":
            if self.state == "resyncing":
                return actions
            frame = event["frame"]
            digests = {int(seat): d for seat, d in event["digests"].items()}
            if len(set(digests.values())) == 1:
                self.desynced = []
                self.last_agreed = frame
                self.state = "in_sync"
                return actions
            right = self.right_digest(digests)
            self.desynced = sorted(seat for seat, d in digests.items() if d != right)
            if self.state == "in_sync":
                actions.append({"type": "notice", "frame": frame})
                if self.policy == "abort":
                    self.confirmed(frame, at, actions)
                else:
                    self.state = "suspected"
                    actions.append({"type": "report", "phase": "suspected", "frame": frame})
            elif self.state == "suspected":
                self.confirmed(frame, at, actions)
        elif kind == "resync_loaded" and self.state == "resyncing":
            if event["matches"]:
                actions.append({"type": "report", "phase": "resolved", "frame": self.resync_frame,
                                "resync_ms": at - self.resync_started})
                self.last_agreed = self.resync_frame
                self.last_resolved = at
                self.desynced = []
                self.state = "in_sync"
            else:
                self.abort(self.resync_frame, actions)
        return actions

    def snapshot(self):
        return {"state": self.state, "desynced_seats": self.desynced, "last_agreed_frame": self.last_agreed}


def run_scenario(scenario):
    machine = Desync(scenario["config"])
    steps = []
    for event in scenario["events"]:
        actions = machine.step(event)
        steps.append({"event": event, "actions": actions, **machine.snapshot()})
    return {"name": scenario["name"], "config": scenario["config"], "steps": steps}


# ---------------------------------------------------------------- the vectors

NOTE = "Generated by protocol/conformance/generate_vectors.py; rules in docs/protocol.md "


def canonical_vectors():
    inputs = [
        {"b": 1, "a": [3, 1, 2], "c": {"z": None, "y": True, "x": False}},
        {"text": "quote \" backslash \\ newline \n tab \t bell \u0007 del \u007f e-acute \u00e9 snowman \u2603 clef \U0001d11e"},
        {"\u00e9": 1, "z": 2, "Z": 3, "_": 4, "a": 5, "\U0001d11e": 6, "\uffff": 7},
        {"min": -MAX_SAFE, "max": MAX_SAFE, "zero": 0, "neg": -1},
        {"empty_object": {}, "empty_array": [], "empty_string": ""},
    ]
    cases = [{"input": v, "canonical": canonical(v), "sha256": hash_json(v)} for v in inputs]
    rejected = ['{"a":1.5}', '{"a":1e3}', '{"a":9007199254740992}', '{"a":-9007199254740992}']
    return {"note": NOTE + "§10.5", "cases": cases, "rejected": rejected}


def netconfig_vectors():
    configs = [
        {"game_fps": 60, "ticks_per_frame": 1, "prediction_window": 0, "rollback_max": 0,
         "input_delay_frames": 3, "input_delay_ms": 50, "max_input_delay_frames": 8,
         "digest_interval": 60, "desync_policy": "resync_then_abort", "disconnect_timeout_ms": 30000},
        {"game_fps": 60, "ticks_per_frame": 4, "prediction_window": 15, "rollback_max": 15,
         "input_delay_frames": 1, "input_delay_ms": 17, "max_input_delay_frames": 8,
         "digest_interval": 60, "desync_policy": "abort", "disconnect_timeout_ms": 30000},
    ]
    return {"note": NOTE + "§10.1, §10.5",
            "cases": [{"net": c, "canonical": canonical(c), "hash": hash_json(c)} for c in configs]}


BRAIN_FIELDS = [
    {"name": "Target", "type": "int32", "role": "gameplay"},
    {"name": "Path", "type": "list", "role": "gameplay", "of": "vector2"},
    {"name": "Mood", "type": "float", "role": "cosmetic"},
]


def schema_vectors():
    brain = extension_declaration("Lili.ExampleBot", "brain", 1, BRAIN_FIELDS)
    opaque = extension_declaration("Some.Mod", "blob", 2, None)
    entries = [extension_entry(brain), extension_entry(opaque)]
    return {
        "note": NOTE + "§11.1, §10.5",
        "extensions": [{"declaration": d, "canonical": canonical(d), "entry": e}
                       for d, e in zip([brain, opaque], entries)],
        "schemas": [
            {"base": "TF.State/0", "extensions": [], "hash": schema_hash("TF.State/0", [])},
            {"base": "TF.State/0", "extensions": [entries[1], entries[0]],
             "hash": schema_hash("TF.State/0", entries)},
        ],
        "mod_schema_ext": [
            {"mod": "Lili.ExampleBot", "extensions": [entries[0]], "schema_ext": mod_schema_ext([entries[0]])},
            {"mod": "DShad.TF.EX", "extensions": [], "schema_ext": mod_schema_ext([])},
        ],
        "settings": [
            {"settings": {}, "hash": hash_json({})},
            {"settings": {"Ticks": "1", "Forecast": "0", "Delay": "3"},
             "hash": hash_json({"Ticks": "1", "Forecast": "0", "Delay": "3"})},
        ],
    }


def dll_vectors():
    entries = [
        {"name": "TowerFall.Patch.dll", "version": "1.3.3.3", "sha256": "aa" * 32},
        {"name": "FNA.dll", "version": "24.1.0.0", "sha256": "bb" * 32},
        {"name": "Hyperfold.Inner.dll", "version": "0.2.0.0", "sha256": "cc" * 32},
        {"name": "FortRise.dll", "version": "5.5.0.0", "sha256": "dd" * 32},
        {"name": "Hyperfold.Inner.dll", "version": "0.2.0.0", "sha256": "cc" * 32},
        {"name": "Injected.dll", "version": "0.0.0.0", "sha256": "mvid:3f2504e0-4f89-11d3-9a0c-0305e82c3301"},
    ]
    cases = []
    for chosen in (entries, entries[:1], []):
        lines, set_hash, count = dll_set(chosen)
        cases.append({"entries": chosen, "lines": lines, "set": set_hash, "count": count})
    return {"note": NOTE + "§10.4", "cases": cases}


def agreement_vectors(schema):
    brain = schema["extensions"][0]["entry"]
    dlls = dll_vectors()["cases"][0]
    settings = schema["settings"][1]["hash"]
    agreement = {
        "version": 1,
        "match": {"room_id": "room-7f3a", "index": 3},
        "authority_seat": 0,
        "net": netconfig_vectors()["cases"][0]["net"],
        "state_schema": {"base": "TF.State/0", "hash": schema_hash("TF.State/0", [brain]), "extensions": [brain]},
        "input_schema": "tfnet-input/0",
        "rng": {"seed": 1234, "streams": [{"name": "gameplay", "seed": 1234}, {"name": "bot", "seed": 99}]},
        "content": {"game": "sha256:" + "c0" * 32, "dlc": ["DarkWorld", "AscensionDLC"],
                    "levels": "sha256:" + "77" * 32, "fortrise": "5.5.0-beta.4"},
        "platform": {"math": "TF.State.DeterministicMath/1", "runtime": "any"},
        "mods": [
            {"id": "Lili.ExampleBot", "version": "1.0.0", "schema_ext": mod_schema_ext([brain]),
             "settings": hash_json({})},
            {"id": "DShad.TF.EX", "version": "0.31.0", "schema_ext": None, "settings": settings},
        ],
        "dlls": {"set": dlls["set"], "count": dlls["count"]},
    }
    text, digest = agreement_hash(agreement)
    with_hash = dict(agreement, hash="sha256:" + "00" * 32)
    return {"note": NOTE + "§10.1, §10.5", "cases": [
        {"agreement": agreement, "canonical": text, "hash": digest, "parts": agreement_parts(agreement)},
        {"agreement": with_hash, "canonical": text, "hash": digest, "parts": agreement_parts(agreement),
         "comment": "the hash member is left out before hashing"},
    ]}


SAMPLE_SCHEMA = {
    "base": "sample/0",
    "root": "GameState",
    "structs": [
        {"name": "GameState", "fields": [
            {"name": "Frame", "type": "int32", "role": "gameplay"},
            {"name": "Rng", "type": "struct", "role": "gameplay", "of": "Rng"},
            {"name": "Players", "type": "list", "role": "gameplay", "of": "Player"},
            {"name": "Arrows", "type": "list", "role": "gameplay", "of": "Arrow"},
            {"name": "Scores", "type": "list", "role": "gameplay", "of": "int32"},
            {"name": "ScreenShake", "type": "float", "role": "cosmetic"},
            {"name": "Stats", "type": "bytes", "role": "bookkeeping"},
            {"name": "Extension", "type": "bytes", "role": "gameplay"},
        ]},
        {"name": "Rng", "fields": [
            {"name": "Seed", "type": "int32", "role": "gameplay"},
            {"name": "S0", "type": "uint64", "role": "gameplay"},
            {"name": "S1", "type": "uint64", "role": "gameplay"},
        ]},
        {"name": "Player", "fields": [
            {"name": "Index", "type": "int32", "role": "gameplay"},
            {"name": "Position", "type": "vector2", "role": "gameplay"},
            {"name": "Speed", "type": "vector2", "role": "gameplay"},
            {"name": "IsDead", "type": "bool", "role": "gameplay"},
            {"name": "HatState", "type": "uint32", "role": "gameplay"},
            {"name": "Tag", "type": "string", "role": "gameplay"},
            {"name": "Ticks", "type": "int64", "role": "gameplay"},
            {"name": "AimAngle", "type": "double", "role": "gameplay"},
            {"name": "Sprite", "type": "struct", "role": "cosmetic", "of": "Sprite"},
        ]},
        {"name": "Sprite", "fields": [
            {"name": "CurrentAnimID", "type": "string", "role": "gameplay"},
            {"name": "Timer", "type": "float", "role": "gameplay"},
        ]},
        {"name": "Arrow", "fields": [
            {"name": "ArrowType", "type": "int32", "role": "gameplay"},
            {"name": "Position", "type": "vector2", "role": "gameplay"},
            {"name": "Owner", "type": "struct", "role": "gameplay", "of": "Owner"},
        ]},
        {"name": "Owner", "fields": [
            {"name": "PlayerIndex", "type": "int32", "role": "gameplay"},
        ]},
    ],
}


def sample_state(**changes):
    state = {
        "Frame": 3600,
        "Rng": {"Seed": 1234, "S0": 12345678901234567890, "S1": 42},
        "Players": [
            {"Index": 0, "Position": [160.5, 120.0], "Speed": [-0.0, 2.25], "IsDead": False, "HatState": 1,
             "Tag": "LILI", "Ticks": -5, "AimAngle": 1.5, "Sprite": {"CurrentAnimID": "idle", "Timer": 0.25}},
            {"Index": 1, "Position": [40.0, 200.75], "Speed": [0.0, 0.0], "IsDead": True, "HatState": 0,
             "Tag": None, "Ticks": 9000000000, "AimAngle": -0.0, "Sprite": None},
        ],
        "Arrows": [
            {"ArrowType": 0, "Position": [100.0, 50.5], "Owner": {"PlayerIndex": 0}},
            {"ArrowType": 3, "Position": [12.0, 8.0], "Owner": None},
        ],
        "Scores": [2, 1],
        "ScreenShake": 0.5,
        "Stats": "0102",
        "Extension": "c0ffee",
    }
    for path, value in changes.items():
        node = state
        keys = path.split("__")
        for key in keys[:-1]:
            node = node[int(key)] if isinstance(node, list) else node[key]
        last = keys[-1]
        if isinstance(node, list):
            node[int(last)] = value
        else:
            node[last] = value
    return state


def digest_vectors():
    states = [
        ("base", sample_state(), "every type once; -0.0 and +0.0 encode the same"),
        ("cosmetic-changed", sample_state(ScreenShake=4.0, Players__0__Sprite={"CurrentAnimID": "run", "Timer": 9.0},
                                          Stats="ff"),
         "only cosmetic/bookkeeping fields differ from base: same digest"),
        ("gameplay-changed", sample_state(Players__1__Position=[40.0, 201.0]), "one gameplay float differs"),
        ("null-list", sample_state(Arrows=None, Scores=[]), "a null list (0xFFFFFFFF) is not an empty list (0)"),
    ]
    cases = []
    for name, state, comment in states:
        encoded, digest = light_digest(SAMPLE_SCHEMA, state)
        cases.append({"name": name, "comment": comment, "state": state, "encoded": encoded.hex(), "digest": digest})
    xx = [{"input": data.hex(), "seed": 0, "digest": f"{xxh64(data):016x}"}
          for data in (b"", b"abc", bytes(range(31)), bytes(range(32)), bytes(range(100)))]
    full = [{"bytes": data.hex(), "digest": f"{xxh64(data):016x}"} for data in (bytes.fromhex("93a466616b65c3"),)]
    return {"note": NOTE + "§11.2", "schema": SAMPLE_SCHEMA, "light": cases, "xxhash64": xx, "full": full}


def desync_vectors():
    def d(at, frame, **digests):
        return {"type": "digests", "at_ms": at, "frame": frame, "digests": {k[1:]: v for k, v in digests.items()}}

    A, B, C = "9f2c11d07a6b3e45", "1a2b3c4d5e6f7081", "00000000000000ff"
    two = {"policy": "resync_then_abort", "input_delay_frames": 3, "authority_seat": 0}
    scenarios = [
        {"name": "false-alarm", "config": two, "events": [
            d(1000, 60, s0=A, s1=A), d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=A)]},
        {"name": "resync-success", "config": two, "events": [
            d(1000, 60, s0=A, s1=A), d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
            d(3100, 180, s0=A, s1=B),
            {"type": "resync_loaded", "at_ms": 3800, "matches": True}, d(4000, 240, s0=A, s1=A)]},
        {"name": "resync-still-different", "config": two, "events": [
            d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
            {"type": "resync_loaded", "at_ms": 3500, "matches": False}, d(4000, 240, s0=A, s1=A)]},
        {"name": "resync-timeout", "config": two, "events": [
            d(1000, 60, s0=A, s1=A), d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
            {"type": "tick", "at_ms": 7999}, {"type": "tick", "at_ms": 8000}]},
        {"name": "second-desync-within-30s", "config": two, "events": [
            d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
            {"type": "resync_loaded", "at_ms": 3400, "matches": True},
            d(10000, 600, s0=A, s1=C), d(11000, 660, s0=A, s1=C)]},
        {"name": "second-desync-after-30s", "config": two, "events": [
            d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
            {"type": "resync_loaded", "at_ms": 3400, "matches": True},
            d(40000, 2400, s0=A, s1=C), d(41000, 2460, s0=A, s1=C)]},
        {"name": "ranked-abort-at-once", "config": {"policy": "abort", "input_delay_frames": 2, "authority_seat": 0},
         "events": [d(1000, 60, s0=A, s1=A), d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=A)]},
        {"name": "log-only", "config": {"policy": "log_only", "input_delay_frames": 3, "authority_seat": 1},
         "events": [d(1000, 60, s0=A, s1=B), d(2000, 120, s0=A, s1=B), d(3000, 180, s0=A, s1=B),
                    d(4000, 240, s0=A, s1=A)]},
        {"name": "majority-of-three", "config": {"policy": "resync_then_abort", "input_delay_frames": 3,
                                                 "authority_seat": 0},
         "events": [d(1000, 60, s0=B, s1=A, s2=A), d(2000, 120, s0=B, s1=A, s2=A)]},
        {"name": "three-way-tie-uses-authority", "config": {"policy": "resync_then_abort", "input_delay_frames": 3,
                                                            "authority_seat": 2},
         "events": [d(1000, 60, s0=A, s1=B, s2=C)]},
    ]
    return {"note": NOTE + "§11.4", "scenarios": [run_scenario(s) for s in scenarios]}


def all_vectors():
    schema = schema_vectors()
    return {
        "canonical-json.json": canonical_vectors(),
        "netconfig.json": netconfig_vectors(),
        "state-schema.json": schema,
        "dll-set.json": dll_vectors(),
        "agreement.json": agreement_vectors(schema),
        "digest.json": digest_vectors(),
        "desync.json": desync_vectors(),
    }


def main(root, check):
    out_dir = pathlib.Path(root) / "vectors"
    out_dir.mkdir(exist_ok=True)
    failures = 0
    for name, content in all_vectors().items():
        text = json.dumps(content, ensure_ascii=False, indent=2) + "\n"
        path = out_dir / name
        if check:
            if not path.exists() or path.read_text(encoding="utf-8") != text:
                print("FAIL differs:", path)
                failures += 1
        else:
            path.write_text(text, encoding="utf-8")
    print(f"{len(all_vectors())} vector files, {failures} failures")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "protocol", "--check" in sys.argv))
