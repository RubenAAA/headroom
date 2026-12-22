use super::*;

// ── drop_unsigned_reasoning_blocks ───────────────────────────
//
// The counterpart to `sse::stream_finisher`. These pin the two things that
// make it safe to run on every Anthropic turn: it is inert unless a stream
// actually died mid-thinking, and when it does fire it does not move the
// prompt-cache boundary.

fn body_with(messages: serde_json::Value) -> bytes::Bytes {
    bytes::Bytes::from(
        serde_json::to_vec(&serde_json::json!({"model": "claude", "messages": messages})).unwrap(),
    )
}

fn messages_of(body: &bytes::Bytes) -> serde_json::Value {
    serde_json::from_slice::<serde_json::Value>(body).unwrap()["messages"].clone()
}

#[test]
fn unsigned_reasoning_drop_is_inert_without_an_unsigned_block() {
    // No reasoning at all: not even parsed, and byte-identical out.
    let plain = body_with(serde_json::json!([{"role": "user", "content": "hi"}]));
    assert_eq!(drop_unsigned_reasoning_blocks(plain.clone(), "r"), plain);

    // A signed block is a real one and must survive untouched.
    let signed = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "t", "signature": "sig"},
            {"type": "text", "text": "answer"},
        ],
    }]));
    assert_eq!(drop_unsigned_reasoning_blocks(signed.clone(), "r"), signed);

    // `redacted_thinking` carries `data`, never a signature.
    let redacted = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "text", "text": "answer"},
        ],
    }]));
    assert_eq!(
        drop_unsigned_reasoning_blocks(redacted.clone(), "r"),
        redacted
    );
}

#[test]
fn unsigned_reasoning_is_dropped_and_the_turn_stays_sendable() {
    // The shape `stream_finisher` leaves behind: thinking cut off before
    // its signature, then the truncation marker as text.
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "half a thought"},
            {"type": "text", "text": "[truncated: ...]"},
        ],
    }]));
    let out = drop_unsigned_reasoning_blocks(body, "r");
    let content = &messages_of(&out)[0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 1);
    assert_eq!(content[0]["type"], "text");
}

#[test]
fn a_cache_breakpoint_on_a_dropped_block_moves_rather_than_vanishes() {
    // The marker sits on the doomed block. Losing it would shift the cached
    // prefix boundary and cost a re-cache on every later turn.
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {
                "type": "thinking",
                "thinking": "half",
                "cache_control": {"type": "ephemeral"},
            },
            {"type": "text", "text": "tail"},
        ],
    }]));
    let out = drop_unsigned_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    assert_eq!(content.as_array().unwrap().len(), 1);
    assert_eq!(
        content[0]["cache_control"],
        serde_json::json!({"type": "ephemeral"}),
        "the breakpoint should have carried to the surviving block"
    );
}

#[test]
fn a_breakpoint_carries_backwards_when_the_dropped_block_was_last() {
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "text", "text": "lead"},
            {
                "type": "thinking",
                "thinking": "half",
                "cache_control": {"type": "ephemeral"},
            },
        ],
    }]));
    let out = drop_unsigned_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    assert_eq!(content.as_array().unwrap().len(), 1);
    assert_eq!(
        content[0]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
}

#[test]
fn a_breakpoint_is_never_doubled_onto_a_block_that_has_one() {
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {
                "type": "thinking",
                "thinking": "half",
                "cache_control": {"type": "ephemeral"},
            },
            {
                "type": "text",
                "text": "tail",
                "cache_control": {"type": "ephemeral", "ttl": "1h"},
            },
        ],
    }]));
    let out = drop_unsigned_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    assert_eq!(
        content[0]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h"}),
        "the block's own marker wins; breakpoints are a budget of four"
    );
}

#[test]
fn a_message_is_left_alone_when_dropping_would_empty_it() {
    // Upstream refuses empty content as firmly as it refuses the unsigned
    // block, so there is nothing to gain by trading one for the other.
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [{"type": "thinking", "thinking": "half"}],
    }]));
    assert_eq!(drop_unsigned_reasoning_blocks(body.clone(), "r"), body);
}

#[test]
fn dropping_is_idempotent_so_the_prefix_holds_across_turns() {
    // The property the cache depends on: once a truncated turn is in the
    // history, every later turn carries it, and each must produce the same
    // bytes upstream or the prefix moves under the cache every turn.
    let body = body_with(serde_json::json!([
        {"role": "user", "content": "q"},
        {
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "half"},
                {"type": "text", "text": "[truncated: ...]"},
            ],
        },
        {"role": "user", "content": "carry on"},
    ]));
    let once = drop_unsigned_reasoning_blocks(body, "r");
    let twice = drop_unsigned_reasoning_blocks(once.clone(), "r");
    assert_eq!(once, twice, "a second pass must change nothing");
}

#[test]
fn the_tampering_guard_does_not_see_an_unsigned_drop_as_a_rewrite() {
    // `restore_client_reasoning_blocks` reverts the whole message array
    // when the outbound signed blocks stop matching the client's. If it
    // counted unsigned ones it would revert this drop every turn — and
    // with it every byte of compression on that turn.
    let client: Vec<serde_json::Value> = serde_json::from_value(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "real", "signature": "sig"},
            {"type": "thinking", "thinking": "half"},
            {"type": "text", "text": "tail"},
        ],
    }]))
    .unwrap();
    let dropped =
        drop_unsigned_reasoning_blocks(body_with(serde_json::Value::Array(client.clone())), "r");
    let forwarded: Vec<serde_json::Value> = serde_json::from_value(messages_of(&dropped)).unwrap();
    assert_eq!(
        signed_reasoning_blocks(&client),
        signed_reasoning_blocks(&forwarded),
        "dropping an unsigned block must leave the signed set identical"
    );
}

#[test]
fn a_signed_block_beside_an_unsigned_one_survives_verbatim() {
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "real", "signature": "sig"},
            {"type": "thinking", "thinking": "half"},
            {"type": "text", "text": "tail"},
        ],
    }]));
    let out = drop_unsigned_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(content[0]["signature"], "sig");
    assert_eq!(content[0]["thinking"], "real");
}

// ── drop_headroom_signed_reasoning_blocks ────────────────────
//
// The cost-aware router can send one turn to a routed model and the next
// back to Anthropic. The routed reply carries a signature only this proxy
// can read, and Anthropic refuses any signature it did not issue, so the
// envelope has to come off before the turn goes back.

/// A signature in the shape the routed stream actually writes, so the
/// test moves if the envelope format does.
fn our_signature() -> String {
    crate::handlers::reasoning_signature::encode_reasoning_signature(
        &crate::handlers::reasoning_signature::ReasoningReplay {
            id: "rs_1".to_string(),
            encrypted_content: "blob".to_string(),
        },
    )
    .expect("a well-formed replay encodes")
}

#[test]
fn only_our_own_envelope_comes_off_the_anthropic_bound_turn() {
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "native", "signature": "ErUBCkYIBRgCKkDzS1nT"},
            {"type": "thinking", "thinking": "routed", "signature": our_signature()},
            {"type": "text", "text": "answer"},
        ],
    }]));
    let out = drop_headroom_signed_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    let blocks = content.as_array().unwrap();
    assert_eq!(blocks.len(), 2, "exactly one block should have gone");
    assert_eq!(blocks[0]["thinking"], "native");
    assert_eq!(blocks[0]["signature"], "ErUBCkYIBRgCKkDzS1nT");
    assert_eq!(blocks[1]["text"], "answer");
}

#[test]
fn a_turn_that_never_met_a_routed_model_is_byte_identical() {
    // The prefix gate: no envelope, no parse, no re-serialize. A body
    // that came back changed would move the cached prefix for every
    // conversation on the proxy, which is most of them.
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "native", "signature": "ErUBCkYIBRgCKkDzS1nT"},
            {"type": "text", "text": "answer"},
        ],
    }]));
    assert_eq!(
        drop_headroom_signed_reasoning_blocks(body.clone(), "r"),
        body
    );
}

#[test]
fn our_envelope_is_left_alone_when_dropping_would_empty_the_message() {
    // Same trade the unsigned stage refuses: an empty content array is
    // rejected just as firmly as the foreign signature.
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [{"type": "thinking", "thinking": "routed", "signature": our_signature()}],
    }]));
    assert_eq!(
        drop_headroom_signed_reasoning_blocks(body.clone(), "r"),
        body
    );
}

#[test]
fn dropping_our_envelope_carries_its_cache_breakpoint_forward() {
    let body = body_with(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "routed", "signature": our_signature(),
             "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "answer"},
        ],
    }]));
    let out = drop_headroom_signed_reasoning_blocks(body, "r");
    let content = messages_of(&out)[0]["content"].clone();
    assert_eq!(content.as_array().unwrap().len(), 1);
    assert_eq!(
        content[0]["cache_control"]["type"], "ephemeral",
        "the breakpoint must ride to the surviving block, not vanish"
    );
}

#[test]
fn the_tampering_guard_does_not_see_our_envelope_as_a_rewrite() {
    // `restore_client_reasoning_blocks` reverts the whole message array
    // when the outbound signed set stops matching the client's. Counting
    // our own envelope there would put the refused block straight back.
    let client: Vec<serde_json::Value> = serde_json::from_value(serde_json::json!([{
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "native", "signature": "ErUBCkYIBRgCKkDzS1nT"},
            {"type": "thinking", "thinking": "routed", "signature": our_signature()},
            {"type": "text", "text": "tail"},
        ],
    }]))
    .unwrap();
    let dropped = drop_headroom_signed_reasoning_blocks(
        body_with(serde_json::Value::Array(client.clone())),
        "r",
    );
    let forwarded: Vec<serde_json::Value> = serde_json::from_value(messages_of(&dropped)).unwrap();
    assert_eq!(
        signed_reasoning_blocks(&client),
        signed_reasoning_blocks(&forwarded),
        "dropping our own envelope must leave the provider-signed set identical"
    );
}

#[test]
fn apply_prefix_replay_pipes_inbound_tail_evidence_to_usage_observer() {
    use crate::cache_stabilization::prefix_replay::SessionReplayStore;
    use crate::cache_stabilization::usage_observer::{RecacheEventKind, UsageObserver};

    let store = SessionReplayStore::new(2);
    let observer = UsageObserver::new();
    let session_key = "tail-evidence-session";
    let prior = vec![
        serde_json::json!({"role":"user","content":"open"}),
        serde_json::json!({"role":"assistant","content":"answer"}),
        serde_json::json!({"role":"user","content":"old tail"}),
    ];

    observer.begin_request("tail-1", "tail-conversation".into(), None, None, None);
    let prior_body = bytes::Bytes::from(
        serde_json::to_vec(&serde_json::json!({"messages": prior.clone()})).unwrap(),
    );
    apply_prefix_replay(
        &store,
        session_key,
        "tail-1",
        prior.clone(),
        prior_body,
        Some(&observer),
        1,
        2,
        false,
    );
    store.complete("tail-1", 0, 50_000);
    observer.complete("tail-1", 200, 0, 50_000, None);

    let mut current = prior;
    current[2] = serde_json::json!({"role":"user","content":"replacement tail"});
    observer.begin_request("tail-2", "tail-conversation".into(), None, None, None);
    let current_body = bytes::Bytes::from(
        serde_json::to_vec(&serde_json::json!({"messages": current.clone()})).unwrap(),
    );
    apply_prefix_replay(
        &store,
        session_key,
        "tail-2",
        current,
        current_body,
        Some(&observer),
        2,
        2,
        false,
    );
    let class = observer.complete("tail-2", 200, 0, 50_000, None);

    assert_eq!(class, None, "a branch cache build is not a cache miss");
    let snapshot = observer.snapshot();
    assert_eq!(snapshot.recache_wasted_tokens_total, 0);
    let event = snapshot.last_event.expect("branch cache build recorded");
    assert_eq!(event.event_kind, RecacheEventKind::Branch);
    assert_eq!(
        event.attribution_reason.as_deref(),
        Some("inbound_tail_replaced")
    );
    assert_eq!(event.origin.as_deref(), Some("inbound"));
    assert_eq!(event.scope.as_deref(), Some("final_message"));
}

#[test]
fn url_build_refuses_to_escape_base_path() {
    // `url::Url::set_path` would resolve this to `/tenant-b/v1/messages`.
    let base: url::Url = "http://gw/tenant-a".parse().unwrap();
    let uri: Uri = "/../tenant-b/v1/messages".parse().unwrap();
    let err = build_upstream_url(&base, &uri).unwrap_err();
    assert!(matches!(err, ProxyError::InvalidPath(_)), "{err:?}");
    assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
}
