//! TF.Net v1 test vectors (`protocol/vectors`, the same folder as in the TF.EX fork), checked with
//! the server's own implementation of the rules of `docs/protocol.md` (TF.EX fork) §10.5, §11.2 and
//! §11.4: canonical JSON + SHA-256 (NetConfig, state schema, DLL set, agreement and its parts),
//! the light digest encoding with xxHash64, and the desync state machine. SHA-256 and xxHash64 are
//! written here (test only) so that the server takes no new dependency.

use std::{collections::BTreeMap, fs, path::PathBuf};

use serde_json::{json, Value};

fn vectors(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("protocol/vectors").join(name);
    serde_json::from_str(&fs::read_to_string(&path).expect(name)).expect(name)
}

// ------------------------------------------------------------------ SHA-256 (FIPS 180-4)

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

fn sha256_text(data: &[u8]) -> String {
    format!("sha256:{}", to_hex(&sha256(data)))
}

// ------------------------------------------------------------------ canonical JSON (§10.5)

const MAX_SAFE: i64 = 9_007_199_254_740_991;

/// Keys are re-inserted in byte order (= code point order), so the result is sorted whether or not
/// serde_json's `preserve_order` is enabled. serde_json's string escaping is the canonical one
/// (lowercase `\u00xx`, `/` and non-ASCII written as is). Floats and out-of-range integers are refused.
fn canonical(value: &Value) -> Result<String, String> {
    check_canonical(value)?;
    Ok(serde_json::to_string(&sorted_keys(value)).unwrap())
}

fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted_keys(&map[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

fn check_canonical(value: &Value) -> Result<(), String> {
    match value {
        Value::Number(n) => match n.as_i64() {
            Some(i) if (-MAX_SAFE..=MAX_SAFE).contains(&i) => Ok(()),
            _ => Err(format!("not a canonical integer: {n}")),
        },
        Value::Array(items) => items.iter().try_for_each(check_canonical),
        Value::Object(map) => map.values().try_for_each(check_canonical),
        _ => Ok(()),
    }
}

fn hash_json(value: &Value) -> String {
    sha256_text(canonical(value).unwrap().as_bytes())
}

// ------------------------------------------------------------------ agreement (§10.5 rules 3-4)

fn sort_by(list: Option<&mut Value>, key: Option<&str>) {
    if let Some(Value::Array(items)) = list {
        items.sort_by(|a, b| {
            let pick = |v: &Value| key.map_or(v.clone(), |k| v[k].clone()).as_str().unwrap().to_string();
            pick(a).cmp(&pick(b))
        });
    }
}

fn normalized(agreement: &Value) -> Value {
    let mut a = agreement.clone();
    sort_by(a.get_mut("mods"), Some("id"));
    sort_by(a.pointer_mut("/state_schema/extensions"), Some("id"));
    sort_by(a.pointer_mut("/rng/streams"), Some("name"));
    sort_by(a.pointer_mut("/content/dlc"), None);
    a.as_object_mut().unwrap().remove("hash");
    a
}

fn agreement_parts(agreement: &Value) -> Value {
    let a = normalized(agreement);
    json!({
        "net": hash_json(&a["net"]),
        "state_schema": a["state_schema"]["hash"],
        "mods": hash_json(&a["mods"]),
        "dlls": a["dlls"]["set"],
        "content": hash_json(&a["content"]),
        "rng": hash_json(&a["rng"]),
        "platform": hash_json(&a["platform"]),
    })
}

fn sorted_refs(refs: &Value) -> Value {
    let mut list = refs.as_array().unwrap().clone();
    list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Value::Array(list)
}

// ------------------------------------------------------------------ xxHash64 and the light digest (§11.2)

const P1: u64 = 11400714785074694791;
const P2: u64 = 14029467366897019727;
const P3: u64 = 1609587929392839161;
const P4: u64 = 9650029242287828579;
const P5: u64 = 2870177450012600261;

fn xx_round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn xx_merge(acc: u64, value: u64) -> u64 {
    (acc ^ xx_round(0, value)).wrapping_mul(P1).wrapping_add(P4)
}

fn xxh64(data: &[u8]) -> u64 {
    let lane = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let n = data.len();
    let mut i = 0;
    let mut h = if n >= 32 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)];
        while i + 32 <= n {
            for (k, slot) in v.iter_mut().enumerate() {
                *slot = xx_round(*slot, lane(i + 8 * k));
            }
            i += 32;
        }
        let mut h = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for value in v {
            h = xx_merge(h, value);
        }
        h
    } else {
        P5
    };
    h = h.wrapping_add(n as u64);
    while i + 8 <= n {
        h ^= xx_round(0, lane(i));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        i += 8;
    }
    if i + 4 <= n {
        h ^= (u32::from_le_bytes(data[i..i + 4].try_into().unwrap()) as u64).wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        i += 4;
    }
    while i < n {
        h ^= (data[i] as u64).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}

const NULL_LENGTH: u32 = 0xFFFF_FFFF;
const PRIMITIVES: [&str; 10] =
    ["bool", "int32", "uint32", "int64", "uint64", "float", "double", "string", "bytes", "vector2"];

fn float32(value: &Value, out: &mut Vec<u8>) {
    let x = value.as_f64().unwrap() as f32;
    let bits = if x.is_nan() { 0x7FC0_0000 } else if x == 0.0 { 0 } else { x.to_bits() };
    out.extend_from_slice(&bits.to_le_bytes());
}

fn encode_value(structs: &BTreeMap<String, Value>, kind: &str, of: Option<&str>, value: &Value, out: &mut Vec<u8>) {
    match kind {
        "bool" => out.push(value.as_bool().unwrap() as u8),
        "int32" => out.extend_from_slice(&(value.as_i64().unwrap() as i32).to_le_bytes()),
        "uint32" => out.extend_from_slice(&(value.as_u64().unwrap() as u32).to_le_bytes()),
        "int64" => out.extend_from_slice(&value.as_i64().unwrap().to_le_bytes()),
        "uint64" => out.extend_from_slice(&value.as_u64().unwrap().to_le_bytes()),
        "float" => float32(value, out),
        "double" => {
            let x = value.as_f64().unwrap();
            let bits = if x.is_nan() { 0x7FF8_0000_0000_0000 } else if x == 0.0 { 0 } else { x.to_bits() };
            out.extend_from_slice(&bits.to_le_bytes());
        }
        "string" | "bytes" => match value {
            Value::Null => out.extend_from_slice(&NULL_LENGTH.to_le_bytes()),
            Value::String(text) => {
                let raw = if kind == "string" { text.as_bytes().to_vec() } else { from_hex(text) };
                out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                out.extend_from_slice(&raw);
            }
            other => panic!("not a {kind}: {other}"),
        },
        "vector2" => {
            float32(&value[0], out);
            float32(&value[1], out);
        }
        "list" => match value {
            Value::Null => out.extend_from_slice(&NULL_LENGTH.to_le_bytes()),
            Value::Array(items) => {
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                let of = of.unwrap();
                let element = if PRIMITIVES.contains(&of) { of } else { "struct" };
                for item in items {
                    encode_value(structs, element, Some(of), item, out);
                }
            }
            other => panic!("not a list: {other}"),
        },
        "struct" => {
            if value.is_null() {
                out.push(0);
            } else {
                out.push(1);
                encode_struct(structs, of.unwrap(), value, out);
            }
        }
        other => panic!("unknown type {other}"),
    }
}

fn encode_struct(structs: &BTreeMap<String, Value>, name: &str, value: &Value, out: &mut Vec<u8>) {
    for field in structs[name].as_array().unwrap() {
        if field["role"] != "gameplay" {
            continue;
        }
        let name = field["name"].as_str().unwrap();
        encode_value(structs, field["type"].as_str().unwrap(), field["of"].as_str(), &value[name], out);
    }
}

// ------------------------------------------------------------------ desync state machine (§11.4)

const RESYNC_TIMEOUT_MS: i64 = 5000;
const REPEAT_WINDOW_MS: i64 = 30000;

struct Desync {
    policy: String,
    delay: i64,
    authority: i64,
    state: &'static str,
    last_agreed: Option<i64>,
    desynced: Vec<i64>,
    resync_frame: i64,
    resync_started: i64,
    last_resolved: Option<i64>,
}

impl Desync {
    fn new(config: &Value) -> Self {
        Desync {
            policy: config["policy"].as_str().unwrap().to_string(),
            delay: config["input_delay_frames"].as_i64().unwrap(),
            authority: config["authority_seat"].as_i64().unwrap(),
            state: "in_sync",
            last_agreed: None,
            desynced: vec![],
            resync_frame: 0,
            resync_started: 0,
            last_resolved: None,
        }
    }

    fn right_digest(&self, digests: &BTreeMap<i64, String>) -> String {
        if digests.len() >= 3 {
            let mut groups: BTreeMap<&String, usize> = BTreeMap::new();
            for digest in digests.values() {
                *groups.entry(digest).or_default() += 1;
            }
            let mut sizes: Vec<(usize, &String)> = groups.iter().map(|(d, n)| (*n, *d)).collect();
            sizes.sort_by(|a, b| b.0.cmp(&a.0));
            if sizes.len() == 1 || sizes[0].0 > sizes[1].0 {
                return sizes[0].1.clone();
            }
        }
        digests.get(&self.authority).unwrap_or_else(|| digests.values().next().unwrap()).clone()
    }

    fn abort(&mut self, frame: i64, actions: &mut Vec<Value>) {
        actions.push(json!({"type": "report", "phase": "aborted", "frame": frame}));
        actions.push(json!({"type": "abort", "reason": "desync", "frame": self.last_agreed}));
        self.state = "aborted";
    }

    fn confirm(&mut self, frame: i64, at: i64, actions: &mut Vec<Value>) {
        actions.push(json!({"type": "report", "phase": "confirmed", "frame": frame}));
        if self.policy == "log_only" {
            self.state = "confirmed";
        } else if self.policy == "abort" || self.last_resolved.is_some_and(|r| at - r < REPEAT_WINDOW_MS) {
            self.abort(frame, actions);
        } else {
            self.state = "resyncing";
            self.resync_frame = frame + 2 * self.delay;
            self.resync_started = at;
            actions.push(json!({"type": "resync", "frame": self.resync_frame, "authority_seat": self.authority}));
        }
    }

    fn step(&mut self, event: &Value) -> Vec<Value> {
        let mut actions = vec![];
        let at = event["at_ms"].as_i64().unwrap();
        if self.state == "aborted" {
            return actions;
        }
        if self.state == "resyncing" && at - self.resync_started >= RESYNC_TIMEOUT_MS {
            let frame = self.resync_frame;
            self.abort(frame, &mut actions);
            return actions;
        }
        match event["type"].as_str().unwrap() {
            "digests" if self.state != "resyncing" => {
                let frame = event["frame"].as_i64().unwrap();
                let digests: BTreeMap<i64, String> = event["digests"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(seat, d)| (seat.parse().unwrap(), d.as_str().unwrap().to_string()))
                    .collect();
                let first = digests.values().next().unwrap();
                if digests.values().all(|d| d == first) {
                    self.desynced.clear();
                    self.last_agreed = Some(frame);
                    self.state = "in_sync";
                    return actions;
                }
                let right = self.right_digest(&digests);
                self.desynced = digests.iter().filter(|(_, d)| **d != right).map(|(s, _)| *s).collect();
                if self.state == "in_sync" {
                    actions.push(json!({"type": "notice", "frame": frame}));
                    if self.policy == "abort" {
                        self.confirm(frame, at, &mut actions);
                    } else {
                        self.state = "suspected";
                        actions.push(json!({"type": "report", "phase": "suspected", "frame": frame}));
                    }
                } else if self.state == "suspected" {
                    self.confirm(frame, at, &mut actions);
                }
            }
            "resync_loaded" if self.state == "resyncing" => {
                if event["matches"].as_bool().unwrap() {
                    actions.push(json!({"type": "report", "phase": "resolved", "frame": self.resync_frame,
                                        "resync_ms": at - self.resync_started}));
                    self.last_agreed = Some(self.resync_frame);
                    self.last_resolved = Some(at);
                    self.desynced.clear();
                    self.state = "in_sync";
                } else {
                    let frame = self.resync_frame;
                    self.abort(frame, &mut actions);
                }
            }
            _ => {}
        }
        actions
    }
}

// ------------------------------------------------------------------ tests

#[test]
fn sha256_and_xxhash64_reference_values() {
    assert_eq!(to_hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(to_hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(xxh64(b""), 0xEF46DB3751D8E999);
    assert_eq!(xxh64(b"abc"), 0x44BC2CF5AD770999);
}

#[test]
fn canonical_json_vectors() {
    let v = vectors("canonical-json.json");
    for case in v["cases"].as_array().unwrap() {
        assert_eq!(canonical(&case["input"]).unwrap(), case["canonical"].as_str().unwrap());
        assert_eq!(hash_json(&case["input"]), case["sha256"].as_str().unwrap());
    }
    for text in v["rejected"].as_array().unwrap() {
        let text = text.as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert!(canonical(&parsed).is_err(), "accepted {text}");
    }
}

#[test]
fn netconfig_vectors() {
    for case in vectors("netconfig.json")["cases"].as_array().unwrap() {
        assert_eq!(canonical(&case["net"]).unwrap(), case["canonical"].as_str().unwrap());
        assert_eq!(hash_json(&case["net"]), case["hash"].as_str().unwrap());
    }
}

#[test]
fn state_schema_vectors() {
    let v = vectors("state-schema.json");
    for ext in v["extensions"].as_array().unwrap() {
        assert_eq!(canonical(&ext["declaration"]).unwrap(), ext["canonical"].as_str().unwrap());
        assert_eq!(hash_json(&ext["declaration"]), ext["entry"]["hash"].as_str().unwrap());
    }
    for schema in v["schemas"].as_array().unwrap() {
        let input = json!({"base": schema["base"], "extensions": sorted_refs(&schema["extensions"])});
        assert_eq!(hash_json(&input), schema["hash"].as_str().unwrap());
    }
    for item in v["mod_schema_ext"].as_array().unwrap() {
        let refs = sorted_refs(&item["extensions"]);
        let expected = if refs.as_array().unwrap().is_empty() { Value::Null } else { json!(hash_json(&refs)) };
        assert_eq!(expected, item["schema_ext"]);
    }
    for item in v["settings"].as_array().unwrap() {
        assert_eq!(hash_json(&item["settings"]), item["hash"].as_str().unwrap());
    }
}

#[test]
fn dll_set_vectors() {
    for case in vectors("dll-set.json")["cases"].as_array().unwrap() {
        let mut lines: Vec<String> = case["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| format!("{}:{}:{}\n", e["name"].as_str().unwrap(), e["version"].as_str().unwrap(), e["sha256"].as_str().unwrap()))
            .collect();
        lines.sort();
        lines.dedup();
        let expected: Vec<&str> = case["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect();
        assert_eq!(lines, expected);
        assert_eq!(sha256_text(lines.concat().as_bytes()), case["set"].as_str().unwrap());
        assert_eq!(lines.len() as u64, case["count"].as_u64().unwrap());
    }
}

#[test]
fn agreement_vectors() {
    for case in vectors("agreement.json")["cases"].as_array().unwrap() {
        let normalized = normalized(&case["agreement"]);
        assert_eq!(canonical(&normalized).unwrap(), case["canonical"].as_str().unwrap());
        assert_eq!(hash_json(&normalized), case["hash"].as_str().unwrap());
        assert_eq!(agreement_parts(&case["agreement"]), case["parts"]);
    }
}

/// The v1 agreement examples carry the hashes of their own content.
#[test]
fn agreement_examples_carry_real_hashes() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("protocol/examples/v1/server/StartLobby-agreement.json");
    let example: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let agreement = &example["StartLobby"]["agreement"];
    assert_eq!(hash_json(&normalized(agreement)), agreement["hash"].as_str().unwrap());
}

#[test]
fn digest_vectors() {
    let v = vectors("digest.json");
    for case in v["xxhash64"].as_array().unwrap().iter().chain(v["full"].as_array().unwrap()) {
        let input = case.get("input").or(case.get("bytes")).unwrap().as_str().unwrap();
        assert_eq!(format!("{:016x}", xxh64(&from_hex(input))), case["digest"].as_str().unwrap());
    }
    let structs: BTreeMap<String, Value> = v["schema"]["structs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap().to_string(), s["fields"].clone()))
        .collect();
    for case in v["light"].as_array().unwrap() {
        let mut out = vec![];
        encode_struct(&structs, v["schema"]["root"].as_str().unwrap(), &case["state"], &mut out);
        assert_eq!(to_hex(&out), case["encoded"].as_str().unwrap(), "{}", case["name"]);
        assert_eq!(format!("{:016x}", xxh64(&out)), case["digest"].as_str().unwrap(), "{}", case["name"]);
    }
}

#[test]
fn desync_vectors() {
    for scenario in vectors("desync.json")["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let mut machine = Desync::new(&scenario["config"]);
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let actions = machine.step(&step["event"]);
            assert_eq!(Value::Array(actions), step["actions"], "{name}[{index}] actions");
            assert_eq!(machine.state, step["state"].as_str().unwrap(), "{name}[{index}] state");
            assert_eq!(json!(machine.desynced), step["desynced_seats"], "{name}[{index}] seats");
            assert_eq!(json!(machine.last_agreed), step["last_agreed_frame"], "{name}[{index}] last agreed");
        }
    }
}
