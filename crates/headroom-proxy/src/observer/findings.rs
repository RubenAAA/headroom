//! Parsing and normalizing what the observer model answers.
//!
//! The model is asked for a line-oriented format (`learn: ...`, `ack: ...`)
//! rather than JSON: a review answer is prose-shaped, and a lenient line
//! parser keeps a good finding when the model decorates it with a heading
//! or a bullet. Anything unrecognized is dropped, so a chatty answer can
//! never turn into a bogus note.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much the finding matters. Drives ordering and the note label.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    #[default]
    Medium,
    High,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" | "critical" | "blocker" => Self::High,
            "low" | "minor" | "nit" => Self::Low,
            _ => Self::Medium,
        }
    }
}

/// One thing worth telling the main agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    /// Stable kebab-case identity, used for dedupe and acknowledgements.
    pub topic: String,
    pub note: String,
}

/// Everything one observer answer carried.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObserverOutput {
    pub findings: Vec<Finding>,
    /// Topics from earlier notes the conversation has addressed.
    pub acks: Vec<String>,
}

/// Longest note kept. A nudge, not a review essay.
const MAX_NOTE_CHARS: usize = 600;

/// Parse the observer's answer leniently.
///
/// Accepted shapes, one per line, case-insensitive on the tag:
///
/// ```text
/// learn: none
/// learn: high | unverified-tests | You said the suite passes, but no test run appears after the edit.
/// ack: unverified-tests
/// ```
pub fn parse_output(text: &str) -> ObserverOutput {
    let mut out = ObserverOutput::default();
    for raw in text.lines() {
        let line = raw
            .trim()
            .trim_start_matches(['-', '*', '`', ' ', '#'])
            .trim();
        let Some((tag, rest)) = line.split_once(':') else {
            continue;
        };
        match tag.trim().to_ascii_lowercase().as_str() {
            "learn" => {
                if let Some(finding) = parse_learn(rest) {
                    out.findings.push(finding);
                }
            }
            "ack" | "acknowledge" => {
                let topic = topic_slug(rest);
                if !topic.is_empty() {
                    out.acks.push(topic);
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_learn(rest: &str) -> Option<Finding> {
    let rest = rest.trim();
    if rest.is_empty() || rest.to_ascii_lowercase().starts_with("none") {
        return None;
    }
    let parts: Vec<&str> = rest.split('|').map(str::trim).collect();
    // `split` always yields at least one part.
    let (severity, topic, note) = if parts.len() >= 3 {
        (
            Severity::parse(parts[0]),
            topic_slug(parts[1]),
            parts[2..].join(" | "),
        )
    } else if parts.len() == 2 {
        (
            Severity::parse(parts[0]),
            topic_slug(parts[1]),
            parts[1].to_string(),
        )
    } else {
        (Severity::Medium, topic_slug(parts[0]), parts[0].to_string())
    };
    if note.is_empty() {
        return None;
    }
    let topic = if topic.is_empty() {
        topic_slug(&note)
    } else {
        topic
    };
    Some(Finding {
        severity,
        topic,
        note: clip(&note, MAX_NOTE_CHARS),
    })
}

/// Kebab-case identity from free text: lowercase alphanumerics, single
/// dashes, at most 48 characters.
pub fn topic_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(" …");
    out
}

/// Whether a failed tool result arrived at or after message `start`: an
/// important event that may justify checking before the interval.
///
/// Only new messages count. An error still sitting in recent history would
/// otherwise re-arm the early check every two steps and defeat both the
/// interval and the ignored-suggestion backoff.
pub fn has_error_tool_result_since(body: &Value, start: usize) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().skip(start).any(|m| {
        m.get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_result")
                        && b.get("is_error").and_then(Value::as_bool) == Some(true)
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_is_the_common_answer() {
        assert_eq!(parse_output("learn: none"), ObserverOutput::default());
        assert_eq!(parse_output("learn: NONE\n"), ObserverOutput::default());
    }

    #[test]
    fn parses_severity_topic_and_note() {
        let out = parse_output(
            "Here is what I think:\nlearn: high | unverified-tests | You said the suite passes, but no test run appears after the edit.",
        );
        assert_eq!(out.findings.len(), 1);
        let f = &out.findings[0];
        assert_eq!(f.severity, Severity::High);
        assert_eq!(f.topic, "unverified-tests");
        assert!(f.note.starts_with("You said the suite passes"));
    }

    #[test]
    fn note_may_contain_pipes() {
        let out =
            parse_output("learn: low | docs | The table header says a | b but the code uses or.");
        assert_eq!(
            out.findings[0].note,
            "The table header says a | b but the code uses or."
        );
    }

    #[test]
    fn missing_fields_still_produce_a_finding() {
        let out = parse_output("learn: The migration has no rollback path.");
        assert_eq!(out.findings.len(), 1);
        assert_eq!(out.findings[0].severity, Severity::Medium);
        assert_eq!(out.findings[0].topic, "the-migration-has-no-rollback-path");
    }

    #[test]
    fn acks_are_slugs() {
        let out = parse_output("ack: Unverified Tests\nack: n-plus-one");
        assert_eq!(out.acks, vec!["unverified-tests", "n-plus-one"]);
    }

    #[test]
    fn prose_without_tags_is_dropped() {
        assert_eq!(
            parse_output("Looks fine to me overall."),
            ObserverOutput::default()
        );
    }

    #[test]
    fn slug_is_bounded_and_clean() {
        assert_eq!(
            topic_slug("  Missing Rollback / path!! "),
            "missing-rollback-path"
        );
        let long = topic_slug(&"a".repeat(100));
        assert_eq!(long.len(), 48);
    }

    #[test]
    fn error_tool_result_is_seen() {
        let body = serde_json::json!({
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "name": "Bash", "input": {"command": "cargo test"}}]},
                {"role": "user", "content": [{"type": "tool_result", "is_error": true, "content": "failed"}]},
            ],
        });
        assert!(has_error_tool_result_since(&body, 0));
        let ok = serde_json::json!({
            "messages": [{"role": "user", "content": [{"type": "tool_result", "content": "ok"}]}],
        });
        assert!(!has_error_tool_result_since(&ok, 0));
        // The error is old history: not an event for this turn.
        assert!(!has_error_tool_result_since(&body, 2));
    }
}
