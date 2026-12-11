//! Conformance test over the shared TF.Net protocol examples (`protocol/examples`, the same
//! folder as in the TF.EX fork): TF.EX's wire format only (v0); `protocol/proposals` is not read.
//! Every example listed in `manifest.json` goes through the
//! server's own serde types:
//! - client examples deserialize into `ClientMsg` from the frame's bytes, as the server reads
//!   them (`serde_json::from_slice`; `from_value` would refuse TF.EX's `[]` for a message without
//!   fields), or must not, for messages this server does not know (logged and ignored,
//!   `ws_handler/matchmaking.rs`);
//! - server examples deserialize into `ServerMsg` and serialize back to the same JSON;
//! - signaling, relay events and relay UDP datagrams go through matchbox_protocol, `ConnectionEvent`
//!   and `relay::wire`.
//! A `ClientMsg`/`ServerMsg` variant without an example fails the test.

use std::{collections::BTreeSet, fs, path::PathBuf};

use matchbox_protocol::{JsonPeerEvent, JsonPeerRequest};
use serde_json::Value;

use crate::{
    msg::{ClientMsg, ServerMsg},
    relay::{
        wire::{self, Upstream},
        ConnectionEvent,
    },
};

fn protocol_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("protocol/examples")
}

fn manifest() -> Vec<Value> {
    let text = fs::read_to_string(protocol_dir().join("manifest.json")).expect("manifest.json");
    let manifest: Value = serde_json::from_str(&text).unwrap();
    manifest["examples"].as_array().unwrap().clone()
}

fn example(entry: &Value) -> (String, String, Value) {
    let file = entry["file"].as_str().unwrap().to_string();
    let text = fs::read_to_string(protocol_dir().join(&file)).expect(&file);
    let value: Value = serde_json::from_str(&text).expect(&file);
    (file, entry["rust"].as_str().unwrap_or("").to_string(), value)
}

fn tag(value: &Value) -> String {
    match value {
        Value::Object(map) if map.len() == 1 => map.keys().next().unwrap().clone(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

/// The variant names serde lists for an unknown tag (`unknown variant ..., expected one of ...`).
fn variants<T: serde::de::DeserializeOwned + std::fmt::Debug>() -> BTreeSet<String> {
    let error = serde_json::from_str::<T>(r#"{"__no_such_message__": {}}"#).unwrap_err().to_string();
    let listed = error.split("expected one of").nth(1).expect(&error);
    listed
        .split(',')
        .map(|name| name.trim().trim_matches('`').split('`').next().unwrap().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn client_examples_deserialize_into_client_msg() {
    let mut covered = BTreeSet::new();

    for entry in manifest() {
        let (file, rust, value) = example(&entry);
        // As the server reads a frame: axum-typed-websockets' JsonCodec, serde_json::from_slice.
        let frame = serde_json::to_vec(&value).unwrap();
        let parsed = serde_json::from_slice::<ClientMsg>(&frame);

        match rust.as_str() {
            "client" => {
                parsed.unwrap_or_else(|err| panic!("{file}: not a ClientMsg: {err}"));
                covered.insert(tag(&value));
            }
            "client-unknown" => assert!(
                parsed.is_err(),
                "{file}: listed as unknown to this server but parses as a ClientMsg"
            ),
            _ => {}
        }
    }

    let missing: Vec<_> = variants::<ClientMsg>().difference(&covered).cloned().collect();
    assert!(missing.is_empty(), "ClientMsg variants without an example: {missing:?}");
}

#[test]
fn server_examples_round_trip_through_server_msg() {
    let mut covered = BTreeSet::new();

    for entry in manifest() {
        let (file, rust, value) = example(&entry);

        match rust.as_str() {
            "server" => {
                let msg: ServerMsg = serde_json::from_value(value.clone())
                    .unwrap_or_else(|err| panic!("{file}: not a ServerMsg: {err}"));
                assert_eq!(msg.kind(), tag(&value), "{file}");
                let back = serde_json::to_value(&msg).unwrap();
                assert_eq!(back, value, "{file}: the server would send another JSON");
                covered.insert(tag(&value));
            }
            "server-ignores-fields" => {
                let msg: ServerMsg = serde_json::from_value(value.clone())
                    .unwrap_or_else(|err| panic!("{file}: added fields must not break ServerMsg: {err}"));
                assert_eq!(msg.kind(), tag(&value), "{file}");
            }
            "none" if entry["direction"] == "server" => assert!(
                serde_json::from_value::<ServerMsg>(value).is_err(),
                "{file}: listed as not sent by this server but is a ServerMsg"
            ),
            _ => {}
        }
    }

    let missing: Vec<_> = variants::<ServerMsg>().difference(&covered).cloned().collect();
    assert!(missing.is_empty(), "ServerMsg variants without an example: {missing:?}");
}

#[test]
fn signaling_examples_go_through_matchbox_protocol() {
    for entry in manifest() {
        let (file, rust, value) = example(&entry);
        let text = value.to_string();

        match rust.as_str() {
            "signaling-request" => {
                let request: JsonPeerRequest =
                    text.parse().unwrap_or_else(|err| panic!("{file}: {err:?}"));
                assert_eq!(serde_json::to_value(&request).unwrap(), value, "{file}");
            }
            "signaling-event" => {
                let event: JsonPeerEvent =
                    text.parse().unwrap_or_else(|err| panic!("{file}: {err:?}"));
                assert_eq!(serde_json::to_value(&event).unwrap(), value, "{file}");
            }
            _ => {}
        }
    }
}

#[test]
fn relay_examples_match_connection_events_and_the_wire_format() {
    for entry in manifest() {
        let (file, rust, value) = example(&entry);

        match rust.as_str() {
            "relay-event" => {
                let event: ConnectionEvent = serde_json::from_value(value.clone())
                    .unwrap_or_else(|err| panic!("{file}: {err}"));
                assert_eq!(serde_json::to_value(&event).unwrap(), value, "{file}");
            }
            "relay-udp" => {
                let datagram = &value["UdpDatagram"];
                let bytes = hex(datagram["hex"].as_str().unwrap());

                match datagram["kind"].as_str().unwrap() {
                    "hello" => assert_eq!(
                        wire::parse_upstream(&bytes),
                        Some(Upstream::Hello { token: datagram["token"].as_u64().unwrap() }),
                        "{file}"
                    ),
                    "game-upstream" => {
                        let payload = hex(datagram["payload_hex"].as_str().unwrap());
                        assert_eq!(
                            wire::parse_upstream(&bytes),
                            Some(Upstream::Data {
                                token: datagram["token"].as_u64().unwrap(),
                                dst: datagram["dst"].as_u64().unwrap() as u8,
                                payload: &payload,
                            }),
                            "{file}"
                        );
                    }
                    "game-downstream" => {
                        let mut out = Vec::new();
                        let payload = hex(datagram["payload_hex"].as_str().unwrap());
                        wire::write_downstream(&mut out, datagram["src"].as_u64().unwrap() as u8, &payload);
                        assert_eq!(out, bytes, "{file}");
                    }
                    other => panic!("{file}: unknown datagram kind {other}"),
                }
            }
            _ => {}
        }
    }
}

#[test]
fn every_example_file_is_in_the_manifest() {
    let listed: BTreeSet<String> = manifest()
        .iter()
        .map(|entry| entry["file"].as_str().unwrap().to_string())
        .collect();

    fn walk(dir: &PathBuf, root: &PathBuf, found: &mut BTreeSet<String>) {
        for item in fs::read_dir(dir).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                walk(&path, root, found);
            } else if path.extension().is_some_and(|e| e == "json") && !path.ends_with("manifest.json") {
                found.insert(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }

    let mut found = BTreeSet::new();
    walk(&protocol_dir(), &protocol_dir(), &mut found);
    assert_eq!(found, listed);
}
