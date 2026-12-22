//! Turn hooks — observe and optionally re-drive a single model turn.
//!
//! A *turn hook* wraps the proxy's buffered upstream call: it sees the outbound
//! request and the model's response, and may call the model again (via
//! `call_model`) to return a *replacement* response — transparently to the
//! client. That covers a range of turn-level behaviors an extension might want:
//! resolving an injected tool call, enforcing a guardrail, retrying on a bad
//! response, serving a cached answer, or running a small model→proxy→model loop
//! before handing back the final answer.
//!
//! This module is **inert unless a hook is registered**: the runner helpers
//! return their input unchanged, so with no hooks the proxy behaves exactly as
//! if this module did not exist. Hooks must never take the proxy down — a hook
//! that panics is logged and skipped.
//!
//! Ports `headroom/proxy/turn_hooks.py` (commit ec950f7e / #1891, #1896).

use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use serde_json::Value;

/// Re-drive the model with a message list; returns the provider's response JSON.
///
/// The exact message/response shapes are provider-native (Anthropic / OpenAI /
/// Google), matching whatever the surrounding handler already works with. This
/// is the same proxy-internal re-call path the buffered handler uses for its
/// CCR continuation loop, exposed to hooks.
#[async_trait]
pub trait CallModel: Send + Sync {
    async fn call(&self, messages: Vec<Value>) -> Value;
}

/// The request side of one model turn, as the proxy forwards it upstream.
///
/// `tools` and `messages` are the live values the handler is about to send (or
/// just sent); a hook's `on_request` may mutate them in place.
#[derive(Debug, Clone)]
pub struct TurnContext {
    /// `"anthropic" | "openai" | "google" | ...`
    pub provider: String,
    pub model: String,
    pub messages: Vec<Value>,
    /// Provider-native tools value (array, or `None`).
    pub tools: Option<Value>,
    /// Provider-native, untyped extra config carried alongside the turn.
    pub config: Option<Value>,
    /// The request's system prompt: Anthropic's top-level `system` (a string
    /// or `text` blocks), or on the Responses path `instructions` or a
    /// leading system/developer input item; `Null` elsewhere. A hook may
    /// rewrite it in place or replace it, and the handler forwards the result;
    /// the runner books its token delta with the message deltas. It comes
    /// before the messages in the cache key, so a rewrite must be
    /// deterministic.
    pub system: Value,
}

impl TurnContext {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        messages: Vec<Value>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            messages,
            tools: None,
            config: None,
            system: Value::Null,
        }
    }
}

/// Token counts a hook's request before and after it runs, so the runner can
/// book what a hook removed. Closures keep this module independent of the
/// tokenizer; a `None` count means counting failed and that hook's delta is
/// left unbooked, never the hook unrun (upstream 3a9f05c40).
pub struct HookTokenCounters<'a> {
    pub messages: &'a dyn Fn(&[Value]) -> Option<i64>,
    /// Tokens of the system prompt, counted on the messages scale.
    pub system: &'a dyn Fn(&Value) -> Option<i64>,
}

/// Signed token change from one hook: positive means the hook removed tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookTokenDelta {
    pub hook: String,
    pub messages: i64,
    pub system: i64,
}

impl HookTokenDelta {
    /// Net prompt reduction, the amount booked.
    pub fn net(&self) -> i64 {
        self.messages + self.system
    }
}

/// A registered turn observer. Both methods are optional (a hook may override
/// either); the defaults are no-ops.
#[async_trait]
pub trait TurnHook: Send + Sync {
    /// A stable name used in log lines.
    fn name(&self) -> &str;

    /// Inspect / mutate `ctx` (e.g. `ctx.tools`) before it goes upstream.
    fn on_request(&self, _ctx: &mut TurnContext) {}

    /// Return a replacement response, or `None` to leave it unchanged.
    ///
    /// May call `call_model.call(messages)` to re-drive the model (e.g. to
    /// resolve an injected tool call), looping as needed before returning the
    /// final response.
    async fn on_response(
        &self,
        _ctx: &TurnContext,
        _response: &Value,
        _call_model: &dyn CallModel,
    ) -> Option<Value> {
        None
    }
}

// ─── Registry ────────────────────────────────────────────────────────────
//
// Mirrors the module-level registry convention already used by
// `interceptors::base::INTERCEPTORS` (a `LazyLock<Mutex<Vec<..>>>`).

static HOOKS: LazyLock<Mutex<Vec<Arc<dyn TurnHook>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn lock() -> std::sync::MutexGuard<'static, Vec<Arc<dyn TurnHook>>> {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Register a hook. Called by an extension's install path.
pub fn register_turn_hook(hook: Arc<dyn TurnHook>) {
    tracing::info!(hook = %hook.name(), "registered turn hook");
    lock().push(hook);
}

/// Snapshot of the registered hooks.
pub fn registered_turn_hooks() -> Vec<Arc<dyn TurnHook>> {
    lock().clone()
}

/// Test/reset helper.
pub fn clear_turn_hooks() {
    lock().clear();
}

// ─── Runners ─────────────────────────────────────────────────────────────

/// Run every hook's `on_request`, reporting each hook's message-token delta.
///
/// Inert when none are registered; a hook that panics is logged and skipped so
/// it can never take the proxy down. With `counters`, a successful post-hook
/// measurement is the next hook's baseline, so a chain that leaves the
/// history alone counts it once; a panic or a failed count forces a fresh
/// baseline. Deltas are signed (positive = removed) and are not netted here:
/// the caller books savings and growth with [`crate::proxy::book_hook_token_delta`].
pub fn run_request_hooks(
    ctx: &mut TurnContext,
    counters: Option<&HookTokenCounters<'_>>,
) -> Vec<HookTokenDelta> {
    let hooks = registered_turn_hooks();
    let mut deltas = Vec::new();
    let mut after_messages: Option<i64> = None;
    let mut after_system: Option<i64> = None;
    for hook in &hooks {
        let before_messages = match counters {
            Some(c) => after_messages
                .take()
                .or_else(|| (c.messages)(&ctx.messages)),
            None => None,
        };
        let before_system = match counters {
            Some(c) => after_system.take().or_else(|| (c.system)(&ctx.system)),
            None => None,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook.on_request(ctx);
        }));
        if result.is_err() {
            tracing::error!(event = "turn_hook_on_request_panicked", hook = %hook.name(), "turn hook on_request panicked; skipped");
            // The request may be half-mutated: book nothing and force a fresh
            // baseline for the next hook.
            continue;
        }
        if let Some(c) = counters {
            let after_msg = (c.messages)(&ctx.messages);
            let after_sys = (c.system)(&ctx.system);
            let mut delta = HookTokenDelta {
                hook: hook.name().to_string(),
                messages: 0,
                system: 0,
            };
            if let (Some(before), Some(after)) = (before_messages, after_msg) {
                delta.messages = before - after;
            }
            if let (Some(before), Some(after)) = (before_system, after_sys) {
                delta.system = before - after;
            }
            deltas.push(delta);
            // Only a successful measurement may seed the next baseline.
            after_messages = after_msg;
            after_system = after_sys;
        }
    }
    deltas
}

/// Run every hook's `on_response`, chaining any replacements.
///
/// Returns the (possibly replaced) response. Inert when no hooks are registered
/// (returns `response` unchanged); a hook that panics is logged and skipped.
pub async fn run_response_hooks(
    ctx: &TurnContext,
    response: Value,
    call_model: &dyn CallModel,
) -> Value {
    use futures::FutureExt;

    let hooks = registered_turn_hooks();
    let mut current = response;
    for hook in &hooks {
        let fut = std::panic::AssertUnwindSafe(hook.on_response(ctx, &current, call_model));
        match fut.catch_unwind().await {
            Ok(Some(replacement)) => current = replacement,
            Ok(None) => {}
            Err(_) => {
                tracing::error!(event = "turn_hook_on_response_panicked", hook = %hook.name(), "turn hook on_response panicked; skipped");
            }
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The registry is process-global; serialize tests that touch it. An
    // async lock, since async tests hold the guard across `.await`; sync
    // tests take it with `blocking_lock`.
    static REGISTRY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn ctx() -> TurnContext {
        TurnContext::new("anthropic", "claude-x", vec![])
    }

    /// A `call_model` that must never be invoked.
    struct NoopCallModel;
    #[async_trait]
    impl CallModel for NoopCallModel {
        async fn call(&self, _messages: Vec<Value>) -> Value {
            panic!("call_model must not be invoked when no hook re-drives");
        }
    }

    // ── inert-when-empty (the load-bearing guarantee) ──────────────────

    #[test]
    fn request_runner_inert_when_empty() {
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();
        assert!(registered_turn_hooks().is_empty());
        let mut c = ctx();
        c.tools = Some(serde_json::json!([{"name": "a"}]));
        let before = c.tools.clone();
        run_request_hooks(&mut c, None);
        assert_eq!(c.tools, before);
    }

    #[tokio::test]
    async fn response_runner_returns_input_unchanged_when_empty() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();
        let resp = serde_json::json!({"id": "orig", "content": []});
        let out = run_response_hooks(&ctx(), resp.clone(), &NoopCallModel).await;
        assert_eq!(out, resp);
    }

    // ── on_request mutation ────────────────────────────────────────────

    #[test]
    fn on_request_may_mutate_ctx() {
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct Shrink;
        impl TurnHook for Shrink {
            fn name(&self) -> &str {
                "shrink"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                if let Some(Value::Array(tools)) = &mut ctx.tools {
                    tools.retain(|t| t.get("name").and_then(Value::as_str) != Some("drop_me"));
                }
            }
        }

        register_turn_hook(Arc::new(Shrink));
        let mut c = ctx();
        c.tools = Some(serde_json::json!([{"name": "keep"}, {"name": "drop_me"}]));
        run_request_hooks(&mut c, None);
        assert_eq!(c.tools, Some(serde_json::json!([{"name": "keep"}])));
        clear_turn_hooks();
    }

    #[test]
    fn request_runner_reports_per_hook_message_deltas_and_reuses_the_baseline() {
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct DropOne;
        impl TurnHook for DropOne {
            fn name(&self) -> &str {
                "drop_one"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                ctx.messages.pop();
            }
        }
        struct Noop;
        impl TurnHook for Noop {
            fn name(&self) -> &str {
                "noop"
            }
        }
        struct ClearSystem;
        impl TurnHook for ClearSystem {
            fn name(&self) -> &str {
                "clear_system"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                ctx.system = Value::Null;
            }
        }

        register_turn_hook(Arc::new(DropOne));
        register_turn_hook(Arc::new(Noop));
        register_turn_hook(Arc::new(ClearSystem));
        let mut c = ctx();
        c.messages = vec![
            serde_json::json!({"role": "user", "content": "a"}),
            serde_json::json!({"role": "assistant", "content": "b"}),
        ];
        c.system = serde_json::json!("a system prompt");
        let message_calls = AtomicUsize::new(0);
        let count_messages = |messages: &[Value]| {
            message_calls.fetch_add(1, Ordering::SeqCst);
            Some((messages.len() * 10) as i64)
        };
        let system_calls = AtomicUsize::new(0);
        let count_system = |system: &Value| {
            system_calls.fetch_add(1, Ordering::SeqCst);
            Some(if system.is_null() { 0 } else { 7 })
        };
        let counters = HookTokenCounters {
            messages: &count_messages,
            system: &count_system,
        };
        let deltas = run_request_hooks(&mut c, Some(&counters));
        assert_eq!(
            deltas,
            vec![
                HookTokenDelta {
                    hook: "drop_one".to_string(),
                    messages: 10,
                    system: 0,
                },
                HookTokenDelta {
                    hook: "noop".to_string(),
                    messages: 0,
                    system: 0,
                },
                HookTokenDelta {
                    hook: "clear_system".to_string(),
                    messages: 0,
                    system: 7,
                },
            ]
        );
        // Baseline then one count after each hook: every hook's "before" is
        // the previous hook's "after", not a fresh count.
        assert_eq!(message_calls.load(Ordering::SeqCst), 4);
        assert_eq!(system_calls.load(Ordering::SeqCst), 4);
        clear_turn_hooks();
    }

    // ── request-seam tool-shrink attribution ──────────────────────────
    #[test]
    fn apply_request_hooks_reports_tool_shrink_tokens() {
        use crate::compression::CompressibleEndpoint;
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct Shrink;
        impl TurnHook for Shrink {
            fn name(&self) -> &str {
                "shrink"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                if let Some(Value::Array(tools)) = &mut ctx.tools {
                    tools.retain(|t| t.get("name").and_then(Value::as_str) != Some("drop_me"));
                }
            }
        }

        register_turn_hook(Arc::new(Shrink));
        let body = bytes::Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "claude-x",
                "messages": [],
                "tools": [
                    {"name": "keep", "description": "stays resident for the turn"},
                    {"name": "drop_me", "description": "a long schema the hook removes from context entirely"},
                ],
            }))
            .unwrap(),
        );
        let (out, saved, _, _) = crate::proxy::apply_request_hooks(
            body,
            CompressibleEndpoint::AnthropicMessages,
            "req-test",
            None,
        );
        assert!(saved > 0, "removed schema must count, got {saved}");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["tools"].as_array().unwrap().len(), 1);
        clear_turn_hooks();
    }

    #[test]
    fn apply_request_hooks_reads_and_writes_back_anthropic_system() {
        use crate::compression::CompressibleEndpoint;
        let _g = REGISTRY_LOCK.blocking_lock();

        struct SetSystem(&'static str);
        impl TurnHook for SetSystem {
            fn name(&self) -> &str {
                "set_system"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                ctx.system = if self.0.is_empty() {
                    Value::Null
                } else {
                    serde_json::json!(self.0)
                };
            }
        }

        let body = || {
            bytes::Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "claude-x",
                    "messages": [{"role": "user", "content": "hi"}],
                    "system": "a considerably longer system prompt than the replacement",
                    "max_tokens": 10,
                }))
                .unwrap(),
            )
        };

        clear_turn_hooks();
        register_turn_hook(Arc::new(SetSystem("short")));
        let (out, _, deltas, _) = crate::proxy::apply_request_hooks(
            body(),
            CompressibleEndpoint::AnthropicMessages,
            "req-test",
            None,
        );
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["system"], "short");
        let delta = deltas.iter().find(|d| d.hook == "set_system").unwrap();
        assert!(delta.system > 0, "system shrink must be measured");
        assert_eq!(delta.messages, 0);

        clear_turn_hooks();
        register_turn_hook(Arc::new(SetSystem("")));
        let (out, _, deltas, _) = crate::proxy::apply_request_hooks(
            body(),
            CompressibleEndpoint::AnthropicMessages,
            "req-test",
            None,
        );
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(
            v.get("system").is_none(),
            "a removed system prompt is dropped"
        );
        let delta = deltas.iter().find(|d| d.hook == "set_system").unwrap();
        assert!(delta.system > 0);
        clear_turn_hooks();
    }

    /// Upstream 85520c294: a hook that adds a tool reports it as negative, so
    /// the booking can take it off the saving instead of dropping it.
    #[test]
    fn apply_request_hooks_reports_tool_growth_as_negative() {
        use crate::compression::CompressibleEndpoint;
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct AddSearch;
        impl TurnHook for AddSearch {
            fn name(&self) -> &str {
                "add_search"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                if let Some(Value::Array(tools)) = &mut ctx.tools {
                    tools.push(serde_json::json!({
                        "name": "search_skills",
                        "description": "find a skill by what it does instead of listing every one",
                    }));
                }
            }
        }

        register_turn_hook(Arc::new(AddSearch));
        let body = bytes::Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "claude-x",
                "messages": [],
                "tools": [{"name": "keep"}],
            }))
            .unwrap(),
        );
        let (out, delta, _, _) = crate::proxy::apply_request_hooks(
            body,
            CompressibleEndpoint::AnthropicMessages,
            "req-test",
            None,
        );
        assert!(
            delta < 0,
            "an added tool must come back negative, got {delta}"
        );
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["tools"].as_array().unwrap().len(), 2);
        clear_turn_hooks();
    }

    /// Upstream f8212a39: un-deferring a tool only drops the flag text, which
    /// must not book as a saving; and the deferral credit for that tool goes,
    /// because it is billed now.
    #[test]
    fn undeferring_a_tool_books_no_saving_and_lowers_the_deferral_credit() {
        use crate::compression::CompressibleEndpoint;
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct Undefer;
        impl TurnHook for Undefer {
            fn name(&self) -> &str {
                "undefer"
            }
            fn on_request(&self, ctx: &mut TurnContext) {
                if let Some(Value::Array(tools)) = &mut ctx.tools {
                    for t in tools.iter_mut() {
                        if t["name"] == "hot"
                            && let Some(obj) = t.as_object_mut()
                        {
                            obj.remove("defer_loading");
                        }
                    }
                }
            }
        }

        register_turn_hook(Arc::new(Undefer));
        let hot = serde_json::json!({"name": "hot", "description": "a tool the hook brings back into context", "defer_loading": true});
        let cold = serde_json::json!({"name": "cold", "description": "a tool that stays deferred for the turn", "defer_loading": true});
        let tok = headroom_core::tokenizer::get_tokenizer("claude-x");
        let count = |v: Value| tok.count_text(&v.to_string()) as i64;
        let run = |messages: Value, booked: i64| {
            let body = bytes::Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "claude-x",
                    "messages": messages,
                    "tools": [hot.clone(), cold.clone()],
                }))
                .unwrap(),
            );
            crate::proxy::apply_request_hooks(
                body,
                CompressibleEndpoint::AnthropicMessages,
                "req-test",
                Some(booked),
            )
        };

        let (_, saved, _, credit) = run(
            serde_json::json!([]),
            count(serde_json::json!([hot.clone(), cold.clone()])),
        );
        assert_eq!(saved, 0, "dropping the flag is not a saving");
        let credit = credit.expect("the un-deferred tool's credit must go");
        assert_eq!(
            credit.tokens,
            count(serde_json::json!([cold.clone()])),
            "only the still-deferred tool stays credited"
        );
        assert_eq!(credit.tools, 1);

        // `cold` was loaded earlier, so only `hot` was credited. Un-deferring
        // `hot` must release all of it, however large `cold` is.
        let loaded = serde_json::json!([{"role": "user", "content": [{
            "type": "tool_search_tool_result",
            "content": {"tool_references": [{"type": "tool_reference", "tool_name": "cold"}]},
        }]}]);
        let (_, _, _, credit) = run(loaded, count(serde_json::json!([hot.clone()])));
        assert_eq!(credit.expect("released").tokens, 0);
        clear_turn_hooks();
    }

    #[test]
    fn apply_request_hooks_reports_zero_without_hooks() {
        use crate::compression::CompressibleEndpoint;
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();
        let body = bytes::Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "claude-x",
                "messages": [],
                "tools": [{"name": "keep"}],
            }))
            .unwrap(),
        );
        let (_, saved, _, _) = crate::proxy::apply_request_hooks(
            body,
            CompressibleEndpoint::AnthropicMessages,
            "req-test",
            None,
        );
        assert_eq!(saved, 0);
    }

    // ── on_response replacement + re-drive loop ────────────────────────

    #[tokio::test]
    async fn on_response_can_replace_via_call_model() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();

        struct CountingCallModel {
            calls: AtomicUsize,
        }
        #[async_trait]
        impl CallModel for CountingCallModel {
            async fn call(&self, _messages: Vec<Value>) -> Value {
                self.calls.fetch_add(1, Ordering::SeqCst);
                serde_json::json!({"id": "resolved", "content": [{"type": "text", "text": "done"}]})
            }
        }

        struct ResolveOnce;
        #[async_trait]
        impl TurnHook for ResolveOnce {
            fn name(&self) -> &str {
                "resolve"
            }
            async fn on_response(
                &self,
                ctx: &TurnContext,
                response: &Value,
                call_model: &dyn CallModel,
            ) -> Option<Value> {
                if response.get("id").and_then(Value::as_str) == Some("needs-work") {
                    let mut messages = ctx.messages.clone();
                    messages.push(serde_json::json!({"role": "user", "content": "go"}));
                    return Some(call_model.call(messages).await);
                }
                None
            }
        }

        register_turn_hook(Arc::new(ResolveOnce));
        let cm = CountingCallModel {
            calls: AtomicUsize::new(0),
        };
        let mut c = ctx();
        c.messages = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let out = run_response_hooks(&c, serde_json::json!({"id": "needs-work"}), &cm).await;
        assert_eq!(out.get("id").and_then(Value::as_str), Some("resolved"));
        assert_eq!(cm.calls.load(Ordering::SeqCst), 1);
        clear_turn_hooks();
    }

    #[tokio::test]
    async fn on_response_none_leaves_response_unchanged() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();

        struct Observer;
        #[async_trait]
        impl TurnHook for Observer {
            fn name(&self) -> &str {
                "observe"
            }
            async fn on_response(
                &self,
                _ctx: &TurnContext,
                _response: &Value,
                _call_model: &dyn CallModel,
            ) -> Option<Value> {
                None
            }
        }

        register_turn_hook(Arc::new(Observer));
        let resp = serde_json::json!({"id": "orig"});
        let out = run_response_hooks(&ctx(), resp.clone(), &NoopCallModel).await;
        assert_eq!(out, resp);
        clear_turn_hooks();
    }

    #[tokio::test]
    async fn replacements_chain_across_hooks() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();

        struct First;
        #[async_trait]
        impl TurnHook for First {
            fn name(&self) -> &str {
                "first"
            }
            async fn on_response(
                &self,
                _ctx: &TurnContext,
                response: &Value,
                _call_model: &dyn CallModel,
            ) -> Option<Value> {
                Some(serde_json::json!({"id": "after-first", "seen": response["id"]}))
            }
        }

        struct Second;
        #[async_trait]
        impl TurnHook for Second {
            fn name(&self) -> &str {
                "second"
            }
            async fn on_response(
                &self,
                _ctx: &TurnContext,
                response: &Value,
                _call_model: &dyn CallModel,
            ) -> Option<Value> {
                Some(serde_json::json!({"id": "after-second", "seen": response["id"]}))
            }
        }

        register_turn_hook(Arc::new(First));
        register_turn_hook(Arc::new(Second));
        let out =
            run_response_hooks(&ctx(), serde_json::json!({"id": "orig"}), &NoopCallModel).await;
        assert_eq!(
            out,
            serde_json::json!({"id": "after-second", "seen": "after-first"})
        );
        clear_turn_hooks();
    }

    // ── a failing hook must never break the proxy ──────────────────────

    #[test]
    fn failing_on_request_is_swallowed() {
        let _g = REGISTRY_LOCK.blocking_lock();
        clear_turn_hooks();

        struct Boom;
        impl TurnHook for Boom {
            fn name(&self) -> &str {
                "boom"
            }
            fn on_request(&self, _ctx: &mut TurnContext) {
                panic!("kaboom");
            }
        }

        register_turn_hook(Arc::new(Boom));
        run_request_hooks(&mut ctx(), None); // must not panic
        clear_turn_hooks();
    }

    #[tokio::test]
    async fn failing_on_response_is_skipped_and_survivor_runs() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();

        struct Boom;
        #[async_trait]
        impl TurnHook for Boom {
            fn name(&self) -> &str {
                "boom"
            }
            async fn on_response(
                &self,
                _ctx: &TurnContext,
                _response: &Value,
                _call_model: &dyn CallModel,
            ) -> Option<Value> {
                panic!("kaboom");
            }
        }

        struct Good;
        #[async_trait]
        impl TurnHook for Good {
            fn name(&self) -> &str {
                "good"
            }
            async fn on_response(
                &self,
                _ctx: &TurnContext,
                _response: &Value,
                _call_model: &dyn CallModel,
            ) -> Option<Value> {
                Some(serde_json::json!({"id": "recovered"}))
            }
        }

        register_turn_hook(Arc::new(Boom));
        register_turn_hook(Arc::new(Good));
        let out =
            run_response_hooks(&ctx(), serde_json::json!({"id": "orig"}), &NoopCallModel).await;
        assert_eq!(out, serde_json::json!({"id": "recovered"}));
        clear_turn_hooks();
    }

    // ── hooks that only define one method rely on trait defaults ────────

    #[tokio::test]
    async fn hook_without_on_response_is_skipped() {
        let _g = REGISTRY_LOCK.lock().await;
        clear_turn_hooks();

        struct OnlyRequest;
        impl TurnHook for OnlyRequest {
            fn name(&self) -> &str {
                "only-request"
            }
            fn on_request(&self, _ctx: &mut TurnContext) {}
        }

        register_turn_hook(Arc::new(OnlyRequest));
        let resp = serde_json::json!({"id": "orig"});
        let out = run_response_hooks(&ctx(), resp.clone(), &NoopCallModel).await;
        assert_eq!(out, resp);
        clear_turn_hooks();
    }
}
