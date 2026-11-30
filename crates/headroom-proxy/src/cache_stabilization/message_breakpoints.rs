//! Put Claude Code's message breakpoint on the last content block.
//!
//! The client spends three of Anthropic's four `cache_control` markers: two on
//! the `system` array and exactly one on the messages. That one is already on
//! the final content block on 97% of captured requests. On the rest it sits
//! short of the tail, and everything after it is written fresh every turn.
//!
//! Moving it forward is measured at -0.9% of the bill under API weights and
//! -3.5% under subscription weights on a 7,839-turn capture, and at exactly
//! zero on a 1,009-turn capture where the client had already placed it at the
//! tail on 384 of 389 requests. It is a no-op whenever the marker is where it
//! should be, so the cost on traffic that does not need it is nothing.
//!
//! # The fourth breakpoint is not worth spending
//!
//! The obvious other move is to add a second message marker some way back
//! through history, since the client leaves one of the four unused. Swept at
//! seven fractions from 2% to 50% across both corpora, it changed the bill by
//! nothing at all — the arms came out byte-identical to the untouched proxy.
//!
//! Each turn's tail breakpoint becomes the next turn's read point, so on a
//! conversation that only grows, an earlier marker never holds the longest
//! live prefix and never gets read. It would pay only when the history below
//! the tail is edited, and that is rare enough here not to register. The
//! measurement that first suggested otherwise had a TTL change folded into the
//! same arm; separating the two left the breakpoint contributing zero and the
//! tail move carrying all of it.
use headroom_core::cache_control::nested_marker_holders;
use serde_json::Value;

/// Move the message breakpoint to the last content block. Returns whether the
/// body changed.
///
/// Does nothing unless the client placed exactly one block-level marker on
/// `messages`, counting one nested in a `tool_result`'s list content. Zero
/// means it is not caching the messages at all and one marker of ours would
/// not change that; two or more is a placement this was never measured
/// against, and guessing at it risks the prefix for no known gain.
pub fn push_marker_to_tail(body: &mut Value) -> bool {
    push_to_tail(body, false)
}

/// Move the newest message breakpoint to the last content block, however many
/// there are. Returns whether the body changed.
///
/// For continuation rounds the proxy builds itself. The request already went
/// out once with its markers where the tail placement put them, so the
/// caution in [`push_marker_to_tail`] about unmeasured client placements does
/// not apply: with `--cache-tail-breakpoints 2` the body carries two, and
/// leaving both behind the appended turn means every round re-pays the whole
/// continuation uncached. Only the newest marker moves; the older one keeps
/// naming the prefix the provider already holds.
pub fn push_newest_marker_to_tail(body: &mut Value) -> bool {
    push_to_tail(body, true)
}

fn push_to_tail(body: &mut Value, allow_many: bool) -> bool {
    // Message content that is still a bare string has no block to carry a
    // marker. Converting it would rewrite the message and cost the prefix at
    // the exact point of the edit, so those messages are passed over instead.
    let mut positions: Vec<(usize, usize)> = Vec::new();
    // Oldest first: the position of the block, and the sub-block when the
    // marker sits nested in a `tool_result`'s list content.
    let mut marked: Vec<(usize, Option<usize>)> = Vec::new();
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    for (m, message) in messages.iter().enumerate() {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (b, block) in blocks.iter().enumerate() {
            if !block.is_object() {
                continue;
            }
            marked.extend(marker_slots(block).map(|sub| (positions.len(), sub)));
            positions.push((m, b));
        }
    }
    let Some(&(newest, sub)) = marked.last() else {
        return false;
    };
    if (marked.len() != 1 && !allow_many) || newest + 1 == positions.len() {
        return false;
    }

    let (fm, fb) = positions[newest];
    let holder = &mut body["messages"][fm]["content"][fb];
    let holder = match sub {
        Some(s) => &mut holder["content"][s],
        None => holder,
    };
    let marker = holder
        .as_object_mut()
        .expect("marked position is an object")
        .remove("cache_control")
        .expect("marked position carried a marker");
    let (tm, tb) = positions[positions.len() - 1];
    body["messages"][tm]["content"][tb]
        .as_object_mut()
        .expect("collected positions are objects")
        .insert("cache_control".to_string(), marker);
    true
}

/// Where `block` carries markers, in prompt order: `Some(i)` for one on
/// sub-block `i` of a `tool_result`'s list content, then `None` for one on the
/// block itself, which covers everything the sub-blocks do.
fn marker_slots(block: &Value) -> impl Iterator<Item = Option<usize>> + '_ {
    let nested = nested_marker_holders(block)
        .iter()
        .enumerate()
        .filter(|(_, sub)| sub.get("cache_control").is_some())
        .map(|(i, _)| Some(i));
    nested.chain(block.get("cache_control").map(|_| None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `n` single-block messages with the marker on block `at`.
    fn body_marked_at(n: usize, at: usize) -> Value {
        let mut messages = Vec::new();
        for i in 0..n {
            let mut block = json!({"type": "text", "text": format!("m{i}")});
            if i == at {
                block["cache_control"] = json!({"type": "ephemeral"});
            }
            messages.push(json!({"role": "user", "content": [block]}));
        }
        json!({ "messages": messages })
    }

    fn marked_indices(body: &Value) -> Vec<usize> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, m)| m["content"][0].get("cache_control").is_some())
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn a_marker_short_of_the_tail_moves_to_it() {
        let mut body = body_marked_at(20, 14);
        assert!(push_marker_to_tail(&mut body));
        assert_eq!(marked_indices(&body), vec![19]);
    }

    /// A CCR chain appends behind the marker every round. Called per round it
    /// keeps up, and the count stays at one however many rounds run — which is
    /// what keeps this inside Anthropic's cap of four markers.
    #[test]
    fn the_marker_follows_the_tail_across_continuation_rounds() {
        let mut body = body_marked_at(4, 3);
        for round in 0..5 {
            let items = body["messages"].as_array_mut().unwrap();
            items.push(json!({"role": "assistant", "content": [
                {"type": "text", "text": format!("turn{round}")}]}));
            items.push(json!({"role": "user", "content": [
                {"type": "text", "text": format!("result{round}")}]}));
            assert!(
                push_marker_to_tail(&mut body),
                "round {round} had work to do"
            );
            let last = body["messages"].as_array().unwrap().len() - 1;
            assert_eq!(marked_indices(&body), vec![last]);
        }
    }

    /// Two tail slots on a continuation: the newer marker follows the tail
    /// round after round, the older one never moves.
    #[test]
    fn with_two_markers_only_the_newest_follows_the_continuation_tail() {
        let mut body = body_marked_at(4, 3);
        body["messages"][1]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        assert!(
            !push_marker_to_tail(&mut body),
            "the client path leaves two alone"
        );
        for round in 0..3 {
            let items = body["messages"].as_array_mut().unwrap();
            items.push(json!({"role": "assistant", "content": [
                {"type": "text", "text": format!("turn{round}")}]}));
            items.push(json!({"role": "user", "content": [
                {"type": "text", "text": format!("result{round}")}]}));
            assert!(
                push_newest_marker_to_tail(&mut body),
                "round {round} had work to do"
            );
            let last = body["messages"].as_array().unwrap().len() - 1;
            assert_eq!(marked_indices(&body), vec![1, last]);
        }
        assert!(!push_newest_marker_to_tail(&mut body));
    }

    /// The common case, and the reason this is cheap: 97% of captured requests
    /// already have the marker where it belongs.
    #[test]
    fn a_marker_already_at_the_tail_is_left_alone() {
        let mut body = body_marked_at(20, 19);
        let before = body.clone();
        assert!(!push_marker_to_tail(&mut body));
        assert_eq!(body, before);
    }

    /// The count must not change. Two markers on the messages plus the two the
    /// client puts on `system` is the limit, and the API refuses a fifth
    /// rather than dropping one.
    #[test]
    fn the_marker_count_never_changes() {
        let mut body = body_marked_at(20, 14);
        push_marker_to_tail(&mut body);
        assert_eq!(marked_indices(&body).len(), 1);
    }

    /// Zero markers and two markers are both placements this was never
    /// measured against.
    #[test]
    fn placements_this_was_not_measured_against_are_left_alone() {
        let mut none = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "a"}]},
            {"role": "user", "content": [{"type": "text", "text": "b"}]},
        ]});
        let before = none.clone();
        assert!(!push_marker_to_tail(&mut none));
        assert_eq!(none, before);

        let mut two = body_marked_at(20, 14);
        two["messages"][0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        let before = two.clone();
        assert!(!push_marker_to_tail(&mut two));
        assert_eq!(two, before);
    }

    /// String content carries no block, so it cannot take the marker and must
    /// not be rewritten into one. Here the last message is a bare string, so
    /// the marker stops at the last real block before it.
    #[test]
    fn string_content_is_passed_over_not_converted() {
        let mut body = body_marked_at(20, 14);
        body["messages"][19]["content"] = json!("a bare string");
        assert!(push_marker_to_tail(&mut body));
        assert!(body["messages"][19]["content"].is_string());
        assert_eq!(marked_indices(&body), vec![18]);
    }

    /// The marker is moved, not rewritten, so the TTL the client asked for
    /// rides along and this stage never becomes a TTL change in disguise.
    #[test]
    fn the_markers_own_ttl_survives_the_move() {
        let mut body = body_marked_at(20, 14);
        body["messages"][14]["content"][0]["cache_control"] =
            json!({"type": "ephemeral", "ttl": "1h"});
        assert!(push_marker_to_tail(&mut body));
        assert_eq!(
            body["messages"][19]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    /// A body with the client's marker on message `top`, a `tool_result` at
    /// message 2 whose list content carries a nested marker, and a plain
    /// text tail at message 3.
    fn body_with_nested_marker(top: Option<usize>) -> Value {
        let mut body = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "q"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
                "content": [{"type": "text", "text": "out",
                    "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}]},
            {"role": "assistant", "content": [{"type": "text", "text": "a"}]},
        ]});
        if let Some(at) = top {
            body["messages"][at]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        }
        body
    }

    /// The API accepts a marker on a sub-block of a `tool_result`'s list
    /// content, and it counts toward the four the same as any other. One on the
    /// block plus one nested is two client markers, which the client path
    /// leaves alone.
    #[test]
    fn a_nested_marker_is_a_second_client_marker() {
        let mut body = body_with_nested_marker(Some(0));
        let before = body.clone();
        assert!(!push_marker_to_tail(&mut body));
        assert_eq!(body, before);
    }

    /// A lone nested marker short of the tail is the client's one message
    /// marker, so it moves like a top-level one, TTL included.
    #[test]
    fn a_lone_nested_marker_moves_to_the_tail() {
        let mut body = body_with_nested_marker(None);
        assert!(push_marker_to_tail(&mut body));
        assert!(
            body["messages"][2]["content"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body["messages"][3]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    /// On a continuation the newest marker is the one that follows the tail,
    /// even when it sits nested in a `tool_result`. Moving the older one past it
    /// would leave the nested marker behind and strip the checkpoint the
    /// provider already holds.
    #[test]
    fn the_newest_marker_may_be_nested() {
        let mut body = body_with_nested_marker(Some(0));
        assert!(push_newest_marker_to_tail(&mut body));
        assert_eq!(marked_indices(&body), vec![0, 3]);
        assert!(
            body["messages"][2]["content"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }

    /// A nested marker inside the tail block is already at the tail.
    #[test]
    fn a_nested_marker_in_the_tail_block_is_left_alone() {
        let mut body = body_with_nested_marker(None);
        body["messages"].as_array_mut().unwrap().pop();
        let before = body.clone();
        assert!(!push_newest_marker_to_tail(&mut body));
        assert_eq!(body, before);
    }

    /// Claude Code sends no nested markers. For such a body the forwarded
    /// bytes must be exactly what they were before nested markers were seen;
    /// the expected string was recorded from the code before that change.
    #[test]
    fn bodies_without_nested_markers_move_byte_identically() {
        let mut body = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "q",
                "cache_control": {"type": "ephemeral", "ttl": "1h"}}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"p": 1}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
                "content": [{"type": "text", "text": "out"}, {"type": "image", "source": {}}]}]},
            {"role": "assistant", "content": "bare"},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2",
                "content": "string out"}]},
        ]});
        assert!(push_marker_to_tail(&mut body));
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            concat!(
                r#"{"messages":[{"role":"user","content":[{"type":"text","text":"q"}]}"#,
                r#",{"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"s"},{"type":"tool_use","id":"t1","name":"Read","input":{"p":1}}]}"#,
                r#",{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"out"},{"type":"image","source":{}}]}]}"#,
                r#",{"role":"assistant","content":"bare"}"#,
                r#",{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"string out","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#,
            )
        );
    }
}
