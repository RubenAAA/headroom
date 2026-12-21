//! Memory answers held back for the next request.
//!
//! When the model asks for a memory tool in the same turn as a client tool,
//! the proxy cannot finish the exchange on the spot. A continuation would have
//! to send that assistant turn upstream, and the client's `tool_use` in it has
//! no `tool_result` yet — the client has not run it. Anthropic rejects the
//! whole request with a 400, and the memory answer is lost.
//!
//! Waiting costs nothing. The client's next request carries its own
//! `tool_result`, so the turn can be completed then: the suppressed `tool_use`
//! goes back into the assistant message and its answer joins the results in the
//! message after it. One request, one cache write, and prefix replay carries
//! the repaired history forward from there.

use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long an unclaimed answer is worth keeping. A conversation that never
/// comes back should not pin memory forever.
const TTL: Duration = Duration::from_secs(600);

/// Cap on held answers. Reached only if requests stop coming back, in which
/// case the oldest are the least likely to be claimed.
const MAX_HELD: usize = 32;

/// Bracketed marker for a memory answer dropped before delivery. The
/// Stop-hook greps transcript tails for it the same way it matches the
/// retrieval markers: prose alone would false-fire on replies quoting it.
/// The client cannot re-run proxy-owned memory tools (it never declared
/// them), so the instruction is to continue WITHOUT the lookup — never to
/// re-issue it.
pub const DEFERRED_MEMORY_DROPPED_MARKER: &str =
    "[headroom: a memory answer was dropped before delivery; continue without it]";

/// A memory call that ran, whose answer the model has not seen.
#[derive(Debug, Clone)]
pub struct PendingMemoryResult {
    /// The suppressed `tool_use` block, verbatim, to put back.
    pub tool_use: Value,
    /// The `tool_result` block answering it.
    pub tool_result: Value,
    /// Ids of the client tool calls that shared the turn. The next request
    /// carries them, which is how the assistant message gets found again
    /// without threading a session key through the response path.
    pub sibling_ids: Vec<String>,
    stored: Instant,
}

impl PendingMemoryResult {
    pub fn new(tool_use: Value, tool_result: Value, sibling_ids: Vec<String>) -> Self {
        Self {
            tool_use,
            tool_result,
            sibling_ids,
            stored: Instant::now(),
        }
    }
}

/// Answers waiting for the request that can carry them.
#[derive(Debug, Default)]
pub struct DeferredMemory {
    held: Vec<PendingMemoryResult>,
}

impl DeferredMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Whether an answer for this `tool_use` id is waiting for a later request.
    ///
    /// The stream splice asks before calling a suppressed block a lost tool
    /// call: a deferred answer is held on purpose, and the client is meant not
    /// to see the `tool_use`.
    pub fn is_held(&self, tool_use_id: &str) -> bool {
        self.held
            .iter()
            .any(|p| p.tool_use.get("id").and_then(Value::as_str) == Some(tool_use_id))
    }

    pub fn hold(&mut self, pending: PendingMemoryResult) {
        self.expire();
        if self.held.len() >= MAX_HELD {
            let evicted_tool = self
                .held
                .first()
                .and_then(|p| p.tool_use.get("name").and_then(Value::as_str))
                .unwrap_or("?")
                .to_string();
            tracing::warn!(
                event = "memory_deferred_capacity_evicted",
                evicted_tool = %evicted_tool,
                "memory: held-answer cap reached; dropping the oldest unclaimed answer"
            );
            self.held.remove(0);
        }
        self.held.push(pending);
    }

    fn expire(&mut self) {
        let mut dropped_tools = Vec::new();
        self.held.retain(|p| {
            if p.stored.elapsed() < TTL {
                return true;
            }
            if let Some(name) = p.tool_use.get("name").and_then(Value::as_str) {
                dropped_tools.push(name.to_string());
            }
            false
        });
        if !dropped_tools.is_empty() {
            tracing::warn!(
                event = "memory_deferred_expired",
                dropped = dropped_tools.len(),
                tools = ?dropped_tools,
                "memory: held answers expired unclaimed; the model answered without them"
            );
        }
    }

    /// Put held answers back into `messages`, and return how many landed.
    ///
    /// Nothing is forced: an answer whose turn is not in this request stays
    /// held. An answer that cannot be placed without leaving a `tool_use`
    /// unanswered is dropped rather than sent — a malformed history costs the
    /// whole request, a missing memory answer costs one retrieval.
    pub fn apply(&mut self, messages: &mut [Value]) -> usize {
        self.expire();
        if self.held.is_empty() {
            return 0;
        }
        let mut applied = 0;
        self.held.retain(|pending| {
            match place(messages, pending) {
                Placement::Done => {
                    applied += 1;
                    false // claimed
                }
                // The turn has not come back yet; keep waiting.
                Placement::TurnNotHere => true,
                // The turn is here but unusable — drop rather than corrupt it.
                Placement::Unusable => false,
            }
        });
        applied
    }
}

enum Placement {
    Done,
    TurnNotHere,
    Unusable,
}

/// Restore one held answer into the assistant turn it belongs to.
fn place(messages: &mut [Value], pending: &PendingMemoryResult) -> Placement {
    let Some(idx) = assistant_index(messages, &pending.sibling_ids) else {
        return Placement::TurnNotHere;
    };
    let Some(tool_use_id) = pending.tool_use.get("id").and_then(Value::as_str) else {
        return Placement::Unusable;
    };
    // Already restored on an earlier pass, or replayed from forwarded history.
    if content_has_tool_id(&messages[idx], tool_use_id, "tool_use") {
        return Placement::Unusable;
    }
    // The results message has to exist, or putting the `tool_use` back would
    // leave it unanswered — the exact 400 this whole path exists to avoid.
    if idx + 1 >= messages.len() || !answers_tool_calls(&messages[idx + 1]) {
        return Placement::TurnNotHere;
    }

    // Every call already in the turn has to be answered by the message after
    // it. `answers_tool_calls` only proves *a* result is there, not that the
    // client's own calls were all answered — and a turn that arrives already
    // broken is one this restore must not join, because the 400 it earns
    // costs the whole request while a dropped answer costs one retrieval.
    if let Some(unanswered) = first_unanswered(&messages[idx], &messages[idx + 1]) {
        tracing::warn!(
            event = "memory_answer_not_restored",
            unanswered_tool_use_id = %unanswered,
            reason = "turn_arrived_unpaired",
            "memory: the turn is missing a tool_result of its own; holding the answer back"
        );
        return Placement::Unusable;
    }

    let Some(content) = messages[idx]
        .get_mut("content")
        .and_then(|c| c.as_array_mut())
    else {
        return Placement::Unusable;
    };
    content.push(pending.tool_use.clone());

    let Some(results) = messages[idx + 1]
        .get_mut("content")
        .and_then(|c| c.as_array_mut())
    else {
        return Placement::Unusable;
    };
    // After the client's results, matching the order of the calls above.
    results.push(pending.tool_result.clone());

    // The pair this function just wrote is the last thing that can break the
    // turn, so prove it rather than trust it. Anything left unanswered here is
    // our own doing; undo both pushes and let the answer go rather than send a
    // body the API will refuse.
    if let Some(unanswered) = first_unanswered(&messages[idx], &messages[idx + 1]) {
        tracing::warn!(
            event = "memory_answer_not_restored",
            unanswered_tool_use_id = %unanswered,
            reason = "restore_left_a_call_unpaired",
            "memory: restoring the answer would have left a tool_use unanswered; undoing"
        );
        if let Some(content) = messages[idx]
            .get_mut("content")
            .and_then(|c| c.as_array_mut())
        {
            content.pop();
        }
        if let Some(results) = messages[idx + 1]
            .get_mut("content")
            .and_then(|c| c.as_array_mut())
        {
            results.pop();
        }
        return Placement::Unusable;
    }
    Placement::Done
}

/// The id of the first `tool_use` in `calls` that `results` does not answer.
///
/// This is the pairing Anthropic enforces: every `tool_use` block needs a
/// `tool_result` carrying its id in the very next message.
fn first_unanswered(calls: &Value, results: &Value) -> Option<String> {
    let answered: std::collections::HashSet<&str> = results
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .filter_map(|b| b.get("tool_use_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    calls
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|b| b.get("id").and_then(Value::as_str))
        .find(|id| !answered.contains(id))
        .map(|id| id.to_string())
}

/// Index of the assistant message holding any of `ids`.
fn assistant_index(messages: &[Value], ids: &[String]) -> Option<usize> {
    messages.iter().position(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && ids.iter().any(|id| content_has_tool_id(m, id, "tool_use"))
    })
}

fn content_has_tool_id(message: &Value, id: &str, block_type: &str) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|b| {
                b.get("type").and_then(Value::as_str) == Some(block_type)
                    && b.get("id").and_then(Value::as_str) == Some(id)
            })
        })
}

/// Whether a message carries `tool_result` blocks — the shape that answers an
/// assistant turn's tool calls.
fn answers_tool_calls(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("user")
        && message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            })
}

/// Process-wide holding area.
///
/// Entries carry the tool-call ids that identify their turn, so one store
/// serves every session without threading a session key through the response
/// path. Locked only for the length of a push or a scan — never across an
/// await.
pub fn store() -> &'static std::sync::Mutex<DeferredMemory> {
    static STORE: std::sync::OnceLock<std::sync::Mutex<DeferredMemory>> =
        std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(DeferredMemory::new()))
}

/// True when `block` is a `tool_use` for a proxy-owned memory tool.
///
/// One predicate for both halves of the defer contract: `split_tool_calls`
/// holds these calls, `strip_memory_tool_calls` hides them, so the strip set
/// can never drift from the hold set.
pub fn is_memory_tool_call(block: &Value) -> bool {
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return false;
    }
    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
    super::tool_adapter::MEMORY_TOOL_NAMES.contains(&name)
        || name == super::tool_adapter::NATIVE_MEMORY_TOOL_NAME
}

/// Remove the proxy's already-run memory calls from a turn going back to the client.
///
/// The mixed-turn defer holds the memory answers for the next request; the
/// client meanwhile answers its own calls. It must never see the memory
/// `tool_use` blocks: it declared no such tools (`No such tool available`
/// otherwise), and echoing them back unanswered would fail `place` with
/// `Unusable` and drop the held answers. Mirrors the live-stream
/// suppression (`CcrStreamState.suppressed`) and Python's mixed-branch
/// strip (#4009) — except Python also drops the answers, while the hold
/// here keeps them.
pub fn strip_memory_tool_calls(response: &mut Value) {
    let Some(blocks) = response.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    blocks.retain(|b| !is_memory_tool_call(b));
    let kept: std::collections::HashSet<String> = blocks
        .iter()
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Some(results) = response.get_mut("safeguard_results") {
        crate::auto_mode::retain_verdicts(results, |id| kept.contains(id));
    }
}

/// Split an Anthropic turn's tool calls into the proxy's and the client's.
///
/// The client's calls are what make a continuation impossible: they have no
/// result until the client runs them and sends the next request.
pub fn split_tool_calls(response: &Value) -> (Vec<Value>, Vec<String>) {
    let mut ours = Vec::new();
    let mut theirs = Vec::new();
    let Some(blocks) = response.get("content").and_then(Value::as_array) else {
        return (ours, theirs);
    };
    for b in blocks {
        if is_memory_tool_call(b) {
            ours.push(b.clone());
            continue;
        }
        if b.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        if let Some(id) = b.get("id").and_then(Value::as_str) {
            theirs.push(id.to_string());
        }
    }
    (ours, theirs)
}

/// Build the `tool_result` block that answers `tool_use_id`.
pub fn tool_result_block(tool_use_id: &str, content: Value) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_use(id: &str, name: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": name, "input": {}})
    }

    /// The turn as the client sends it back: its own call, its own result.
    fn client_turn() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": [{"type": "text", "text": "go"}]}),
            json!({"role": "assistant", "content": [tool_use("tu_bash", "Bash")]}),
            json!({"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "tu_bash", "content": "ok"
            }]}),
        ]
    }

    fn pending() -> PendingMemoryResult {
        PendingMemoryResult::new(
            tool_use("tu_mem", "memory_search"),
            tool_result_block("tu_mem", json!("two hits")),
            vec!["tu_bash".to_string()],
        )
    }

    /// The 400 seen on 2026-09-03: the client's turn came back with a
    /// `tool_use` its next message never answered. Joining that turn adds a
    /// second unanswered pair and loses the whole request; the answer is
    /// worth less than the turn, so it goes.
    #[test]
    fn a_turn_that_arrives_unpaired_is_left_alone() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut msgs = client_turn();
        // A second client call the results message does not answer.
        msgs[1]["content"]
            .as_array_mut()
            .unwrap()
            .push(tool_use("tu_skill", "Skill"));

        assert_eq!(
            d.apply(&mut msgs),
            0,
            "nothing is restored into a broken turn"
        );
        assert_eq!(
            msgs[1]["content"].as_array().unwrap().len(),
            2,
            "and the turn is handed on exactly as it arrived"
        );
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 1);
        assert!(d.is_empty(), "the answer is dropped, not retried forever");
    }

    #[test]
    fn the_answer_rejoins_the_turn_it_belongs_to() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut msgs = client_turn();
        assert_eq!(d.apply(&mut msgs), 1);

        let calls = msgs[1]["content"].as_array().unwrap();
        assert_eq!(calls.len(), 2, "the memory call is back in the turn");
        assert_eq!(calls[1]["id"], "tu_mem");

        let results = msgs[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2, "and its answer joins the results");
        assert_eq!(results[1]["tool_use_id"], "tu_mem");
        assert!(d.is_empty(), "a claimed answer is not held twice");
    }

    /// Every `tool_use` in the repaired turn must have a `tool_result`, or
    /// upstream rejects the request outright.
    #[test]
    fn every_call_in_the_repaired_turn_is_answered() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut msgs = client_turn();
        d.apply(&mut msgs);

        let ids: Vec<_> = msgs[1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().unwrap().to_string())
            .collect();
        let answered: Vec<_> = msgs[2]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| b["tool_use_id"].as_str().unwrap().to_string())
            .collect();
        for id in ids {
            assert!(answered.contains(&id), "{id} left unanswered");
        }
    }

    #[test]
    fn an_answer_waits_until_its_turn_comes_back() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut unrelated =
            vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
        assert_eq!(d.apply(&mut unrelated), 0);
        assert!(!d.is_empty(), "still waiting");

        let mut msgs = client_turn();
        assert_eq!(d.apply(&mut msgs), 1);
    }

    /// Prefix replay re-sends the repaired history, so a second pass must not
    /// add the same blocks again.
    #[test]
    fn a_turn_already_repaired_is_left_alone() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut msgs = client_turn();
        d.apply(&mut msgs);
        let before = msgs.clone();

        d.hold(pending());
        d.apply(&mut msgs);
        assert_eq!(msgs, before, "no duplicate blocks");
    }

    /// The client's results have not arrived, so putting the call back would
    /// leave it unanswered. Wait instead.
    #[test]
    fn a_turn_without_results_is_not_touched() {
        let mut d = DeferredMemory::new();
        d.hold(pending());
        let mut msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "go"}]}),
            json!({"role": "assistant", "content": [tool_use("tu_bash", "Bash")]}),
        ];
        assert_eq!(d.apply(&mut msgs), 0);
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 1);
        assert!(!d.is_empty());
    }

    #[test]
    fn held_answers_are_bounded() {
        let mut d = DeferredMemory::new();
        for _ in 0..MAX_HELD + 10 {
            d.hold(pending());
        }
        assert_eq!(d.held.len(), MAX_HELD);
    }
}
