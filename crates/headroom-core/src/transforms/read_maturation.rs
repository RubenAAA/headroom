//! Mechanism B: hold-back Read maturation — compress a Read once it is done.
//!
//! A fresh Read is held verbatim while its file is active, so the model sees
//! the full content the whole time it is working with the file. Once the
//! file has been quiet for `quiesce_turns`, the content is replaced with a
//! CCR-backed marker.
//!
//! Held Reads are cached normally with the turn — the client's cache
//! breakpoints are forwarded untouched. Upstream once held them *out of* the
//! provider cache via a `relocate_cache_breakpoint` step; that was measured
//! harmful (held turns re-sent the whole uncached tail at full input rate)
//! and deleted. There is deliberately no relocation helper here: a Read
//! covered by the frozen prefix stays verbatim for good.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

use super::read_lifecycle::is_lifecycle_notice;
use crate::ccr::CcrStore;

/// Tool names whose results are eligible for maturation.
const READ_TOOLS: &[&str] = &["Read", "read"];

/// Tool names that count as file activity (reset the quiet clock).
const TOUCH_TOOLS: &[&str] = &[
    "Read",
    "read",
    "Edit",
    "edit",
    "Write",
    "write",
    "MultiEdit",
    "NotebookEdit",
];

fn is_read_tool(name: &str) -> bool {
    READ_TOOLS.contains(&name)
}

fn is_touch_tool(name: &str) -> bool {
    TOUCH_TOOLS.contains(&name)
}

/// Configuration for Read maturation.
#[derive(Debug, Clone)]
pub struct ReadMaturationConfig {
    /// Disabled by default; enable explicitly while the mechanism is validated in pilots.
    pub enabled: bool,
    /// Mature a held Read once its FILE has had no activity for this many assistant turns.
    pub quiesce_turns: usize,
    /// Safety valve: mature regardless once held this many turns.
    pub max_hold_turns: usize,
    /// Only hold/mature Reads at least this large.
    pub min_size_bytes: usize,
}

impl Default for ReadMaturationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            quiesce_turns: 5,
            max_hold_turns: 25,
            min_size_bytes: 2048,
        }
    }
}

/// Replayed replacement for a matured Read.
#[derive(Debug, Clone)]
pub struct MaturedRead {
    pub marker: String,
    pub ccr_hash: String,
}

/// Per-request scan of tool activity, in assistant-turn units.
#[derive(Debug, Default)]
struct Activity {
    /// tool_use_id → (file_path, assistant turn of the Read tool_use)
    read_calls: HashMap<String, (String, usize)>,
    /// file_path → assistant turn of its most recent touch (read or edit)
    file_last_touch: HashMap<String, usize>,
    /// Total assistant messages in the conversation ("now").
    assistant_count: usize,
}

/// Output of one per-request maturation pass.
#[derive(Debug, Clone, Default)]
pub struct MaturationResult {
    pub messages: Vec<Value>,
    /// Message indices that contain still-holding Reads.
    pub holding_msg_indices: Vec<usize>,
    pub holding_reads: usize,
    pub newly_matured: usize,
    pub replacements_applied: usize,
    pub bytes_saved: usize,
}

/// Per-session Read maturation state machine.
pub struct ReadMaturationManager {
    config: ReadMaturationConfig,
    store: Option<Arc<dyn CcrStore>>,
    matured: HashMap<String, MaturedRead>,
}

impl ReadMaturationManager {
    pub fn new(config: ReadMaturationConfig, compression_store: Option<Arc<dyn CcrStore>>) -> Self {
        Self {
            config,
            store: compression_store,
            matured: HashMap::new(),
        }
    }

    /// Hold active Reads, mature quiet ones, replay matured markers.
    pub fn apply(&mut self, messages: &[Value], frozen_message_count: usize) -> MaturationResult {
        let mut result = MaturationResult {
            messages: messages.to_vec(),
            ..Default::default()
        };

        if !self.config.enabled {
            return result;
        }

        let activity = self.scan_activity(messages);
        let mut out = Vec::with_capacity(messages.len());
        let mut any_changed = false;

        for (i, msg) in messages.iter().enumerate() {
            if i < frozen_message_count {
                out.push(msg.clone());
                continue;
            }
            let (new_msg, msg_holding) = self.process_message(msg, &activity, &mut result);
            out.push(new_msg.clone());
            if new_msg != *msg {
                any_changed = true;
            }
            if msg_holding {
                result.holding_msg_indices.push(i);
            }
        }

        if any_changed {
            result.messages = out;
        }
        result
    }

    /// One pass over assistant messages: read calls, per-file last touch,
    /// and the current assistant-turn count.
    fn scan_activity(&self, messages: &[Value]) -> Activity {
        let mut act = Activity::default();

        for msg in messages {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            act.assistant_count += 1;
            let turn = act.assistant_count;

            // OpenAI format
            if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for tc in tool_calls {
                    let func = tc.get("function").unwrap_or(&Value::Null);
                    let name = func.get("name").and_then(Value::as_str).unwrap_or("");
                    if !is_touch_tool(name) {
                        continue;
                    }

                    let args: Value = func
                        .get("arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or(Value::Null);

                    let fp = args
                        .get("file_path")
                        .or_else(|| args.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    if !fp.is_empty() {
                        act.file_last_touch.insert(fp.clone(), turn);
                    }
                    if is_read_tool(name) {
                        let tc_id = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        act.read_calls.insert(tc_id, (fp, turn));
                    }
                }
            }

            // Anthropic format
            if let Some(content) = msg.get("content").and_then(Value::as_array) {
                for b in content {
                    if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                    if !is_touch_tool(name) {
                        continue;
                    }

                    let inp = b.get("input").unwrap_or(&Value::Null);
                    let fp = inp
                        .get("file_path")
                        .or_else(|| inp.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    if !fp.is_empty() {
                        act.file_last_touch.insert(fp.clone(), turn);
                    }
                    if is_read_tool(name) {
                        let tc_id = b
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        act.read_calls.insert(tc_id, (fp, turn));
                    }
                }
            }
        }

        act
    }

    /// Process a single message, returning (possibly-replaced message, message_still_holding).
    fn process_message(
        &mut self,
        msg: &Value,
        activity: &Activity,
        result: &mut MaturationResult,
    ) -> (Value, bool) {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg.get("content");

        // OpenAI format: whole message is one tool result.
        if role == "tool" {
            let tc_id = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(content_str) = content.and_then(Value::as_str)
                && activity.read_calls.contains_key(tc_id)
            {
                let (new_content, holding) = self.handle_read(tc_id, content_str, activity, result);
                if let Some(nc) = new_content {
                    let mut new_msg = msg.clone();
                    new_msg["content"] = Value::String(nc);
                    return (new_msg, holding);
                }
                return (msg.clone(), holding);
            }
            return (msg.clone(), false);
        }

        // Anthropic format: tool_result blocks inside a user message.
        if let Some(content_arr) = content.and_then(Value::as_array) {
            let mut new_blocks = Vec::with_capacity(content_arr.len());
            let mut changed = false;
            let mut holding_any = false;

            for b in content_arr {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let tc_id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                    if let Some(content_str) = b.get("content").and_then(Value::as_str)
                        && activity.read_calls.contains_key(tc_id)
                    {
                        let (new_content, holding) =
                            self.handle_read(tc_id, content_str, activity, result);
                        holding_any = holding_any || holding;
                        if let Some(nc) = new_content {
                            let mut new_block = b.clone();
                            new_block["content"] = Value::String(nc);
                            new_blocks.push(new_block);
                            changed = true;
                            continue;
                        }
                    }
                }
                new_blocks.push(b.clone());
            }

            if changed {
                let mut new_msg = msg.clone();
                new_msg["content"] = Value::Array(new_blocks);
                return (new_msg, holding_any);
            }
            return (msg.clone(), holding_any);
        }

        (msg.clone(), false)
    }

    /// Handle a single Read tool result. Returns (replacement_content | None, still_holding).
    fn handle_read(
        &mut self,
        tc_id: &str,
        content: &str,
        activity: &Activity,
        result: &mut MaturationResult,
    ) -> (Option<String>, bool) {
        // Matured earlier: replay the recorded marker deterministically.
        if let Some(matured) = self.matured.get(tc_id) {
            if content == matured.marker {
                return (None, false);
            }
            result.replacements_applied += 1;
            result.bytes_saved += content.len().saturating_sub(matured.marker.len());
            return (Some(matured.marker.clone()), false);
        }

        let size = content.len(); // UTF-8 bytes
        if size < self.config.min_size_bytes {
            return (None, false);
        }

        // Lifecycle markers (stale/superseded) are already compact, the
        // hashless notice included (upstream #4678): maturing it would point
        // the model at a stored copy of the notice, not of the file.
        if is_lifecycle_notice(content)
            || content.contains("Retrieve original: hash=")
            || content.contains("Retrieve more: hash=")
        {
            return (None, false);
        }

        let (file_path, read_turn) = match activity.read_calls.get(tc_id) {
            Some(v) => v.clone(),
            None => return (None, false),
        };

        let last_touch = activity
            .file_last_touch
            .get(&file_path)
            .copied()
            .unwrap_or(read_turn);
        let quiet_turns = activity.assistant_count - last_touch;
        let held_turns = activity.assistant_count - read_turn;

        if quiet_turns < self.config.quiesce_turns && held_turns < self.config.max_hold_turns {
            result.holding_reads += 1;
            return (None, true); // file still active — keep verbatim; the turn still caches normally
        }

        // File quiesced (or hold cap hit): mature.
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let hash_result = hasher.finalize();
        let ccr_hash: String = hash_result
            .iter()
            .take(12)
            .map(|b| format!("{:02x}", b))
            .collect();

        if let Some(ref store) = self.store
            && !store.put(&ccr_hash, content)
        {
            // A marker whose original never reached the store points the
            // model at a hash it cannot fetch. Keep the read; a later turn
            // retries the write.
            tracing::warn!(
                event = "ccr_store_failed",
                tool_call_id = %tc_id,
                "read_maturation: CCR store failed; keeping the read verbatim"
            );
            return (None, false);
        }

        let file_display = if file_path.is_empty() {
            "unknown"
        } else {
            &file_path
        };

        // NOTE: "Retrieve original: hash=" is load-bearing
        let marker = format!(
            "[Read of {} compressed after use — re-read the file \
             if needed. Retrieve original: hash={}]",
            file_display, ccr_hash
        );

        self.matured.insert(
            tc_id.to_string(),
            MaturedRead {
                marker: marker.clone(),
                ccr_hash: ccr_hash.clone(),
            },
        );
        result.newly_matured += 1;
        result.replacements_applied += 1;
        result.bytes_saved += content.len().saturating_sub(marker.len());
        (Some(marker), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CONTENT: &str = "     1\tdef foo():\n     2\t    return 42\n"; // repeated to exceed 2048B
    const SMALL: &str = "     1\tok\n";

    fn large_content() -> String {
        CONTENT.repeat(60)
    }

    // ── Helpers ──────────────────────────────────────────────────────────

    fn anthropic_read(tc_id: &str, file_path: &str, content: &str) -> Vec<Value> {
        vec![
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": tc_id,
                    "name": "Read",
                    "input": {"file_path": file_path}
                }]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": tc_id, "content": content}]
            }),
        ]
    }

    fn anthropic_edit(tc_id: &str, file_path: &str) -> Vec<Value> {
        vec![
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": tc_id,
                    "name": "Edit",
                    "input": {"file_path": file_path, "old_string": "a", "new_string": "b"}
                }]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": tc_id, "content": "ok"}]
            }),
        ]
    }

    fn openai_read(tc_id: &str, file_path: &str, content: &str) -> Vec<Value> {
        vec![
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": tc_id,
                    "function": {
                        "name": "Read",
                        "arguments": serde_json::to_string(&json!({"file_path": file_path})).unwrap()
                    }
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": tc_id,
                "content": content
            }),
        ]
    }

    fn quiet(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "role": "assistant",
                    "content": [{"type": "text", "text": format!("thinking {}", i)}]
                })
            })
            .collect()
    }

    fn base_conv(content: &str) -> Vec<Value> {
        let mut msgs = vec![json!({"role": "user", "content": "look"})];
        msgs.extend(anthropic_read("r1", "/x/foo.py", content));
        msgs
    }

    fn manager(quiesce_turns: usize, max_hold_turns: usize) -> ReadMaturationManager {
        let cfg = ReadMaturationConfig {
            enabled: true,
            quiesce_turns,
            max_hold_turns,
            ..Default::default()
        };
        ReadMaturationManager::new(cfg, None)
    }

    fn read_content(res: &MaturationResult, idx: usize) -> &str {
        res.messages[idx]["content"][0]["content"].as_str().unwrap()
    }

    // ── Activity Decision ────────────────────────────────────────────────

    #[test]
    fn disabled_is_noop() {
        let cfg = ReadMaturationConfig {
            enabled: false,
            ..Default::default()
        };
        let mut m = ReadMaturationManager::new(cfg, None);
        let lc = large_content();
        let msgs = base_conv(&lc);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.messages, msgs);
        assert!(res.holding_msg_indices.is_empty());
    }

    #[test]
    fn fresh_read_holds_verbatim() {
        let lc = large_content();
        let msgs = base_conv(&lc);
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(read_content(&res, 2), &lc);
        assert_eq!(res.holding_msg_indices, vec![2]);
        assert_eq!(res.holding_reads, 1);
        assert_eq!(res.newly_matured, 0);
    }

    #[test]
    fn holds_while_file_quiet_below_quiesce() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(4)); // quiet = 4 < 5
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.holding_msg_indices, vec![2]);
        assert_eq!(read_content(&res, 2), &lc);
    }

    #[test]
    fn matures_after_quiesce() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(5)); // quiet = 5 >= 5
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.newly_matured, 1);
        assert!(res.holding_msg_indices.is_empty());
        let marker = read_content(&res, 2);
        assert!(marker.contains("compressed after use"));
        assert!(marker.contains("/x/foo.py"));
        assert!(marker.contains("Retrieve original: hash="));
        assert!(res.bytes_saved > 0);
    }

    #[test]
    fn file_activity_resets_quiet_clock() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(4));
        msgs.extend(anthropic_edit("e1", "/x/foo.py"));
        msgs.extend(quiet(4));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.holding_msg_indices, vec![2]);
        // one more quiet turn → file quiesced → matures
        let mut msgs2 = msgs.clone();
        msgs2.extend(quiet(1));
        let res2 = m.apply(&msgs2, 0);
        assert_eq!(res2.newly_matured, 1);
    }

    #[test]
    fn activity_on_other_file_does_not_reset() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(3));
        msgs.extend(anthropic_edit("e1", "/x/OTHER.py"));
        msgs.extend(quiet(1));
        // foo.py quiet for 5 assistant turns (3 quiet + edit-turn + 1 quiet)
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.newly_matured, 1);
    }

    #[test]
    fn max_hold_caps_busy_files() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        for i in 0..6 {
            msgs.extend(anthropic_edit(&format!("e{}", i), "/x/foo.py"));
        }
        let mut m = manager(100, 6);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.newly_matured, 1);
        assert!(res.holding_msg_indices.is_empty());
    }

    #[test]
    fn replay_is_deterministic_and_stateful() {
        let lc = large_content();
        let mut m = manager(5, 25);
        let matured_msgs: Vec<Value> = base_conv(&lc).into_iter().chain(quiet(5)).collect();
        let a = read_content(&m.apply(&matured_msgs, 0), 2).to_string();
        // Replay applies even when the conversation grows and the file is
        // touched again later (matured is final).
        let later: Vec<Value> = matured_msgs
            .iter()
            .cloned()
            .chain(anthropic_edit("e1", "/x/foo.py"))
            .collect();
        let b = read_content(&m.apply(&later, 0), 2).to_string();
        let c = read_content(
            &m.apply(&later.into_iter().chain(quiet(3)).collect::<Vec<_>>(), 0),
            2,
        )
        .to_string();
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn small_reads_ignored() {
        let mut msgs = vec![json!({"role": "user", "content": "look"})];
        msgs.extend(anthropic_read("r1", "/x/a.py", SMALL));
        msgs.extend(quiet(10));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert!(res.holding_msg_indices.is_empty());
        assert_eq!(read_content(&res, 2), SMALL);
    }

    #[test]
    fn frozen_prefix_untouched() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(10));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, msgs.len());
        assert!(res.holding_msg_indices.is_empty());
        assert_eq!(read_content(&res, 2), &lc);
    }

    #[test]
    fn frozen_boundary_is_exclusive() {
        // The gate is `i < frozen_message_count`: the message AT the
        // boundary stays live.
        let lc = large_content();
        let mut m = manager(5, 25);
        let res = m.apply(&base_conv(&lc), 2);
        assert_eq!(res.holding_msg_indices, vec![2]);
        assert_eq!(read_content(&res, 2), &lc);
        let mut m = manager(5, 25);
        let res = m.apply(&base_conv(&lc), 3);
        assert!(res.holding_msg_indices.is_empty());
        assert_eq!(read_content(&res, 2), &lc);
    }

    #[test]
    fn respects_lifecycle_markers() {
        let marker = format!(
            "[Read content stale: /x/foo.py ... Retrieve original: hash=abc123]{}",
            " ".repeat(2048)
        );
        let mut msgs = vec![json!({"role": "user", "content": "look"})];
        msgs.extend(anthropic_read("r1", "/x/foo.py", &marker));
        msgs.extend(quiet(10));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert!(res.holding_msg_indices.is_empty());
        assert_eq!(res.newly_matured, 0);

        // Upstream #4678: the notice read lifecycle writes when retrieval is
        // off names no hash. Maturing it would store the notice and point the
        // model at a copy of the notice instead of the file.
        for notice in [
            "[Read content stale: /x/foo.py was modified after this read — \
             re-read the file for current content.]",
            "[Read content superseded: /x/foo.py was re-read later — \
             re-read the file if needed.]",
        ] {
            let padded = format!("{notice}{}", " ".repeat(2048));
            let mut msgs = vec![json!({"role": "user", "content": "look"})];
            msgs.extend(anthropic_read("r1", "/x/foo.py", &padded));
            msgs.extend(quiet(10));
            let mut m = manager(5, 25);
            let res = m.apply(&msgs, 0);
            assert!(res.holding_msg_indices.is_empty(), "{notice}");
            assert_eq!(res.newly_matured, 0, "{notice}");
            assert_eq!(read_content(&res, 2), &padded);
        }
    }

    #[test]
    fn client_breakpoint_on_fresh_read_is_held_and_forwarded() {
        // Claude Code parks its tail breakpoint on the newest block —
        // right after a Read, that's the Read result itself. The read is
        // still held (verbatim), and the breakpoint is forwarded
        // untouched: held Reads are cached normally with the turn.
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        // Add cache_control to the Read result block
        let content = msgs[2]["content"].as_array().unwrap().clone();
        let mut new_content = content;
        new_content[0]["cache_control"] = json!({"type": "ephemeral"});
        msgs[2]["content"] = Value::Array(new_content);

        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.holding_msg_indices, vec![2]);
        assert_eq!(read_content(&res, 2), &lc);
        assert_eq!(
            res.messages[2]["content"][0].get("cache_control"),
            Some(&json!({"type": "ephemeral"}))
        );
    }

    #[test]
    fn openai_format() {
        let lc = large_content();
        let mut msgs = vec![json!({"role": "user", "content": "look"})];
        msgs.extend(openai_read("r1", "/x/foo.py", &lc));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.holding_msg_indices, vec![2]);
        let later: Vec<Value> = msgs.into_iter().chain(quiet(5)).collect();
        let res2 = m.apply(&later, 0);
        assert!(
            res2.messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("compressed after use")
        );
    }

    #[test]
    fn files_mature_independently() {
        let lc = large_content();
        let mut msgs = base_conv(&lc);
        msgs.extend(quiet(6));
        msgs.extend(anthropic_read("r2", "/x/bar.py", &lc));
        let mut m = manager(5, 25);
        let res = m.apply(&msgs, 0);
        assert_eq!(res.newly_matured, 1); // foo.py
        assert!(read_content(&res, 2).contains("compressed after use"));
        assert_eq!(res.holding_msg_indices, vec![10]); // bar.py result message
        assert_eq!(read_content(&res, 10), &lc);
    }

    #[test]
    fn decision_survives_state_loss() {
        let lc = large_content();
        let msgs: Vec<Value> = base_conv(&lc).into_iter().chain(quiet(5)).collect();
        let first = {
            let mut m = manager(5, 25);
            read_content(&m.apply(&msgs, 0), 2).to_string()
        };
        let second = {
            let mut m = manager(5, 25);
            read_content(&m.apply(&msgs, 0), 2).to_string()
        };
        assert!(first.contains("compressed after use"));
        assert!(second.contains("compressed after use"));
        assert_eq!(first, second);
    }

    /// A marker whose original never reached the store points the model at
    /// a hash it cannot fetch. A refused write keeps the read verbatim.
    #[test]
    fn refused_store_write_keeps_read_verbatim() {
        let lc = large_content();
        let msgs: Vec<Value> = base_conv(&lc).into_iter().chain(quiet(5)).collect();
        let cfg = ReadMaturationConfig {
            enabled: true,
            quiesce_turns: 5,
            max_hold_turns: 25,
            ..Default::default()
        };
        let store: Arc<dyn CcrStore> = Arc::new(crate::ccr::RefusingCcrStore);
        let mut m = ReadMaturationManager::new(cfg, Some(store));
        let res = m.apply(&msgs, 0);
        assert_eq!(read_content(&res, 2), &lc);
        assert_eq!(res.newly_matured, 0);
    }
}
