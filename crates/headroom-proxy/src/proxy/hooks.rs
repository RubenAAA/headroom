//! Turn hooks: provider mapping, response usage, and the request/response
//! hook runners with the model-call adapter they use.
//!
//! Moved out of `proxy.rs` without behavior change. `use super::*` keeps
//! the parent's items and imports in reach; the parent re-exports this
//! module, so callers keep their paths.

use super::*;
use headroom_core::tokenizer::Tokenizer;

// ─── Turn hooks ───────────────────────────────────────────────────────────

/// Provider label for a compressible endpoint, as `turn_hooks::TurnContext`
/// expects it.
pub(super) fn turn_hook_provider(endpoint: compression::CompressibleEndpoint) -> &'static str {
    match endpoint {
        compression::CompressibleEndpoint::AnthropicMessages => "anthropic",
        compression::CompressibleEndpoint::OpenAiChatCompletions
        | compression::CompressibleEndpoint::OpenAiResponses => "openai",
    }
}

/// Read `(input, output, cache_read, cache_write)` out of one upstream
/// response's `usage` block.
///
/// `provider` carries the same labels as `OutcomeContext::provider`
/// (`"anthropic"` / `"openai_responses"` / anything else = OpenAI chat), and
/// the three arms below mirror the outcome block's parsing exactly. They have
/// to: the total this feeds is added to a number that block read, and settled
/// against one it will read, so a different reading here would stop cancelling.
pub(super) fn response_usage(response: &serde_json::Value, provider: &str) -> (i64, i64, i64, i64) {
    let usage = response.get("usage");
    let get = |key: &str| -> i64 {
        usage
            .and_then(|u| u.get(key))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
    };
    let cached = |details: &str| -> i64 {
        usage
            .and_then(|u| u.get(details))
            .and_then(|d| d.get("cached_tokens"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
    };
    match provider {
        "anthropic" => (
            get("input_tokens"),
            get("output_tokens"),
            get("cache_read_input_tokens"),
            get("cache_creation_input_tokens"),
        ),
        "openai_responses" => (
            get("input_tokens"),
            get("output_tokens"),
            cached("input_tokens_details"),
            usage.and_then(super::responses_cache_write).unwrap_or(0),
        ),
        _ => (
            get("prompt_tokens"),
            get("completion_tokens"),
            cached("prompt_tokens_details"),
            0,
        ),
    }
}

/// Upstream calls a turn hook made that nothing else accounts for.
///
/// A hook that re-drives the model through `call_model` makes real, billed
/// requests. The outcome block reads exactly one response — whichever the hook
/// handed back — so every other upstream call on that turn is spend no surface
/// records. A tool-search reload is a whole extra model call; count only the
/// last one and the feature hides its own overhead behind the saving it claims.
///
/// The Python original matched the response the usage block would read by
/// object identity and dropped that one entry. Here [`record`](Self::record)
/// takes the running total of every real upstream response and
/// [`settle`](Self::settle) subtracts whatever the outcome block is about to
/// read, so the two always sum back to what the upstream actually billed —
/// including when a hook returns a response it synthesised rather than one it
/// was given, which upstream over-counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TurnHookUsage {
    /// Upstream calls beyond the one the outcome block reads. Zero on the
    /// common path, and zero unless a hook re-drove the model.
    pub(super) calls: i64,
    pub(super) input_tokens: i64,
    pub(super) output_tokens: i64,
    pub(super) cache_read_tokens: i64,
    pub(super) cache_write_tokens: i64,
}

impl TurnHookUsage {
    /// Note one real upstream response, the original included.
    pub(super) fn record(&mut self, response: &serde_json::Value, provider: &str) {
        let (input, output, cache_read, cache_write) = response_usage(response, provider);
        self.calls += 1;
        self.input_tokens += input;
        self.output_tokens += output;
        self.cache_read_tokens += cache_read;
        self.cache_write_tokens += cache_write;
    }

    /// Drop the contribution of the response the outcome block will read. What
    /// is left is the delta that block has to add.
    ///
    /// A hook is free to return a response carrying larger figures than
    /// anything upstream sent, so each component floors at zero: over-counting
    /// a bill beats under-counting it.
    pub(super) fn settle(&mut self, read: &serde_json::Value, provider: &str) {
        let (input, output, cache_read, cache_write) = response_usage(read, provider);
        self.calls = (self.calls - 1).max(0);
        self.input_tokens = (self.input_tokens - input).max(0);
        self.output_tokens = (self.output_tokens - output).max(0);
        self.cache_read_tokens = (self.cache_read_tokens - cache_read).max(0);
        self.cache_write_tokens = (self.cache_write_tokens - cache_write).max(0);
    }

    /// True when there is nothing extra to account for.
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Pre-send `on_request` seam. Parses the outbound body, lets registered hooks
/// inspect/mutate `messages`/`tools`, and re-serializes only if a hook changed
/// them. Returns the body unchanged on any parse/serialize failure, plus the
/// signed tool-schema delta, tokens before minus after (measured on the final
/// tools object, so in-place shrinks count; negative when a hook added a
/// tool). [`book_hook_tool_delta`] books it. The per-hook message deltas are
/// returned too (positive = removed); [`book_hook_message_delta`] books those.
/// Callers MUST gate on a non-empty registry so the empty-registry path is a
/// byte-identical no-op (this fn re-serializes and would perturb bytes).
///
/// `booked_deferred_tokens` is the `tool_search_deferred_tokens` credit
/// already booked for this request. When a hook un-defers some of those
/// tools, the last value is the lowered credit to book instead (upstream
/// f8212a39); `None` leaves the tags alone.
/// Where `TurnContext::system` was read from, so a hook's rewrite can be
/// written back to the same slot (upstream 3a9f05c40).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemSlot {
    /// Anthropic top-level `system`.
    Anthropic,
    /// Responses `instructions`.
    ResponsesInstructions,
    /// Responses `input[i]`, a leading system/developer item.
    ResponsesInputItem(usize),
}

/// Read the request's system prompt and where it lives.
///
/// Anthropic keeps it in a top-level `system` field; on the Responses path it
/// is `instructions` or a leading system/developer input item, and on a
/// continuation (`previous_response_id`) that item is a turn-level note, not
/// the client's prompt, so it is not read.
fn read_system(parsed: &serde_json::Value) -> (serde_json::Value, Option<SystemSlot>) {
    if let Some(system) = parsed.get("system") {
        return (system.clone(), Some(SystemSlot::Anthropic));
    }
    if let Some(instructions) = parsed.get("instructions") {
        return (
            instructions.clone(),
            Some(SystemSlot::ResponsesInstructions),
        );
    }
    if parsed.get("previous_response_id").is_none()
        && let Some(first) = parsed
            .get("input")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
        && matches!(
            first.get("role").and_then(|r| r.as_str()),
            Some("system" | "developer")
        )
    {
        return (
            first
                .get("content")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            Some(SystemSlot::ResponsesInputItem(0)),
        );
    }
    (serde_json::Value::Null, None)
}

/// Write a hook's system prompt back to the slot it came from.
fn write_system(
    parsed: &mut serde_json::Value,
    slot: Option<SystemSlot>,
    system: &serde_json::Value,
) {
    let Some(obj) = parsed.as_object_mut() else {
        return;
    };
    match slot {
        Some(SystemSlot::Anthropic) => {
            if system.is_null() {
                obj.remove("system");
            } else {
                obj.insert("system".to_string(), system.clone());
            }
        }
        Some(SystemSlot::ResponsesInstructions) => {
            if system.is_null() {
                obj.remove("instructions");
            } else {
                obj.insert("instructions".to_string(), system.clone());
            }
        }
        Some(SystemSlot::ResponsesInputItem(i)) => {
            let Some(items) = obj.get_mut("input").and_then(|v| v.as_array_mut()) else {
                return;
            };
            if system.is_null() {
                if i < items.len() {
                    items.remove(i);
                }
            } else if let Some(item) = items.get_mut(i).and_then(|item| item.as_object_mut()) {
                item.insert("content".to_string(), system.clone());
            }
        }
        None => {}
    }
}

pub(crate) fn apply_request_hooks(
    body: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    request_id: &str,
    booked_deferred_tokens: Option<i64>,
) -> (
    bytes::Bytes,
    i64,
    Vec<crate::turn_hooks::HookTokenDelta>,
    Option<DeferredCredit>,
) {
    let mut parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (body, 0, Vec::new(), None),
    };
    let model = parsed
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown")
        .to_string();
    let messages = parsed
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let tools = parsed.get("tools").cloned();
    // The system prompt is a live value too: a hook may rewrite or replace it,
    // and its delta is booked with the message deltas.
    let (system, system_slot) = read_system(&parsed);
    // The booked credit leaves out tools the transcript already loaded, so
    // the reconcile must too.
    let loaded = crate::tool_search_deferral::loaded_tool_names(&messages);

    // A hook may shrink the tool array either by replacing it or in place,
    // so the baseline is counted BEFORE the hooks run and the saving off the
    // FINAL tools object. Deferral-shaped (removes schemas counting never
    // saw), hence a tag rather than a fold — mirrors upstream
    // `handlers/anthropic.py` + the OpenAI chat path.
    let tok = headroom_core::tokenizer::get_tokenizer(&model);
    // The hook chain counts the same history once per hook; memoize exact
    // counts within this request (upstream 3a9f05c40's `hook_token_counts`).
    let memo = headroom_core::tokenizer::MemoizingTokenizer::new(&*tok);
    let count_value = |v: &serde_json::Value| -> i64 {
        serde_json::to_string(v)
            .map(|s| memo.count_text(&s) as i64)
            .unwrap_or(0)
    };
    // Upstream f8212a39: deferral has its own credit
    // (`tool_search_deferred_tokens`), so the flag itself is not measured.
    // Otherwise un-deferring a tool shortens the JSON by the flag text and
    // books a saving although the bill goes up.
    let count_tools = |t: &Option<serde_json::Value>| -> i64 {
        t.as_ref()
            .map_or(0, |v| count_value(&without_deferral_flags(v)))
    };
    let count_messages = |messages: &[serde_json::Value]| -> Option<i64> {
        Some(memo.count_messages(messages) as i64)
    };
    // Counted as one message on the same scale as the message delta; empty
    // values cost nothing (upstream `count_system_tokens`).
    let count_system = |system: &serde_json::Value| -> Option<i64> {
        if system.is_null()
            || system.as_str().is_some_and(str::is_empty)
            || system.as_array().is_some_and(Vec::is_empty)
        {
            return Some(0);
        }
        Some(
            memo.count_messages(&[serde_json::json!({"role": "system", "content": system})]) as i64,
        )
    };
    let counters = crate::turn_hooks::HookTokenCounters {
        messages: &count_messages,
        system: &count_system,
    };

    let mut ctx = crate::turn_hooks::TurnContext {
        provider: turn_hook_provider(endpoint).to_string(),
        model,
        messages,
        tools,
        config: None,
        system: system.clone(),
    };
    let tools_before = count_tools(&ctx.tools);
    let deferred_before = booked_deferred_tokens.map(|_| deferred_by_name(ctx.tools.as_ref()));
    let hook_deltas = crate::turn_hooks::run_request_hooks(&mut ctx, Some(&counters));
    let tools_delta = tools_before.saturating_sub(count_tools(&ctx.tools));
    if ctx.system != system {
        write_system(&mut parsed, system_slot, &ctx.system);
    }
    let deferred_credit =
        booked_deferred_tokens
            .zip(deferred_before)
            .and_then(|(booked, before)| {
                let after = deferred_by_name(ctx.tools.as_ref());
                let credited = before
                    .iter()
                    .filter(|(name, _)| !loaded.contains(*name))
                    .map(|(name, tool)| (name.clone(), tool.clone()))
                    .collect();
                let tokens = reconcile_deferred_tokens(booked, &credited, &after, &count_value)?;
                let tools = before.keys().filter(|n| after.contains_key(*n)).count();
                Some(DeferredCredit { tokens, tools })
            });

    // Write mutated messages/tools back onto the body.
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert(
            "messages".to_string(),
            serde_json::Value::Array(ctx.messages),
        );
        match ctx.tools {
            Some(t) => {
                obj.insert("tools".to_string(), t);
            }
            None => {
                obj.remove("tools");
            }
        }
    }
    match serde_json::to_vec(&parsed) {
        Ok(v) => (
            bytes::Bytes::from(v),
            tools_delta,
            hook_deltas,
            deferred_credit,
        ),
        Err(e) => {
            tracing::warn!(event = "turn_hooks_reserialize_failed", request_id = %request_id, error = %e, "turn hooks: re-serialize failed; forwarding original body");
            (body, 0, Vec::new(), None)
        }
    }
}

/// Book a hook's tool delta from [`apply_request_hooks`].
///
/// Shrinkage is deferral-shaped (removes schemas counting never saw), so it
/// lands on the `turn_hook_tools_saved_tokens` tag, additive to
/// `tokens_saved`. Growth is a tool sent on every request, so it comes off
/// `tokens_saved` (upstream 85520c294); before, it was dropped and a hook that
/// added a search tool booked the fold alone.
pub(super) fn book_hook_tool_delta(ctx: &mut OutcomeContext, tools_delta: i64) {
    if tools_delta > 0 {
        let entry = ctx
            .tags
            .entry("turn_hook_tools_saved_tokens".to_string())
            .or_insert_with(|| "0".to_string());
        *entry = entry
            .parse::<i64>()
            .unwrap_or(0)
            .saturating_add(tools_delta)
            .to_string();
        ctx.transforms_applied
            .push(format!("turn_hook:tools:{tools_delta}tok"));
    } else if tools_delta < 0 {
        ctx.tokens_saved = ctx.tokens_saved.saturating_add(tools_delta).max(0);
    }
}

/// Book one hook's net message+system delta from [`apply_request_hooks`].
///
/// A fold is a real prompt reduction, so a saving adds to `tokens_saved` and
/// names the hook. Growth is sent on every request after, so it comes off
/// `tokens_saved` like tool growth (upstream 3a9f05c40 nets a hook's deltas
/// and books only positive nets; booking both sides signed leaves the total
/// identical).
pub(super) fn book_hook_token_delta(
    ctx: &mut OutcomeContext,
    delta: &crate::turn_hooks::HookTokenDelta,
) {
    let net = delta.net();
    if net > 0 {
        ctx.tokens_saved = ctx.tokens_saved.saturating_add(net);
        ctx.transforms_applied
            .push(format!("turn_hook:{}:{net}tok", delta.hook));
    } else if net < 0 {
        ctx.tokens_saved = ctx.tokens_saved.saturating_add(net).max(0);
    }
}

/// The deferral credit after a hook un-deferred some tools: the lowered
/// `tool_search_deferred_tokens` and the count of tools still deferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeferredCredit {
    pub tokens: i64,
    pub tools: usize,
}

/// The tool array with every `defer_loading` key dropped, as it is measured
/// for a hook's tool delta.
fn without_deferral_flags(tools: &serde_json::Value) -> serde_json::Value {
    let Some(arr) = tools.as_array() else {
        return tools.clone();
    };
    serde_json::Value::Array(
        arr.iter()
            .map(|t| {
                let mut t = t.clone();
                if let Some(obj) = t.as_object_mut() {
                    obj.remove("defer_loading");
                }
                t
            })
            .collect(),
    )
}

/// Deferred tools (`defer_loading: true`) keyed by name.
fn deferred_by_name(
    tools: Option<&serde_json::Value>,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    tools
        .and_then(|t| t.as_array())
        .into_iter()
        .flatten()
        .filter(|t| t.get("defer_loading").and_then(|d| d.as_bool()) == Some(true))
        .filter_map(|t| Some((t.get("name")?.as_str()?.to_string(), t.clone())))
        .collect()
}

/// Cap the deferral credit at the booked tools still deferred after the
/// hooks. A tool a hook un-deferred is billed, so its share goes. Each tool
/// still deferred counts at the smaller of its booked and final schema, so
/// growing one schema cannot keep another's credit alive, and a schema a
/// hook shortened (already booked as the hook's own saving) is not credited
/// twice. Only ever lowers: `None` when nothing is released.
fn reconcile_deferred_tokens(
    booked: i64,
    before: &std::collections::BTreeMap<String, serde_json::Value>,
    after: &std::collections::BTreeMap<String, serde_json::Value>,
    count: &dyn Fn(&serde_json::Value) -> i64,
) -> Option<i64> {
    let one = |t: &serde_json::Value| count(&serde_json::Value::Array(vec![t.clone()]));
    let kept: Vec<serde_json::Value> = before
        .iter()
        .filter_map(|(name, booked_schema)| {
            let now = after.get(name)?;
            Some(
                if one(now) < one(booked_schema) {
                    now
                } else {
                    booked_schema
                }
                .clone(),
            )
        })
        .collect();
    let measured = if kept.is_empty() {
        0
    } else {
        count(&serde_json::Value::Array(kept))
    };
    (measured < booked).then_some(measured)
}

/// `call_model` implementation for turn hooks: re-drives the upstream model via
/// the same buffered POST path the CCR continuation loop uses. Built from the
/// original request body (used as a template — its `messages` array is replaced
/// with whatever the hook passes) plus the live upstream url/client/headers.
pub(super) struct ProxyCallModel {
    pub(super) template: serde_json::Value,
    pub(super) upstream_url: url::Url,
    pub(super) client: reqwest::Client,
    pub(super) headers: http::HeaderMap,
    pub(super) request_id: String,
    /// Usage of every re-drive made through this handle. Shared with
    /// `apply_response_hooks`, and behind a lock because `CallModel::call`
    /// only has `&self`.
    pub(super) usage: Arc<std::sync::Mutex<TurnHookUsage>>,
    /// Provider label for reading those responses' `usage` blocks.
    pub(super) usage_provider: String,
}

impl ProxyCallModel {
    /// Note one re-drive's usage. Only the calls that came back with a body
    /// count: a request that never left, or died on the wire, was not billed.
    pub(super) fn record(&self, response: &serde_json::Value) {
        self.usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(response, &self.usage_provider);
    }
}

#[async_trait::async_trait]
impl crate::turn_hooks::CallModel for ProxyCallModel {
    async fn call(&self, messages: Vec<serde_json::Value>) -> serde_json::Value {
        let mut body = self.template.clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert("messages".to_string(), serde_json::Value::Array(messages));
        }
        let body_bytes = match serde_json::to_vec(&body) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(event = "turn_hooks_call_model_serialize_failed", request_id = %self.request_id, error = %e, "turn hooks call_model: serialize failed");
                return serde_json::Value::Null;
            }
        };
        let resp = self
            .client
            .post(self.upstream_url.clone())
            .headers(self.headers.clone())
            .body(body_bytes)
            .send()
            .await;
        match resp {
            // An error envelope parses as JSON too; handed to a hook as the
            // re-drive's answer, it went back to the client as a 200.
            Ok(r) if !r.status().is_success() => {
                tracing::warn!(event = "turn_hooks_call_model_status_failed", request_id = %self.request_id, status = r.status().as_u16(), "turn hooks call_model: upstream returned a non-success status");
                serde_json::Value::Null
            }
            Ok(r) => match r.bytes().await {
                Ok(bytes) => {
                    let parsed: serde_json::Value =
                        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                    self.record(&parsed);
                    parsed
                }
                Err(e) => {
                    tracing::warn!(event = "turn_hooks_call_model_read_failed", request_id = %self.request_id, error = %e, "turn hooks call_model: read body failed");
                    serde_json::Value::Null
                }
            },
            Err(e) => {
                tracing::warn!(event = "turn_hooks_call_model_upstream_failed", request_id = %self.request_id, error = %e, "turn hooks call_model: upstream request failed");
                serde_json::Value::Null
            }
        }
    }
}

/// Post-response `on_response` seam. Runs registered hooks over the buffered
/// upstream response, giving them a `call_model` that re-drives this same turn.
/// Returns the (possibly replaced) body bytes, unchanged on parse failure,
/// along with the usage of any upstream call the caller's outcome block will
/// not see. Callers MUST gate on a non-empty registry (byte-identical no-op).
///
/// `provider` is the hook-facing label (`"anthropic"` / `"openai"`);
/// `usage_provider` is the finer one the outcome block parses `usage` by.
#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_response_hooks(
    body_bytes: bytes::Bytes,
    original_request: &bytes::Bytes,
    provider: &str,
    usage_provider: &str,
    upstream_url: &url::Url,
    client: &reqwest::Client,
    headers: &http::HeaderMap,
    request_id: &str,
) -> (bytes::Bytes, TurnHookUsage) {
    let response: serde_json::Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => return (body_bytes, TurnHookUsage::default()),
    };
    let template: serde_json::Value = match serde_json::from_slice(original_request) {
        Ok(v) => v,
        Err(_) => return (body_bytes, TurnHookUsage::default()),
    };
    let model = template
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown")
        .to_string();
    let messages = template
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let tools = template.get("tools").cloned();

    let ctx = crate::turn_hooks::TurnContext {
        provider: provider.to_string(),
        model,
        messages,
        tools,
        config: None,
        system: read_system(&template).0,
    };
    // The call we already made counts too: if a hook replaces the response,
    // this original is the one nobody else will read.
    let usage = Arc::new(std::sync::Mutex::new(TurnHookUsage::default()));
    usage
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(&response, usage_provider);

    let call_model = ProxyCallModel {
        template,
        upstream_url: upstream_url.clone(),
        client: client.clone(),
        headers: headers.clone(),
        request_id: request_id.to_string(),
        usage: Arc::clone(&usage),
        usage_provider: usage_provider.to_string(),
    };
    let out = crate::turn_hooks::run_response_hooks(&ctx, response, &call_model).await;
    // A hook that hands back a failed re-drive hands back `Null`; keep the
    // response we have rather than send the client a 200 with no body.
    let out = if out.is_null() {
        serde_json::from_slice(&body_bytes).unwrap_or(out)
    } else {
        out
    };
    let mut hook_usage = *usage.lock().unwrap_or_else(|e| e.into_inner());

    // Settle against the body the caller will actually go on to read, which on
    // a serialize failure is still the original response.
    let (final_bytes, final_response) = match serde_json::to_vec(&out) {
        Ok(v) => (bytes::Bytes::from(v), out),
        Err(_) => {
            let original = serde_json::from_slice(&body_bytes).unwrap_or(serde_json::Value::Null);
            (body_bytes, original)
        }
    };
    hook_usage.settle(&final_response, usage_provider);
    (final_bytes, hook_usage)
}

#[cfg(test)]
mod redrive_status_tests {
    use super::*;
    use crate::turn_hooks::CallModel;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// An upstream error envelope is not a re-drive result: handed to a hook,
    /// it went back to the client as a 200.
    #[tokio::test]
    async fn a_non_success_redrive_is_a_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(529).set_body_json(serde_json::json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "Overloaded"}
            })))
            .mount(&server)
            .await;

        let usage = Arc::new(std::sync::Mutex::new(TurnHookUsage::default()));
        let call_model = ProxyCallModel {
            template: serde_json::json!({"model": "claude-x", "messages": []}),
            upstream_url: format!("{}/v1/messages", server.uri()).parse().unwrap(),
            client: reqwest::Client::new(),
            headers: http::HeaderMap::new(),
            request_id: "req-hook".to_string(),
            usage: Arc::clone(&usage),
            usage_provider: "anthropic".to_string(),
        };

        assert!(call_model.call(vec![]).await.is_null());
        assert!(usage.lock().unwrap().is_empty());
    }
}
