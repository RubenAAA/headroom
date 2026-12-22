//! HTTP surface for the observer.
//!
//! `GET /debug/observer-notes` is mounted under the loopback-only `/debug`
//! group, because notes quote the conversation. The statusline polls it so a
//! finding is visible to the person as well as to the agent. Nothing here is
//! on the request path.

use axum::extract::State;
use axum::response::Json;
use serde_json::{Value, json};

use crate::proxy::AppState;

/// Notes from the most recent sessions, bounded by
/// [`crate::observer::ObserverRuntime::notes_snapshot`].
pub async fn handle_notes(State(state): State<AppState>) -> Json<Value> {
    match state.observer.as_ref() {
        Some(observer) => Json(observer.notes_snapshot()),
        None => Json(json!({"enabled": false, "sessions": []})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_observer_answers_empty() {
        let state = crate::test_support::test_state(|_| {});
        let Json(body) = handle_notes(State(state)).await;
        assert_eq!(body["enabled"], false);
        assert_eq!(body["sessions"], json!([]));
    }
}
