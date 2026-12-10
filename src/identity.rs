//! Hyperfold player identities.
//!
//! A Hyperfold client identifies with `hf:NAME#secret`, the secret being 6 lowercase ASCII
//! letters or digits (for instance `hf:LILI#14a67b`). The full id is the rating key; the secret
//! is never shown to anyone else: other players only ever see `NAME`.

pub const HF_PREFIX: &str = "hf:";
pub const HF_SECRET_LEN: usize = 6;

/// `(NAME, secret)` of a valid `hf:` player id.
pub fn parse_hf_id(player_id: &str) -> Option<(&str, &str)> {
    let rest = player_id.strip_prefix(HF_PREFIX)?;
    let (name, secret) = rest.rsplit_once('#')?;

    let is_valid_secret = secret.len() == HF_SECRET_LEN
        && secret
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());

    if name.trim().is_empty() || !is_valid_secret {
        return None;
    }

    Some((name, secret))
}

/// The ids the server accepts in `Identify`.
pub fn is_valid_player_id(player_id: &str) -> bool {
    if player_id.len() > 64 {
        return false;
    }

    player_id.starts_with("steam:")
        || player_id.starts_with("local:")
        || parse_hf_id(player_id).is_some()
}

/// A name as other players may see it: every `#` followed by exactly 6 ASCII letters or digits
/// (the shape of a Hyperfold secret) is removed, so a client sending `LILI#14a67b` as its lobby
/// name is shown as `LILI`.
pub fn public_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '#' {
            let run = chars[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric())
                .count();

            if run == HF_SECRET_LEN {
                i += 1 + run;
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

/// A short non-secret tag telling apart two players with the same name on the leaderboard:
/// 2 hex chars of the FNV-1a 32-bit hash of the rating key (stable across restarts and builds).
pub fn public_tag(player_id: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;

    for byte in player_id.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }

    format!("{:02x}", hash >> 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hf_ids_need_a_name_and_a_six_char_lowercase_secret() {
        assert_eq!(parse_hf_id("hf:LILI#14a67b"), Some(("LILI", "14a67b")));
        assert_eq!(parse_hf_id("hf:A#B#14a67b"), Some(("A#B", "14a67b")));
        assert_eq!(parse_hf_id("hf:LILI#14A67B"), None);
        assert_eq!(parse_hf_id("hf:LILI#14a67"), None);
        assert_eq!(parse_hf_id("hf:#14a67b"), None);
        assert_eq!(parse_hf_id("hf:LILI"), None);
        assert!(is_valid_player_id("steam:123"));
        assert!(is_valid_player_id("local:abc"));
        assert!(is_valid_player_id("hf:LILI#14a67b"));
        assert!(!is_valid_player_id("other:LILI#14a67b"));
    }

    #[test]
    fn public_name_drops_secrets_only() {
        assert_eq!(public_name("LILI#14a67b"), "LILI");
        assert_eq!(public_name("LILI#14a67b 2"), "LILI 2");
        assert_eq!(public_name("A#1"), "A#1");
        assert_eq!(public_name("A#1234567"), "A#1234567");
        assert_eq!(public_name("BOT"), "BOT");
    }

    #[test]
    fn public_tag_is_stable_and_short() {
        assert_eq!(public_tag("hf:LILI#14a67b"), public_tag("hf:LILI#14a67b"));
        assert_eq!(public_tag("hf:LILI#14a67b").len(), 2);
    }
}
