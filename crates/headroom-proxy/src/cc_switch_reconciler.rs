//! cc-switch reconciler: keep Headroom in the request path without fighting cc-switch.
//!
//! cc-switch (<https://github.com/farion1231/cc-switch>) overwrites
//! `~/.claude/settings.json` on every provider switch, blowing away
//! `ANTHROPIC_BASE_URL`. This watcher detects the overwrite, captures
//! the real provider endpoint, and rewrites the URL back to Headroom.
//!
//! Gated behind `HEADROOM_CC_SWITCH_RECONCILE=1` — off by default.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use tokio::sync::RwLock;
use url::Url;

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(300);

/// Check if the cc-switch reconciler is enabled via env var.
pub fn reconciler_enabled() -> bool {
    crate::ssl_context::cc_switch_reconciler_enabled()
}

/// Check if routing Claude Official through Headroom is opted in.
pub fn route_official() -> bool {
    crate::ssl_context::cc_switch_route_official()
}

/// Resolve the settings.json path, mirroring Python's `_settings_path()`.
fn settings_path() -> PathBuf {
    let base = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dirs().join(".claude").to_string_lossy().into_owned());
    Path::new(&base).join("settings.json")
}

#[cfg(unix)]
fn dirs() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

#[cfg(not(unix))]
fn dirs() -> PathBuf {
    PathBuf::from(
        std::env::var("USERPROFILE")
            .or_else(|_| {
                std::env::var("HOMEDRIVE")
                    .map(|d| format!("{d}\\{}", std::env::var("HOMEPATH").unwrap_or_default()))
            })
            .unwrap_or_else(|_| "C:\\Users\\Default".into()),
    )
}

/// The captured upstream URL, shared between the reconciler and request path.
pub type DynamicUpstream = Arc<RwLock<Option<Url>>>;

/// Create a new empty dynamic upstream slot.
pub fn new_dynamic_upstream() -> DynamicUpstream {
    Arc::new(RwLock::new(None))
}

/// Poll-based watcher that keeps Headroom in the request path.
pub struct CCSwitchReconciler {
    proxy_url: String,
    default_upstream: String,
    dynamic_upstream: DynamicUpstream,
    route_official: bool,
    path: PathBuf,
    /// For skipping a reconcile when the file has not changed. The loop
    /// re-reads unconditionally today.
    #[allow(dead_code)]
    last_mtime_ns: Option<i64>,
    running: Arc<AtomicBool>,
}

impl CCSwitchReconciler {
    pub fn new(
        proxy_url: String,
        default_upstream: String,
        dynamic_upstream: DynamicUpstream,
        route_official: bool,
        path: Option<PathBuf>,
    ) -> Self {
        Self {
            proxy_url: proxy_url.trim_end_matches('/').to_string(),
            default_upstream,
            dynamic_upstream,
            route_official,
            path: path.unwrap_or_else(settings_path),
            last_mtime_ns: None,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Start the background polling loop.
    pub fn start(&self) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let proxy_url = self.proxy_url.clone();
        let default_upstream = self.default_upstream.clone();
        let dynamic_upstream = Arc::clone(&self.dynamic_upstream);
        let route_official = self.route_official;
        let path = self.path.clone();
        let running = Arc::clone(&self.running);

        tracing::info!(
            path = %path.display(),
            proxy_url = %proxy_url,
            route_official,
            "cc-switch reconciler: watching settings.json"
        );

        let last_mtime: Arc<std::sync::Mutex<Option<i64>>> = Arc::new(std::sync::Mutex::new(None));

        // `tick()` uses `RwLock::blocking_write()`, which panics on a tokio
        // runtime worker thread — run the poll loop on a blocking thread.
        tokio::task::spawn_blocking(move || {
            let mut reconciler = Inner {
                proxy_url,
                default_upstream,
                dynamic_upstream,
                route_official,
                path,
                last_mtime_ns: last_mtime,
            };
            while running.load(Ordering::SeqCst) {
                // Python wraps tick() in try/except with the comment
                // "watcher must never die." Match that resilience here.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    reconciler.tick();
                }));
                std::thread::sleep(POLL_INTERVAL);
            }
        });
    }

    /// Stop the background polling loop.
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

struct Inner {
    proxy_url: String,
    default_upstream: String,
    dynamic_upstream: DynamicUpstream,
    route_official: bool,
    path: PathBuf,
    last_mtime_ns: Arc<std::sync::Mutex<Option<i64>>>,
}

impl Inner {
    /// Read and parse settings.json through the freshness guard chain:
    /// metadata → mtime-change check → read → parse → mark processed →
    /// object shape. Returns the object plus its `env` table. Any
    /// transient failure returns `None` for a retry next tick.
    /// Extracted from `tick` without behavior change.
    fn read_settings(
        &self,
    ) -> Option<(
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    )> {
        let mtime_ns = match std::fs::metadata(&self.path) {
            Ok(m) => m_modified_ns(&m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return None,
        };

        {
            let last = self.last_mtime_ns.lock().unwrap();
            if *last == Some(mtime_ns) {
                return None;
            }
        }

        let content = match std::fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(_) => return None, // transient read failure; retry next tick
        };

        let data: Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => return None, // transient parse failure; retry next tick
        };

        // Read succeeded: mark this mtime processed.
        {
            let mut last = self.last_mtime_ns.lock().unwrap();
            *last = Some(mtime_ns);
        }

        let obj = match data.as_object() {
            Some(o) => o.clone(),
            None => return None,
        };

        let env = obj
            .get("env")
            .and_then(|e| e.as_object())
            .cloned()
            .unwrap_or_default();
        Some((obj, env))
    }

    /// Point Claude at the proxy, preserving the rest of settings.json.
    /// Extracted from `tick` without behavior change.
    fn point_at_proxy(
        &self,
        obj: &serde_json::Map<String, Value>,
        env: &serde_json::Map<String, Value>,
    ) {
        let mut new_env = env.clone();
        new_env.insert(
            "ANTHROPIC_BASE_URL".into(),
            Value::String(self.proxy_url.clone()),
        );
        let mut new_data = obj.clone();
        new_data.insert("env".into(), Value::Object(new_env));
        self.atomic_write(&Value::Object(new_data));
    }

    /// Empty / official: cc-switch wrote {"env": {}} (Claude Official,
    /// OAuth). When routing official, capture the default upstream and
    /// point Claude at us. Returns true if it rewrote settings.json.
    /// Extracted from `tick` without behavior change.
    fn route_official_upstream(
        &self,
        obj: &serde_json::Map<String, Value>,
        env: &serde_json::Map<String, Value>,
    ) -> bool {
        if self.route_official {
            if let Ok(upstream) = Url::parse(&self.default_upstream) {
                *self.dynamic_upstream.blocking_write() = Some(upstream);
            }
            self.point_at_proxy(obj, env);
            tracing::info!("cc-switch reconciler: official -> route via Headroom");
            return true;
        }
        false
    }

    /// True if `url` names this proxy: same scheme and port, host `localhost`
    /// or the bind address, any path. An exact string match took
    /// `http://localhost:{port}` or `.../v1` for a provider and looped
    /// requests back into the proxy. `[::1]` is a different socket from a
    /// `127.0.0.1` bind, so a provider there is still captured.
    fn is_self(&self, url: &str) -> bool {
        let (Ok(want), Ok(got)) = (Url::parse(&self.proxy_url), Url::parse(url)) else {
            return false;
        };
        let host = got.host_str().unwrap_or("").to_ascii_lowercase();
        (host == "localhost" || host == want.host_str().unwrap_or("").to_ascii_lowercase())
            && got.scheme() == want.scheme()
            && got.port_or_known_default() == want.port_or_known_default()
    }

    /// One reconcile pass. Returns true if it rewrote settings.json.
    fn tick(&mut self) -> bool {
        let Some((obj, env)) = self.read_settings() else {
            return false;
        };

        let url = env
            .get("ANTHROPIC_BASE_URL")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        // Empty / official: cc-switch wrote {"env": {}} (Claude Official, OAuth).
        if url.is_empty() {
            return self.route_official_upstream(&obj, &env);
        }

        // Already pointing at us: nothing to do (loop guard).
        if self.is_self(&url) {
            return false;
        }

        // Third-party / custom endpoint: capture it as upstream, point Claude at us.
        let upstream = match Url::parse(&url) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(
                    event = "cc_switch_bad_url_skipped",
                    captured_upstream = %url,
                    error = %e,
                    "cc-switch reconciler: captured URL is not valid; skipping rewrite to avoid broken upstream"
                );
                return false;
            }
        };
        *self.dynamic_upstream.blocking_write() = Some(upstream);
        self.point_at_proxy(&obj, &env);
        tracing::info!(
            captured_upstream = %url,
            proxy_url = %self.proxy_url,
            "cc-switch reconciler: captured upstream, base_url -> proxy"
        );
        true
    }

    /// Atomic write: temp file + rename, matching Python's `fsutil.write_text`
    /// (upstream `3bae009c`). The file holds the provider's auth token, so
    /// the temp is created owner-only and then given the existing file's
    /// mode rather than the umask's. A symlinked settings.json (dotfile
    /// managers) is written through to its target, so the link survives.
    fn atomic_write(&self, data: &Value) {
        use std::io::Write;
        let json = serde_json::to_string_pretty(data).unwrap_or_default();
        let target = if self.path.is_symlink() {
            // A dangling link cannot be canonicalized; follow it one hop,
            // relative to the link's directory, so the link is not replaced.
            std::fs::canonicalize(&self.path)
                .or_else(|_| {
                    std::fs::read_link(&self.path)
                        .map(|dest| self.path.parent().unwrap_or(Path::new(".")).join(dest))
                })
                .unwrap_or_else(|_| self.path.clone())
        } else {
            self.path.clone()
        };
        let write = || -> std::io::Result<()> {
            let dir = target.parent().unwrap_or(Path::new("."));
            // Unique per call: several Headroom processes may reconcile the
            // same file. Dropped (and removed) on any error below.
            let mut tmp = tempfile::Builder::new()
                .prefix(".settings.json.")
                .suffix(".hrtmp")
                .tempfile_in(dir)?;
            tmp.write_all(format!("{json}\n").as_bytes())?;
            tmp.as_file().sync_all()?;
            if let Ok(existing) = std::fs::metadata(&target) {
                tmp.as_file().set_permissions(existing.permissions())?;
            }
            tmp.persist(&target).map_err(|e| e.error)?;
            Ok(())
        };
        if let Err(e) = write() {
            tracing::debug!(error = %e, "cc-switch reconciler: atomic write failed");
            return;
        }
        // Skip the mtime bump caused by our own write so we don't re-process it.
        if let Ok(m) = std::fs::metadata(&self.path) {
            let mut last = self.last_mtime_ns.lock().unwrap();
            *last = Some(m_modified_ns(&m));
        }
    }
}

/// Get mtime as nanoseconds since epoch, matching Python's `st_mtime_ns`.
fn m_modified_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_inner(tmp: &Path, route_official: bool) -> (Inner, DynamicUpstream) {
        let du = new_dynamic_upstream();
        let inner = Inner {
            proxy_url: "http://127.0.0.1:8787".into(),
            default_upstream: "https://api.anthropic.com".into(),
            dynamic_upstream: Arc::clone(&du),
            route_official,
            path: tmp.join("settings.json"),
            last_mtime_ns: Arc::new(std::sync::Mutex::new(None)),
        };
        (inner, du)
    }

    use std::sync::atomic::AtomicI64;

    static COUNTER: AtomicI64 = AtomicI64::new(0);

    fn write_settings(tmp: &Path, val: Value) {
        let path = tmp.join("settings.json");
        std::fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();
        // Guarantee mtime advances: use a monotonic counter to produce a
        // unique mtime on every call, regardless of filesystem resolution.
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts = filetime::FileTime::from_unix_time(1_700_000_000 + seq, 0);
        filetime::set_file_mtime(&path, ts).unwrap();
    }

    #[test]
    fn test_third_party_captured_and_base_url_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, du) = make_inner(tmp.path(), false);
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic", "ANTHROPIC_AUTH_TOKEN": "sk-x", "ANTHROPIC_MODEL": "deepseek"}}),
        );
        assert!(r.tick());
        let stored = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
        let env = serde_json::from_str::<Value>(&stored).unwrap()["env"].clone();
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8787");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "sk-x");
        assert_eq!(env["ANTHROPIC_MODEL"], "deepseek");
        let captured = du.blocking_read();
        assert_eq!(
            captured.as_ref().unwrap().as_str(),
            "https://api.deepseek.com/anthropic"
        );
    }

    /// Upstream `3bae009c`: the rewrite keeps a 0600 file at 0600 whatever
    /// the umask, and writes through a symlinked settings.json.
    #[cfg(unix)]
    #[test]
    fn test_rewrite_keeps_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("dotfiles");
        std::fs::create_dir(&real_dir).unwrap();
        write_settings(
            &real_dir,
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic", "ANTHROPIC_AUTH_TOKEN": "sk-x"}}),
        );
        let real = real_dir.join("settings.json");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let (mut r, _du) = make_inner(tmp.path(), false);
        assert!(r.tick());

        assert!(link.is_symlink(), "settings.json must stay a symlink");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode {mode:o}");
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(stored["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8787");
        let leftovers: Vec<_> = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "settings.json")
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    /// A dangling symlink cannot be canonicalized; the write still goes to
    /// the link's target (relative to the link's directory), not over the link.
    #[cfg(unix)]
    #[test]
    fn test_write_through_a_dangling_symlink_keeps_the_link() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("dotfiles")).unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink("dotfiles/settings.json", &link).unwrap();
        assert!(!link.exists(), "the link must dangle");

        let (r, _du) = make_inner(tmp.path(), false);
        r.atomic_write(&json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:8787"}}));

        assert!(link.is_symlink(), "settings.json must stay a symlink");
        let real = tmp.path().join("dotfiles").join("settings.json");
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(stored["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8787");
    }

    #[test]
    fn test_no_rewrite_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, _du) = make_inner(tmp.path(), false);
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic"}}),
        );
        assert!(r.tick());
        // Atomic write rewrites base_url to proxy; second tick must be a no-op.
        assert!(!r.tick());
    }

    #[test]
    fn test_proxy_own_url_spellings_are_not_captured() {
        for url in [
            "http://127.0.0.1:8787",
            "http://127.0.0.1:8787/",
            "http://127.0.0.1:8787/v1",
            "http://localhost:8787",
            "http://LOCALHOST:8787/v1/",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (mut r, du) = make_inner(tmp.path(), false);
            write_settings(tmp.path(), json!({"env": {"ANTHROPIC_BASE_URL": url}}));
            assert!(!r.tick(), "{url} is the proxy itself");
            assert!(du.blocking_read().is_none(), "{url} captured");
        }
    }

    #[test]
    fn test_other_ports_and_hosts_are_still_captured() {
        // `[::1]` is a different socket from the `127.0.0.1` the proxy binds.
        for url in [
            "http://127.0.0.1:8788",
            "http://localhost:9999/v1",
            "https://127.0.0.1:8787",
            "http://[::1]:8787",
            "https://api.deepseek.com/anthropic",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (mut r, du) = make_inner(tmp.path(), false);
            write_settings(tmp.path(), json!({"env": {"ANTHROPIC_BASE_URL": url}}));
            assert!(r.tick(), "{url} must be captured");
            assert!(du.blocking_read().is_some(), "{url} not captured");
        }
    }

    #[test]
    fn test_ipv6_proxy_address_is_self_only_for_ipv6_bind() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, du) = make_inner(tmp.path(), false);
        r.proxy_url = "http://[::1]:8787".into();
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "http://[::1]:8787"}}),
        );
        assert!(!r.tick());
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:8787"}}),
        );
        assert!(r.tick());
        assert_eq!(
            du.blocking_read().as_ref().unwrap().as_str(),
            "http://127.0.0.1:8787/"
        );
    }

    #[test]
    fn test_switching_provider_recaptures() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, du) = make_inner(tmp.path(), false);
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic", "ANTHROPIC_AUTH_TOKEN": "sk-d"}}),
        );
        assert!(r.tick());
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.kimi.com/anthropic", "ANTHROPIC_AUTH_TOKEN": "sk-k"}}),
        );
        assert!(r.tick());
        let captured = du.blocking_read();
        assert_eq!(
            captured.as_ref().unwrap().as_str(),
            "https://api.kimi.com/anthropic"
        );
        let stored = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["env"]["ANTHROPIC_AUTH_TOKEN"],
            "sk-k"
        );
    }

    #[test]
    fn test_official_left_direct_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, _du) = make_inner(tmp.path(), false);
        write_settings(tmp.path(), json!({"env": {}}));
        assert!(!r.tick());
        let stored = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["env"],
            json!({})
        );
    }

    #[test]
    fn test_official_routed_when_opted_in() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, du) = make_inner(tmp.path(), true);
        write_settings(tmp.path(), json!({"env": {}}));
        assert!(r.tick());
        let stored = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:8787"
        );
        let captured = du.blocking_read();
        assert_eq!(
            captured.as_ref().unwrap().as_str(),
            "https://api.anthropic.com/"
        );
    }

    #[test]
    fn test_missing_file_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, _du) = make_inner(tmp.path(), false);
        assert!(!r.tick());
    }

    #[test]
    fn test_non_string_base_url_does_not_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, _du) = make_inner(tmp.path(), false);
        write_settings(tmp.path(), json!({"env": {"ANTHROPIC_BASE_URL": 1234}}));
        assert!(!r.tick());
    }

    #[test]
    fn test_transient_invalid_json_retries_next_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut r, _du) = make_inner(tmp.path(), false);
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, "{not valid json").unwrap();
        assert!(!r.tick());
        assert!(r.last_mtime_ns.lock().unwrap().is_none());
        write_settings(
            tmp.path(),
            json!({"env": {"ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic"}}),
        );
        assert!(r.tick());
    }
}
