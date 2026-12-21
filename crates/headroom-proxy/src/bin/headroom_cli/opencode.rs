//! `headroom wrap opencode` / `headroom unwrap opencode`.
//!
//! Port of the Python provider integration: point OpenCode's native
//! `anthropic`/`openai` providers and the `headroom` provider at the local
//! proxy, keeping a byte-for-byte backup plus a managed-state sidecar so
//! `unwrap` restores exactly what was there before.
//!
//! The config is JSONC in practice (OpenCode accepts comments and trailing
//! commas), so parsing is loose and writing normalizes to plain JSON, like
//! the Python implementation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const PROVIDER_NPM: &str = "@ai-sdk/openai-compatible";
pub const PROVIDER_NAME: &str = "Headroom Proxy";

const STATE_SUFFIX: &str = ".headroom-managed.json";
const BACKUP_SUFFIX: &str = ".headroom-backup";
const STATE_VERSION: u32 = 1;

/// What Headroom owns in the OpenCode config, so `unwrap` can undo it even
/// when no pre-wrap backup exists.
#[derive(Debug, Default, Deserialize, Serialize)]
struct ManagedState {
    version: u32,
    created_file: bool,
    managed_base_url: String,
    managed_models: BTreeMap<String, Value>,
    /// Native provider base URLs Headroom set, keyed by provider name.
    #[serde(default)]
    managed_provider_urls: BTreeMap<String, String>,
    /// The plugin entry Headroom added, if any.
    #[serde(default)]
    managed_plugin: Option<String>,
}

impl ManagedState {
    fn load(config: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(state_path(config)).ok()?;
        let state: Self = serde_json::from_str(&text).ok()?;
        (state.version == STATE_VERSION).then_some(state)
    }

    fn save(&self, config: &Path) -> Result<(), String> {
        let path = state_path(config);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text + "\n")
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }
}

fn state_path(config: &Path) -> PathBuf {
    sibling(config, STATE_SUFFIX)
}

fn backup_path(config: &Path) -> PathBuf {
    sibling(config, BACKUP_SUFFIX)
}

fn sibling(config: &Path, suffix: &str) -> PathBuf {
    let name = config
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    config.with_file_name(name + suffix)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home_dir().join(rest),
        Err(_) => path,
    }
}

/// Where OpenCode keeps its config: `$OPENCODE_CONFIG`, else
/// `$OPENCODE_HOME`/opencode.json(c), else `~/.config/opencode/opencode.json(c)`.
pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("OPENCODE_CONFIG").filter(|v| !v.is_empty()) {
        return expand_tilde(PathBuf::from(path));
    }
    let base = match std::env::var_os("OPENCODE_HOME").filter(|v| !v.is_empty()) {
        Some(home) => expand_tilde(PathBuf::from(home)),
        None => home_dir().join(".config").join("opencode"),
    };
    let jsonc = base.join("opencode.jsonc");
    if jsonc.exists() {
        jsonc
    } else {
        base.join("opencode.json")
    }
}

// ── JSONC ────────────────────────────────────────────────────────────────

/// Parse standard JSON first, then JSONC (comments and trailing commas).
/// Only objects are accepted; anything else reads as "not a config".
pub fn parse_loose(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Ok(value) = serde_json::from_str::<Value>(text)
        && value.is_object()
    {
        return Some(value);
    }
    let cleaned = strip_trailing_commas(&strip_comments(text));
    match serde_json::from_str::<Value>(&cleaned) {
        Ok(value) if value.is_object() => Some(value),
        _ => None,
    }
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '/' && chars.peek() == Some(&'/') {
            for n in chars.by_ref() {
                if n == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for n in chars.by_ref() {
                if n == '\n' {
                    out.push('\n');
                }
                if prev == '*' && n == '/' {
                    break;
                }
                prev = n;
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == ',' {
            let mut lookahead = chars.clone();
            let mut next = lookahead.next();
            while matches!(next, Some(n) if n.is_whitespace()) {
                next = lookahead.next();
            }
            if !matches!(next, Some('}') | Some(']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ── model specs ──────────────────────────────────────────────────────────

/// Parse `id[=name[=context[=output]]]` specs into OpenCode model entries.
/// Model ids may contain `:` (Ollama tags, OpenRouter `:free`), so fields
/// split on `=` only.
pub fn parse_model_specs(specs: &[String]) -> Result<BTreeMap<String, Value>, String> {
    let mut models = BTreeMap::new();
    for spec in specs {
        for piece in spec.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let parts: Vec<&str> = piece.splitn(4, '=').collect();
            let id = parts[0].trim();
            if id.is_empty() {
                return Err(format!("model spec has an empty model id: {piece:?}"));
            }
            let name = parts.get(1).map(|s| s.trim()).filter(|s| !s.is_empty());
            let limit = |raw: Option<&&str>, label: &str| -> Result<Option<u64>, String> {
                let Some(raw) = raw.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                    return Ok(None);
                };
                raw.parse::<u64>()
                    .ok()
                    .filter(|v| *v > 0)
                    .map(Some)
                    .ok_or_else(|| {
                        format!("model spec has a non-integer or non-positive {label}: {piece:?}")
                    })
            };
            let context = limit(parts.get(2), "context window")?.unwrap_or(200_000);
            let output =
                limit(parts.get(3), "output limit")?.unwrap_or_else(|| context.min(16_384));
            models.insert(
                id.to_string(),
                json!({
                    "name": name.unwrap_or(id),
                    "limit": { "context": context, "output": output },
                }),
            );
        }
    }
    Ok(models)
}

// ── wrap / unwrap ────────────────────────────────────────────────────────

/// Point OpenCode's providers at the proxy, snapshotting the user's file
/// first. Idempotent: re-running replaces what Headroom owns and keeps the
/// original backup.
pub fn wrap_opencode(
    proxy_url: &str,
    model_specs: &[String],
    plugin: Option<&str>,
    discover: bool,
) -> Result<PathBuf, String> {
    let proxy = proxy_url.trim_end_matches('/');
    let config = config_path();
    if let Some(parent) = config.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let existed = config.exists();
    let original = if existed {
        Some(
            std::fs::read_to_string(&config)
                .map_err(|e| format!("could not read {}: {e}", config.display()))?,
        )
    } else {
        None
    };

    let mut data = match &original {
        Some(text) if !text.trim().is_empty() => parse_loose(text).ok_or_else(|| {
            format!(
                "could not parse OpenCode config at {}; leaving it unchanged. \
                 Fix the JSON/JSONC syntax and retry.",
                config.display()
            )
        })?,
        _ => json!({}),
    };

    let prior = ManagedState::load(&config);
    // Snapshot before the first injection, unless the file is one Headroom
    // wrote itself (then there is no user content to restore).
    let backup = backup_path(&config);
    migrate_legacy_jsonc_backup(&config, &backup);
    if existed && !backup.exists() && prior.is_none() {
        std::fs::copy(&config, &backup)
            .map_err(|e| format!("could not back up {}: {e}", config.display()))?;
    }

    // What the proxy advertises (its routes) comes first; explicit specs win
    // over it. Discovery only makes sense when the proxy is reachable, so the
    // caller decides; a down proxy costs at most the 1s timeout.
    let mut models = if discover {
        fetch_advertised_models(proxy)
    } else {
        BTreeMap::new()
    };
    models.extend(parse_model_specs(model_specs)?);
    let state = inject(&mut data, proxy, &models, plugin, prior.as_ref(), existed);
    write_json(&config, &data)?;
    state.save(&config)?;
    Ok(config)
}

/// Model ids the proxy advertises on `/v1/models` (its configured routes).
/// Best-effort: any failure, including a proxy that is not running, yields an
/// empty map.
fn fetch_advertised_models(proxy: &str) -> BTreeMap<String, Value> {
    let url = format!("{proxy}/v1/models");
    // The configured constructors carry the corporate-CA settings; a bare
    // reqwest builder would ignore SSL_CERT_FILE and friends.
    let client = match headroom_proxy::ssl_context::blocking_client_builder()
        .timeout(std::time::Duration::from_secs(1))
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(_) => return BTreeMap::new(),
    };
    let Ok(response) = client.get(&url).send() else {
        return BTreeMap::new();
    };
    let Ok(value) = response.json::<Value>() else {
        return BTreeMap::new();
    };
    value
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            // The proxy adds these from its model registry; older proxies
            // send only id/display_name, so keep the conservative defaults.
            let context = item
                .get("context_window")
                .and_then(Value::as_u64)
                .unwrap_or(200_000);
            let output = item
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(16_384);
            Some((
                id.to_string(),
                json!({
                    "name": id,
                    "limit": { "context": context, "output": output },
                }),
            ))
        })
        .collect()
}

fn inject(
    data: &mut Value,
    proxy: &str,
    models: &BTreeMap<String, Value>,
    plugin: Option<&str>,
    prior: Option<&ManagedState>,
    existed: bool,
) -> ManagedState {
    if !data.is_object() {
        *data = json!({});
    }
    // What the previous wrap added is Headroom's to replace: drop it before
    // deciding what is managed now, or a dropped plugin stays behind unowned.
    if let Some(previous) = prior.and_then(|p| p.managed_plugin.as_deref()) {
        remove_plugin_entry(data, previous);
    }
    let provider = data
        .as_object_mut()
        .expect("object")
        .entry("provider")
        .or_insert_with(|| json!({}));
    if !provider.is_object() {
        *provider = json!({});
    }
    let provider = provider.as_object_mut().expect("object");

    // All three providers take the /v1 base, matching the Python
    // integration's `proxy_base_url`; each SDK appends its own endpoint
    // (`/messages`, `/chat/completions`).
    let base = format!("{proxy}/v1");
    let mut managed_provider_urls = BTreeMap::new();
    for (name, url) in [("anthropic", base.clone()), ("openai", base.clone())] {
        let entry = provider.entry(name).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let entry = entry.as_object_mut().expect("object");
        let options = entry.entry("options").or_insert_with(|| json!({}));
        if !options.is_object() {
            *options = json!({});
        }
        options
            .as_object_mut()
            .expect("object")
            .insert("baseURL".to_string(), Value::String(url.clone()));
        managed_provider_urls.insert(name.to_string(), url);
    }

    let headroom = provider.entry("headroom").or_insert_with(|| json!({}));
    if !headroom.is_object() {
        *headroom = json!({});
    }
    let headroom = headroom.as_object_mut().expect("object");
    headroom.insert("npm".to_string(), json!(PROVIDER_NPM));
    headroom.insert("name".to_string(), json!(PROVIDER_NAME));
    // Replace, do not merge: a leftover `apiKey` under this provider would be
    // forwarded to whatever upstream the proxy picks, and stale model ids
    // would outlive the wrap that advertised them. Python's default is the
    // same (it only keeps user entries when an explicit upstream was named).
    headroom.insert("options".to_string(), json!({ "baseURL": base }));
    headroom.insert(
        "models".to_string(),
        serde_json::to_value(models).unwrap_or_else(|_| json!({})),
    );

    let managed_plugin = plugin
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    if let Some(plugin) = &managed_plugin {
        add_plugin(data, plugin);
    }

    ManagedState {
        version: STATE_VERSION,
        // A file Headroom created stays Headroom's on every re-wrap.
        // Resetting this made the second wrap disown it, and unwrap then left
        // it behind.
        created_file: prior.is_some_and(|p| p.created_file) || !existed,
        managed_base_url: base,
        managed_models: models.clone(),
        managed_provider_urls,
        managed_plugin,
    }
}

/// Add a plugin without dropping the user's own entries. OpenCode 1.x reads
/// `plugin` (strings); 2.x reads `plugins` (objects) and migrates the old key.
fn add_plugin(data: &mut Value, plugin: &str) {
    let obj = data.as_object_mut().expect("object");
    if let Some(list) = obj.get_mut("plugin").and_then(Value::as_array_mut) {
        if !list.iter().any(|v| v.as_str() == Some(plugin)) {
            list.push(json!(plugin));
        }
        return;
    }
    if let Some(list) = obj.get_mut("plugins").and_then(Value::as_array_mut) {
        let present = list.iter().any(|v| {
            v.get("package").and_then(Value::as_str) == Some(plugin) || v.as_str() == Some(plugin)
        });
        if !present {
            list.push(json!({ "package": plugin }));
        }
        return;
    }
    obj.insert("plugin".to_string(), json!([plugin]));
}

/// Remove one plugin entry from either config key, dropping the key when it
/// empties. 1.x lists strings, 2.x lists `{package, options}` objects.
fn remove_plugin_entry(data: &mut Value, plugin: &str) {
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    for key in ["plugin", "plugins"] {
        let mut emptied = false;
        if let Some(list) = obj.get_mut(key).and_then(Value::as_array_mut) {
            list.retain(|v| {
                v.as_str() != Some(plugin)
                    && v.get("package").and_then(Value::as_str) != Some(plugin)
            });
            emptied = list.is_empty();
        }
        if emptied {
            obj.remove(key);
        }
    }
}

/// A Python-era backup of `opencode.json` sits next to a `opencode.jsonc`
/// under a different name. Move it to the canonical path only when its
/// ownership is unambiguous; otherwise leave the old bytes and drop a marker
/// so a later cycle cannot claim them.
fn migrate_legacy_jsonc_backup(config: &Path, backup: &Path) {
    let is_jsonc = config
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonc"));
    if !is_jsonc {
        return;
    }
    let legacy = config.with_extension("json.headroom-backup");
    let blocked = sibling(&legacy, ".jsonc-migration-blocked");
    if blocked.exists() || !legacy.exists() {
        return;
    }
    if backup.exists() || config.with_extension("json").exists() {
        // Keep the legacy bytes in place for their owner or manual recovery.
        let _ = std::fs::File::create(&blocked);
        return;
    }
    if let Some(parent) = backup.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::rename(&legacy, backup);
}

fn write_json(path: &Path, data: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    std::fs::write(path, text + "\n")
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Remove Headroom's config. Restores the pre-wrap snapshot when there is
/// one; otherwise removes only what the managed-state sidecar says Headroom
/// owns.
pub fn unwrap_opencode() -> Result<PathBuf, String> {
    let config = config_path();
    let backup = backup_path(&config);
    migrate_legacy_jsonc_backup(&config, &backup);
    if backup.exists() {
        std::fs::copy(&backup, &config)
            .map_err(|e| format!("could not restore {}: {e}", config.display()))?;
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::remove_file(state_path(&config));
        return Ok(config);
    }
    if !config.exists() {
        return Ok(config);
    }
    let text = std::fs::read_to_string(&config)
        .map_err(|e| format!("could not read {}: {e}", config.display()))?;
    let Some(mut data) = parse_loose(&text) else {
        return Ok(config);
    };
    let state = ManagedState::load(&config);
    remove_managed(&mut data, state.as_ref());
    if data.as_object().is_none_or(|o| o.is_empty())
        && state.as_ref().is_some_and(|s| s.created_file)
    {
        std::fs::remove_file(&config)
            .map_err(|e| format!("could not remove {}: {e}", config.display()))?;
    } else {
        write_json(&config, &data)?;
    }
    let _ = std::fs::remove_file(state_path(&config));
    Ok(config)
}

fn remove_managed(data: &mut Value, state: Option<&ManagedState>) {
    if let Some(plugin) = state.and_then(|s| s.managed_plugin.as_deref()) {
        remove_plugin_entry(data, plugin);
    }
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    if let Some(providers) = obj.get_mut("provider").and_then(Value::as_object_mut) {
        if let Some(state) = state {
            for (name, url) in &state.managed_provider_urls {
                if let Some(entry) = providers.get_mut(name) {
                    let options_empty = if let Some(options) =
                        entry.get_mut("options").and_then(Value::as_object_mut)
                    {
                        if options.get("baseURL").and_then(Value::as_str) == Some(url.as_str()) {
                            options.remove("baseURL");
                        }
                        options.is_empty()
                    } else {
                        false
                    };
                    if options_empty && let Some(entry) = entry.as_object_mut() {
                        entry.remove("options");
                    }
                }
            }
            if let Some(headroom) = providers.get_mut("headroom").and_then(Value::as_object_mut) {
                if let Some(models) = headroom.get_mut("models").and_then(Value::as_object_mut) {
                    for (id, entry) in &state.managed_models {
                        if models.get(id) == Some(entry) {
                            models.remove(id);
                        }
                    }
                    if models.is_empty() {
                        headroom.remove("models");
                    }
                }
                if let Some(options) = headroom.get_mut("options").and_then(Value::as_object_mut)
                    && options.get("baseURL").and_then(Value::as_str)
                        == Some(state.managed_base_url.as_str())
                {
                    options.remove("baseURL");
                }
                if headroom
                    .get("options")
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty)
                {
                    headroom.remove("options");
                }
                if headroom.get("npm").and_then(Value::as_str) == Some(PROVIDER_NPM) {
                    headroom.remove("npm");
                }
                if headroom.get("name").and_then(Value::as_str) == Some(PROVIDER_NAME) {
                    headroom.remove("name");
                }
                if headroom.is_empty() {
                    providers.remove("headroom");
                }
            }
            // Entries the removals above left empty are Headroom's own.
            let empty: Vec<String> = providers
                .iter()
                .filter(|(_, v)| v.as_object().is_some_and(Map::is_empty))
                .map(|(k, _)| k.clone())
                .collect();
            for name in empty {
                providers.remove(&name);
            }
        } else {
            // No sidecar: the one block we always own is all we can name.
            providers.remove("headroom");
        }
    }
    if obj
        .get("provider")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        obj.remove("provider");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_parser_accepts_comments_and_trailing_commas() {
        let text = r#"{
            // provider block
            "provider": {
                "anthropic": {"options": {"baseURL": "http://127.0.0.1:8787"}}, /* inline */
            },
        }"#;
        let parsed = parse_loose(text).expect("jsonc parses");
        assert_eq!(
            parsed["provider"]["anthropic"]["options"]["baseURL"],
            json!("http://127.0.0.1:8787")
        );
    }

    #[test]
    fn urls_with_double_slashes_survive_comment_stripping() {
        let parsed = parse_loose(r#"{"u": "https://example.com/a"}"#).expect("parses");
        assert_eq!(parsed["u"], json!("https://example.com/a"));
    }

    #[test]
    fn model_specs_parse_limits() {
        let models = parse_model_specs(&[
            "claude-subq-savant-1.4-free=SubQ Savant=1000000=384000".to_string(),
            "m2".to_string(),
        ])
        .expect("valid specs");
        assert_eq!(
            models["claude-subq-savant-1.4-free"]["name"],
            json!("SubQ Savant")
        );
        assert_eq!(
            models["claude-subq-savant-1.4-free"]["limit"]["context"],
            json!(1_000_000)
        );
        assert_eq!(models["m2"]["limit"]["output"], json!(16_384));
    }

    #[test]
    fn model_specs_reject_empty_ids_and_bad_limits() {
        for spec in ["=Name", "m=Name=abc", "m=Name=0", "m=Name=1000=-1"] {
            assert!(
                parse_model_specs(&[spec.to_string()]).is_err(),
                "{spec} parsed"
            );
        }
    }

    fn wrap_in(dir: &Path) -> (PathBuf, PathBuf) {
        let config = dir.join("opencode.json");
        std::fs::write(&config, "{\n  \"theme\": \"dark\"\n}\n").unwrap();
        (config, dir.join("opencode.json.headroom-backup"))
    }

    #[test]
    fn wrap_then_unwrap_restores_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (config, backup) = wrap_in(dir.path());
        let original = std::fs::read(&config).unwrap();
        // Point the helpers at the temp file through OPENCODE_CONFIG.
        // SAFETY: env mutation is serialized by the ENV lock below.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("OPENCODE_CONFIG", &config) };
        let wrapped = wrap_opencode(
            "http://127.0.0.1:8787",
            &["m1=One=1000=100".to_string()],
            None,
            false,
        )
        .expect("wrap writes");
        assert!(backup.exists());
        let data: Value =
            serde_json::from_str(&std::fs::read_to_string(&wrapped).unwrap()).unwrap();
        assert_eq!(data["theme"], json!("dark"));
        assert_eq!(
            data["provider"]["headroom"]["models"]["m1"]["name"],
            json!("One")
        );
        for provider in ["anthropic", "openai"] {
            assert_eq!(
                data["provider"][provider]["options"]["baseURL"],
                json!("http://127.0.0.1:8787/v1"),
                "{provider}"
            );
        }

        unwrap_opencode().expect("unwrap restores");
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!backup.exists());
        unsafe { std::env::remove_var("OPENCODE_CONFIG") };
    }

    #[test]
    fn unwrap_without_backup_removes_only_managed_entries() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("opencode.json");
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("OPENCODE_CONFIG", &config) };
        // No pre-existing file: wrap creates it, records that, and leaves no
        // backup, so unwrap has only the sidecar to go on.
        wrap_opencode(
            "http://127.0.0.1:8787",
            &["m1=One=1000=100".to_string()],
            Some("headroom-opencode"),
            false,
        )
        .expect("wrap creates");
        assert!(config.exists());
        assert!(!backup_path(&config).exists());
        // Re-wrap with nothing advertised: the stale model and plugin must not
        // survive, and the file stays marked as Headroom-created.
        wrap_opencode("http://127.0.0.1:8787", &[], None, false).expect("rewrap");
        let data: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(data["provider"]["headroom"]["models"], json!({}));
        assert!(data.get("plugin").is_none(), "{data}");
        unwrap_opencode().expect("unwrap cleans");
        assert!(!config.exists(), "a file Headroom created is removed");
        unsafe { std::env::remove_var("OPENCODE_CONFIG") };
    }

    #[test]
    fn legacy_jsonc_backup_is_migrated_before_wrapping() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("opencode.jsonc");
        let legacy = dir.path().join("opencode.json.headroom-backup");
        std::fs::write(&config, "{\n  // user comment\n  \"theme\": \"dark\"\n}\n").unwrap();
        std::fs::write(&legacy, "{\"theme\":\"original\"}\n").unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("OPENCODE_CONFIG", &config) };
        wrap_opencode("http://127.0.0.1:8787", &[], None, false).expect("wrap");
        let canonical = dir.path().join("opencode.jsonc.headroom-backup");
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read_to_string(&canonical).unwrap(),
            "{\"theme\":\"original\"}\n"
        );
        unwrap_opencode().expect("unwrap");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "{\"theme\":\"original\"}\n"
        );
        unsafe { std::env::remove_var("OPENCODE_CONFIG") };
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}
