//! headroom-proxy library: transparent reverse proxy in front of the Python
//! Headroom proxy. Used by both `main.rs` and the integration tests.

// Edition 2024 makes std::env::set_var and remove_var unsafe. Tests call them
// to set up config; non-test code stays free of unsafe.
#![cfg_attr(test, allow(unsafe_code, clippy::undocumented_unsafe_blocks))]

pub mod admission;
pub mod audit;
pub mod auto_mode;
pub mod background_compression;
pub mod bedrock;
pub mod bind_policy;
pub mod board;
pub mod body;
pub mod browser_origin;
pub mod cache_stabilization;
pub mod cc_switch_reconciler;
pub mod ccr_retrieve_repair;
pub mod codex;
pub mod codex_live_http;
pub mod codex_rate_limits;
pub mod compression;
pub mod compression_decision;
pub mod compression_failure;
pub mod compression_feedback;
pub mod compression_quarantine;
pub mod config;
pub mod ctx;
pub mod cursor;
pub mod debug_introspection;
pub mod display_provider;
pub mod error;
pub mod fleet_monitor;
pub mod forwarded_headers;
pub mod foundry;
pub mod handlers;
pub mod headers;
pub mod health;
pub mod image_compression_decision;
pub mod injection_budget;
pub mod interceptors;
pub mod loopback_guard;
pub mod memory;
pub mod memory_tail;
pub mod model_router;
pub mod model_sanitize;
pub mod modes;
pub mod net_offload;
pub mod observability;
pub mod observer;
pub mod openai;
pub mod openai_buffered_ccr;
pub mod operator_gate;
pub mod orphan_tool_result;
pub mod output_shaper;
pub mod path_lookup;
pub mod probe_recorder;
pub mod profiles;
pub mod project_context;
pub mod proxy;
pub mod proxy_auth;
pub mod redact;
pub mod request_logger;
pub mod responses_items;
pub mod routed;
pub mod runtime_env;
pub mod semantic_cache;
pub mod sidecar;
pub mod sse;
pub mod ssl_context;
pub mod stage_timer;
pub mod subscription;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tile_optimizer;
pub mod tls;
pub mod tool_schema_compaction;
/// Tool-schema savings attribution (re-exported from core so the PERF
/// emitter, the analyzer, and the proxy stats surfaces share one definition).
pub use headroom_core::tool_schema_savings;
pub mod tool_search_deferral;
pub mod turn_hooks;
#[cfg(unix)]
pub mod uds;
pub mod upstream_guard;
pub mod upstream_path;
pub(crate) mod upstream_route_probe;
pub mod verbosity_controller;
pub mod vertex;
pub mod warmup;
pub mod websocket;
pub mod websocket_codex;
pub mod ws_session_registry;

pub use config::Config;
pub use error::ProxyError;
pub use proxy::{AppState, build_app};
