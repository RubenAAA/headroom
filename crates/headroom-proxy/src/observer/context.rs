//! Building the transcript sent to the observer.
//!
//! The observer sees a bounded window of the conversation: the most recent
//! messages that fit the configured budget, with long tool results clipped
//! rather than dropped (a truncated error is still the error). It also gets
//! two derived sections that are cheap to compute and easy to miss by eye:
//! the topics already suggested, and assistant claims with no test/build
//! call in the same turn.
//!
//! Token accounting here is the same 4-chars-per-token estimate the model
//! router uses. The observer is a reviewer, not a billing path, so it does
//! not pay for a real tokenizer.

use serde_json::Value;

/// Rough characters per token, matching `model_router`'s estimator.
const CHARS_PER_TOKEN: usize = 4;
const MAX_TEXT_BLOCK_CHARS: usize = 2_000;
const MAX_TOOL_RESULT_CHARS: usize = 1_500;
const MAX_SYSTEM_CHARS: usize = 4_000;
/// Share of the budget the transcript may use; the rest is prompt, topics
/// and the claims section.
const TRANSCRIPT_SHARE: usize = 3;

/// Phrases that assert something works. Any of these without a test/build
/// call in the same turn is what the observer cares about.
const CLAIM_PHRASES: &[&str] = &[
    "tests pass",
    "all tests",
    "test suite passes",
    "build passes",
    "build succeeds",
    "works now",
    "it works",
    "no errors",
    "verified",
    "fixed the",
];

/// Tool-name fragments that can actually run a test. A `Read` of
/// `check.rs` is not evidence, so non-shell tools never count.
const SHELL_TOOL_HINTS: &[&str] = &["bash", "shell", "exec", "terminal", "command", "run"];

/// Render the user message for one observer check.
///
/// `delivered` is `(topic, steps since it was shown)`, so the model can avoid
/// repeats and acknowledge what the conversation already addressed.
pub fn build_user_message(
    body: &Value,
    delivered: &[(String, u64)],
    acknowledged: &[String],
    budget_tokens: usize,
) -> String {
    let budget_chars = budget_tokens.saturating_mul(CHARS_PER_TOKEN);
    let transcript_budget = budget_chars.saturating_mul(TRANSCRIPT_SHARE) / 4;

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let system = body.get("system").map(text_of_value).unwrap_or_default();
    let messages: Vec<&Value> = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|m| m.iter().collect())
        .unwrap_or_default();

    // Keep the newest messages that fit, newest first, then restore order.
    let mut kept: Vec<&Value> = Vec::new();
    let mut used = 0usize;
    for message in messages.iter().rev() {
        let rendered = render_message(message);
        if used + rendered.chars().count() > transcript_budget && !kept.is_empty() {
            break;
        }
        used += rendered.chars().count();
        kept.push(message);
        if used >= transcript_budget {
            break;
        }
    }
    let omitted = messages.len().saturating_sub(kept.len());
    kept.reverse();

    let mut out = String::new();
    out.push_str("<session>\n");
    out.push_str(&format!("model: {model}\n"));
    if !system.is_empty() {
        out.push_str("system (excerpt):\n");
        out.push_str(&clip(&system, MAX_SYSTEM_CHARS));
        out.push('\n');
    }
    out.push_str("</session>\n\n");

    if !delivered.is_empty() {
        out.push_str("<previously_suggested>\n");
        out.push_str("Do not repeat these. If the conversation has addressed one, answer with `ack: <topic>`.\n");
        for (topic, age) in delivered {
            out.push_str(&format!("- {topic} ({age} steps ago)\n"));
        }
        out.push_str("</previously_suggested>\n\n");
    }

    if !acknowledged.is_empty() {
        out.push_str("<already_addressed>\n");
        out.push_str(
            "Earlier notes the conversation already addressed. Do not raise them again.\n",
        );
        for topic in acknowledged.iter().rev().take(16) {
            out.push_str(&format!("- {topic}\n"));
        }
        out.push_str("</already_addressed>\n\n");
    }

    let claims = unverified_claims(&kept);
    if !claims.is_empty() {
        out.push_str("<claims_without_evidence>\n");
        for claim in &claims {
            out.push_str(&format!("- {claim}\n"));
        }
        out.push_str("</claims_without_evidence>\n\n");
    }

    out.push_str("<conversation>\n");
    if omitted > 0 {
        out.push_str(&format!("[{omitted} earlier messages omitted]\n"));
    }
    for message in &kept {
        out.push_str(&render_message(message));
    }
    out.push_str("</conversation>\n");
    out
}

fn render_message(message: &Value) -> String {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut out = format!("[{role}]\n");
    match message.get("content") {
        Some(Value::String(text)) => {
            out.push_str(&clip(text, MAX_TEXT_BLOCK_CHARS));
            out.push('\n');
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                render_block(block, &mut out);
            }
        }
        Some(other) => {
            out.push_str(&clip(&other.to_string(), MAX_TEXT_BLOCK_CHARS));
            out.push('\n');
        }
        None => {}
    }
    out
}

fn render_block(block: &Value, out: &mut String) {
    match block.get("type").and_then(Value::as_str).unwrap_or("block") {
        "text" => {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(&clip(text, MAX_TEXT_BLOCK_CHARS));
                out.push('\n');
            }
        }
        "tool_use" => {
            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
            let input = block.get("input").cloned().unwrap_or(Value::Null);
            out.push_str(&format!(
                "tool_use {name}: {}\n",
                clip(&input.to_string(), MAX_TEXT_BLOCK_CHARS)
            ));
        }
        "tool_result" => {
            let content = block.get("content").map(text_of_value).unwrap_or_default();
            let error = block.get("is_error").and_then(Value::as_bool) == Some(true);
            out.push_str(&format!(
                "tool_result{}: {}\n",
                if error { " (error)" } else { "" },
                clip(&content, MAX_TOOL_RESULT_CHARS)
            ));
        }
        other => {
            out.push_str(&format!("{other}: {}\n", clip(&block.to_string(), 500)));
        }
    }
}

fn text_of_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                other => other
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Assistant claims ("tests pass") with no test/build tool call in the same
/// turn. The turn starts at the last user message before the claim.
///
/// This is a heuristic pre-filter for the observer, not a verdict: it only
/// says the transcript holds no evidence, and the observer decides whether
/// that matters. Capped so a long conversation costs one bounded scan.
pub fn unverified_claims(messages: &[&Value]) -> Vec<String> {
    let mut out = Vec::new();
    let start = messages.len().saturating_sub(40);
    let window = &messages[start..];
    for (i, message) in window.iter().enumerate() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = message_text(message).to_ascii_lowercase();
        let Some(claim) = claim_in_text(&text) else {
            continue;
        };
        // The current turn is bounded by user messages that start one. A
        // user message carrying tool results continues the turn, so it must
        // not hide a test call made earlier in it.
        let turn_start = window[..=i]
            .iter()
            .rposition(|m| starts_turn(m))
            .unwrap_or(0);
        let turn_end = window[i + 1..]
            .iter()
            .position(|m| starts_turn(m))
            .map_or(window.len(), |p| i + 1 + p);
        let verified = window[turn_start..turn_end]
            .iter()
            .any(|m| has_evidence_tool_call(m));
        if !verified {
            out.push(format!(
                "assistant claimed \"{claim}\" with no test/build tool call in the same turn"
            ));
        }
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A user message that begins a turn, rather than returning tool results.
fn starts_turn(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let only_tool_results = message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        });
    !only_tool_results
}

/// The claim phrase in `text`, as a whole word for the ambiguous ones:
/// `verified` must not match inside `unverified`.
fn claim_in_text(text: &str) -> Option<&'static str> {
    CLAIM_PHRASES.iter().copied().find(|phrase| {
        if *phrase == "verified" {
            text.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == "verified")
        } else {
            text.contains(phrase)
        }
    })
}

fn has_evidence_tool_call(message: &Value) -> bool {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return false;
    };
    blocks.iter().any(|block| {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            return false;
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !SHELL_TOOL_HINTS.iter().any(|hint| name.contains(hint)) {
            return false;
        }
        let input = block.get("input");
        let command = input
            .and_then(|i| i.get("command").or_else(|| i.get("cmd")))
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| {
                input
                    .map(|i| i.to_string().to_ascii_lowercase())
                    .unwrap_or_default()
            });
        command_verifies(&command)
    })
}

/// Whether a shell command looks like it ran a test, build or lint. Token
/// matching, so `git checkout` is not a `check`.
fn command_verifies(command: &str) -> bool {
    let tokens: Vec<&str> = command
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|t| !t.is_empty())
        .collect();
    let has = |t: &str| tokens.contains(&t);
    [
        "test", "tests", "pytest", "rspec", "vitest", "jest", "tsc", "lint", "clippy", "build",
    ]
    .iter()
    .any(|t| has(t))
        || (has("cargo") && (has("check") || has("build")))
        || ((has("npm") || has("pnpm") || has("yarn")) && has("test"))
        || has("make")
        || has("gradle")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(" …");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(messages: Value) -> Value {
        json!({"model": "claude-x", "system": "you are an agent", "messages": messages})
    }

    #[test]
    fn keeps_the_newest_messages_within_budget() {
        let messages: Vec<Value> = (0..50)
            .map(|i| json!({"role": "user", "content": format!("message {i} {}", "x".repeat(500))}))
            .collect();
        let msg = build_user_message(&body(Value::Array(messages)), &[], &[], 2_000);
        assert!(msg.contains("message 49"));
        assert!(!msg.contains("message 0 "));
        assert!(msg.contains("earlier messages omitted"));
    }

    #[test]
    fn clips_long_tool_results_but_keeps_them() {
        let long = "z".repeat(10_000);
        let msg = build_user_message(
            &body(json!([
                {"role": "assistant", "content": [{"type": "tool_use", "name": "Bash", "input": {"command": "cat big"}}]},
                {"role": "user", "content": [{"type": "tool_result", "content": long}]},
            ])),
            &[],
            &[],
            30_000,
        );
        assert!(msg.contains("tool_use Bash"));
        assert!(msg.contains("tool_result:"));
        assert!(msg.contains('…'), "long result must be marked truncated");
        assert!(msg.len() < 10_000);
    }

    #[test]
    fn lists_delivered_topics() {
        let msg = build_user_message(
            &body(json!([{"role": "user", "content": "hi"}])),
            &[("unverified-tests".to_string(), 12)],
            &["n-plus-one".to_string()],
            30_000,
        );
        assert!(msg.contains("<previously_suggested>"));
        assert!(msg.contains("unverified-tests (12 steps ago)"));
        assert!(msg.contains("<already_addressed>"));
        assert!(msg.contains("- n-plus-one"));
    }

    #[test]
    fn flags_a_claim_without_a_test_call_in_the_turn() {
        let messages = vec![
            json!({"role": "user", "content": "fix the parser"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "Fixed the parser, all tests pass."}]}),
        ];
        let refs: Vec<&Value> = messages.iter().collect();
        let claims = unverified_claims(&refs);
        assert_eq!(claims.len(), 1);
        assert!(claims[0].contains("no test/build tool call"));
    }

    #[test]
    fn a_test_call_in_the_turn_clears_the_claim() {
        let messages = vec![
            json!({"role": "user", "content": "fix the parser"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "cargo test -p headroom-proxy"}},
            ]}),
            json!({"role": "user", "content": [{"type": "tool_result", "content": "ok"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "All tests pass."}]}),
        ];
        let refs: Vec<&Value> = messages.iter().collect();
        assert!(unverified_claims(&refs).is_empty());
    }

    #[test]
    fn a_checkout_or_a_file_read_is_not_verification() {
        let messages = vec![
            json!({"role": "user", "content": "look at it"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "git checkout main"}},
            ]}),
            json!({"role": "user", "content": [{"type": "tool_result", "content": "switched"}]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "name": "Read", "input": {"file_path": "check.rs"}},
            ]}),
            json!({"role": "user", "content": [{"type": "tool_result", "content": "fn main() {}"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "All tests pass now."}]}),
        ];
        let refs: Vec<&Value> = messages.iter().collect();
        assert_eq!(
            unverified_claims(&refs).len(),
            1,
            "a checkout and a file read are not test evidence"
        );
    }

    #[test]
    fn unverified_is_not_a_verified_claim() {
        let messages = vec![
            json!({"role": "user", "content": "what changed?"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "The result is still unverified."}]}),
        ];
        let refs: Vec<&Value> = messages.iter().collect();
        assert!(unverified_claims(&refs).is_empty());
    }

    #[test]
    fn a_claim_from_an_earlier_turn_is_checked_against_its_own_turn_only() {
        let messages = vec![
            json!({"role": "user", "content": "first task"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "it works"}]}),
            json!({"role": "user", "content": "second task"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "npm test"}},
            ]}),
        ];
        let refs: Vec<&Value> = messages.iter().collect();
        let claims = unverified_claims(&refs);
        assert_eq!(claims.len(), 1, "the first claim stays unverified");
        assert!(claims[0].contains("\"it works\""));
    }
}
