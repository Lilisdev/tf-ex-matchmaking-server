pub mod matchmaking;
pub mod relay;
pub mod signaling;

use std::{collections::HashMap, sync::OnceLock};

use axum::{
    http::{header::ORIGIN, HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tracing::info;

use crate::{extensions::clients::ClientsExts, state::AppState};

/// Browser origins let in despite the browser block, from `ALLOWED_ORIGINS`
/// (comma separated, exact match such as `https://hyperfold.lilis.dev`). Unset or
/// empty: every browser is refused, as before.
fn allowed_origins() -> &'static [String] {
    static ALLOWED: OnceLock<Vec<String>> = OnceLock::new();

    ALLOWED.get_or_init(|| parse_origins(&std::env::var("ALLOWED_ORIGINS").unwrap_or_default()))
}

fn parse_origins(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|origin| origin.trim().trim_end_matches('/').to_string())
        .filter(|origin| !origin.is_empty())
        .collect()
}

fn is_allowed(origin: &HeaderValue, allowed: &[String]) -> bool {
    origin
        .to_str()
        .is_ok_and(|origin| allowed.iter().any(|allowed| allowed == origin))
}

pub async fn refuse_browsers<B>(request: Request<B>, next: Next<B>) -> Response {
    if let Some(origin) = request
        .headers()
        .get(ORIGIN)
        .filter(|origin| !is_allowed(origin, allowed_origins()))
    {
        info!(
            "Refusing browser connection to {} from origin {:?}",
            request.uri().path(),
            origin
        );
        return StatusCode::FORBIDDEN.into_response();
    }

    next.run(request).await
}

pub async fn is_room_peer_known(
    state: &AppState,
    room_id: &str,
    params: &HashMap<String, String>,
) -> bool {
    let Some(peer) = params
        .get("peer")
        .and_then(|peer| uuid::Uuid::parse_str(peer).ok())
    else {
        return false;
    };

    state
        .clients
        .get_client_by_room_peer(room_id.to_string(), peer.to_string())
        .await
        .is_some()
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::OnceLock};

    use super::*;
    use crate::state::{lobby::LobbyKind, test_support::*};

    #[test]
    fn allowed_origins_are_exact_and_trimmed() {
        let allowed = parse_origins(" https://hyperfold.lilis.dev/ ,, https://other.example ");

        assert_eq!(
            allowed,
            vec!["https://hyperfold.lilis.dev", "https://other.example"]
        );
        assert!(is_allowed(
            &HeaderValue::from_static("https://hyperfold.lilis.dev"),
            &allowed
        ));
        assert!(!is_allowed(
            &HeaderValue::from_static("https://evil.hyperfold.lilis.dev"),
            &allowed
        ));
        assert!(!is_allowed(
            &HeaderValue::from_static("https://hyperfold.lilis.dev"),
            &parse_origins("")
        ));
    }

    fn peer_params(peer: &str) -> HashMap<String, String> {
        HashMap::from([("peer".to_string(), peer.to_string())])
    }

    #[tokio::test]
    async fn only_a_member_peer_of_the_room_is_known() {
        let host = test_addr(1);
        let state = state_with_clients(&[host]).await;

        state
            .add_lobby(&mut lobby_payload(LobbyKind::Standard, "room-1"), host, 1)
            .await
            .unwrap();

        let peer = state
            .clients
            .get_client(host)
            .await
            .unwrap()
            .peer_id("room-1".to_string())
            .unwrap();

        assert!(is_room_peer_known(&state, "room-1", &peer_params(&peer)).await);
        assert!(!is_room_peer_known(&state, "room-2", &peer_params(&peer)).await);
        assert!(
            !is_room_peer_known(
                &state,
                "room-1",
                &peer_params(&uuid::Uuid::new_v4().to_string())
            )
            .await
        );
        assert!(!is_room_peer_known(&state, "room-1", &HashMap::new()).await);
    }
}
