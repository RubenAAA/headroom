//! `headroom profile` end to end, through the real binary against a temp
//! HOME and a fake usage endpoint: setup links the shared setup into the hub
//! without touching real files, the auto launcher picks by folder then by
//! quota, `map` keeps the file's comments, and `switch` stays refused until
//! the file allows it, then exchanges exactly the logins.
//!
//! Leaves `target/profiles-e2e/report.txt`, the CLI output of every step.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FAR_FUTURE_MS: i64 = 4_102_444_800_000; // 2100-01-01

struct Env {
    home: tempfile::TempDir,
    usage_url: String,
    antigravity_url: String,
    report: String,
}

impl Env {
    fn h(&self) -> PathBuf {
        self.home.path().to_path_buf()
    }

    fn profiles(&self) -> PathBuf {
        self.h().join(".config/headroom/profiles.toml")
    }

    fn run(&mut self, args: &[&str], cwd: &Path) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_headroom"))
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", self.h())
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("XDG_STATE_HOME", self.h().join(".state"))
            .env("XDG_CONFIG_HOME", self.h().join(".config"))
            .env("HEADROOM_PROFILE_USAGE_URL", &self.usage_url)
            .env("HEADROOM_AGY_MODELS_URL", &self.antigravity_url)
            .env(
                "HEADROOM_AGY_TOKEN_FILE",
                self.h()
                    .join(".gemini/antigravity-cli/antigravity-oauth-token"),
            )
            .output()
            .expect("headroom runs");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let home = self.h().display().to_string();
        let _ = writeln!(
            self.report,
            "$ headroom {}\n{}",
            args.join(" "),
            text.replace(&home, "$HOME")
        );
        (out.status.success(), text)
    }

    fn resolve(
        &mut self,
        launcher: &str,
        cwd: &Path,
    ) -> std::collections::BTreeMap<String, String> {
        let (ok, text) = self.run(
            &[
                "profile",
                "resolve",
                "--launcher",
                launcher,
                "--cwd",
                cwd.to_str().unwrap(),
            ],
            cwd,
        );
        assert!(ok, "{text}");
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Age every cached reading past its five-minute life.
    fn age_readings(&self) {
        let file = self.h().join(".state/headroom/profiles-usage.json");
        let mut cache: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for usage in cache["profiles"].as_object_mut().unwrap().values_mut() {
            usage["observed_at"] = json!(1);
        }
        std::fs::write(&file, cache.to_string()).unwrap();
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn login(dir: &Path, token: &str, email: &str, claude_json: &Path) {
    write(
        &dir.join(".credentials.json"),
        &json!({"claudeAiOauth": {"accessToken": token, "refreshToken": format!("r-{token}"),
                "expiresAt": FAR_FUTURE_MS, "subscriptionType": "pro"}})
        .to_string(),
    );
    write(
        claude_json,
        &json!({"oauthAccount": {"emailAddress": email}, "mcpServers": {"keep": token}})
            .to_string(),
    );
}

fn usage(session: f64, weekly: f64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"limits": [
        {"kind": "session", "percent_precise": session, "resets_at": "2099-01-01T00:00:00+00:00"},
        {"kind": "weekly_all", "percent_precise": weekly, "resets_at": "2099-01-02T00:00:00+00:00"},
    ]}))
}

async fn serve_usage(server: &MockServer, readings: &[(&str, f64, f64)]) {
    server.reset().await;
    for (token, session, weekly) in readings {
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(usage(*session, *weekly))
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/antigravity"))
        .and(header("authorization", "Bearer agy-token"))
        .and(header("user-agent", "antigravity"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": {
            "claude-sonnet": {"quotaInfo": {
                "remainingFraction": 1.0,
                "resetTime": "2099-01-01T00:00:00Z"
            }},
            "gemini-pro": {"quotaInfo": {
                "resetTime": "2099-01-02T00:00:00Z"
            }}
        }})))
        .mount(server)
        .await;
}

const PROFILE_FILE: &str = r#"# my accounts
hub = "default"
shared = ["settings.json", "agents", "skills", "hooks", "projects"]
auto_launcher = "cclaude"

[profiles.default]
dir = "~/.claude"
launcher = "cclaude"
flags = ["--context"]

[profiles.personal]
dir = "~/.claude-personal"
launcher = "claude-personal"
flags = ["--context", "--dangerously-skip-permissions"]

[profiles.work]
dir = "~/.claude-work"
launcher = "claude-work"
flags = ["--context"]

# folders keep this comment
[map]

[pool]
members = ["default", "personal", "work"]
threshold = 90

[switch]
global = false
"#;

#[tokio::test(flavor = "multi_thread")]
async fn profiles_end_to_end() {
    let server = MockServer::start().await;
    let mut env = Env {
        home: tempfile::tempdir().unwrap(),
        usage_url: format!("{}/usage", server.uri()),
        antigravity_url: format!("{}/antigravity", server.uri()),
        report: String::new(),
    };
    let h = env.h();
    write(&env.profiles(), PROFILE_FILE);
    write(
        &h.join(".gemini/antigravity-cli/antigravity-oauth-token"),
        &json!({
            "auth_method": "oauth",
            "id_token_email": "agy@example.test",
            "token": {
                "access_token": "agy-token",
                "expiry": "2100-01-01T00:00:00Z",
                "refresh_token": "unused"
            }
        })
        .to_string(),
    );

    // The hub holds the setup; personal has a real skills dir of its own and
    // a hooks link that leads elsewhere; work does not exist yet.
    write(&h.join(".claude/settings.json"), "{}");
    write(&h.join(".claude/agents/a.md"), "agent");
    write(&h.join(".claude/skills/s/SKILL.md"), "skill");
    write(&h.join(".claude/hooks/h.sh"), "hook");
    write(&h.join(".claude/projects/p/s.jsonl"), "{}\n");
    write(
        &h.join(".claude-personal/skills/mine/SKILL.md"),
        "own skill",
    );
    std::fs::create_dir_all(h.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(h.join("elsewhere"), h.join(".claude-personal/hooks")).unwrap();
    let bin = h.join("bin");
    write(&bin.join("claude-launcher"), "#!/bin/sh\n");
    login(
        &h.join(".claude"),
        "tok-default",
        "d@example.test",
        &h.join(".claude.json"),
    );
    login(
        &h.join(".claude-personal"),
        "tok-personal",
        "p@example.test",
        &h.join(".claude-personal/.claude.json"),
    );

    // ── setup ──
    let bin_arg = bin.to_str().unwrap().to_string();
    let (ok, text) = env.run(
        &["profile", "setup", "--dry-run", "--bin-dir", &bin_arg],
        &h,
    );
    assert!(ok, "{text}");
    assert!(
        !h.join(".claude-work").exists(),
        "a dry run changes nothing"
    );
    let (ok, text) = env.run(&["profile", "setup", "--bin-dir", &bin_arg], &h);
    assert!(ok, "{text}");
    let link = |p: &str| std::fs::read_link(h.join(p)).ok();
    assert_eq!(
        link(".claude-work/projects"),
        Some(h.join(".claude/projects"))
    );
    assert_eq!(
        link(".claude-personal/settings.json"),
        Some(h.join(".claude/settings.json"))
    );
    assert!(
        h.join(".claude-personal/skills/mine/SKILL.md").is_file(),
        "a real dir is never replaced"
    );
    assert_eq!(
        link(".claude-personal/hooks"),
        Some(h.join("elsewhere")),
        "no relink unasked"
    );
    assert_eq!(
        link("bin/claude-work"),
        Some(PathBuf::from("claude-launcher"))
    );
    let (ok, text) = env.run(&["profile", "setup", "--relink", "--bin-dir", &bin_arg], &h);
    assert!(ok, "{text}");
    assert_eq!(
        link(".claude-personal/hooks"),
        Some(h.join(".claude/hooks"))
    );
    assert!(
        h.join("elsewhere").is_dir(),
        "relink moves the link, not its target"
    );
    login(
        &h.join(".claude-work"),
        "tok-work",
        "w@example.test",
        &h.join(".claude-work/.claude.json"),
    );

    // ── resolve: pinned launchers, folder bindings ──
    let r = env.resolve("claude-work", &h);
    assert_eq!(r["profile"], "work");
    assert_eq!(
        r["config_dir"],
        h.join(".claude-work").display().to_string()
    );
    assert_eq!(r["reason"], "pinned launcher");
    let client = h.join("code/client/src");
    std::fs::create_dir_all(&client).unwrap();
    let (ok, text) = env.run(
        &[
            "profile",
            "map",
            "work",
            h.join("code/client").to_str().unwrap(),
        ],
        &h,
    );
    assert!(ok, "{text}");
    let file = std::fs::read_to_string(env.profiles()).unwrap();
    assert!(file.contains("# folders keep this comment"), "{file}");
    assert!(file.contains("\"~/code/client\" = \"work\""), "{file}");
    let r = env.resolve("cclaude", &client);
    assert_eq!(r["profile"], "work", "{r:?}");
    assert!(r["reason"].starts_with("mapped"), "{r:?}");
    assert_eq!(
        r["flags"], "--context",
        "the launcher's own flags, not the account's"
    );
    let (ok, text) = env.run(&["profile", "map", "nobody"], &h);
    assert!(!ok && text.contains("no profile"), "{text}");

    // ── the pool ──
    serve_usage(
        &server,
        &[
            ("tok-default", 95.0, 40.0),
            ("tok-personal", 20.0, 30.0),
            ("tok-work", 0.0, 100.0),
        ],
    )
    .await;
    let r = env.resolve("cclaude", &h);
    assert_eq!(r["profile"], "personal", "{r:?}");
    assert_eq!(
        r["config_dir"],
        h.join(".claude-personal").display().to_string()
    );
    // Sticky while under the threshold, even when another has more room.
    serve_usage(
        &server,
        &[
            ("tok-default", 0.0, 0.0),
            ("tok-personal", 60.0, 30.0),
            ("tok-work", 0.0, 100.0),
        ],
    )
    .await;
    env.age_readings();
    let r = env.resolve("cclaude", &h);
    assert_eq!(r["profile"], "personal", "{r:?}");
    assert!(r["reason"].contains("staying"), "{r:?}");
    // Past it, the least used member.
    serve_usage(
        &server,
        &[
            ("tok-default", 10.0, 50.0),
            ("tok-personal", 92.0, 30.0),
            ("tok-work", 0.0, 100.0),
        ],
    )
    .await;
    env.age_readings();
    let r = env.resolve("cclaude", &h);
    assert_eq!(r["profile"], "default", "{r:?}");
    assert_eq!(
        r["config_dir"], "",
        "~/.claude runs without CLAUDE_CONFIG_DIR"
    );
    let (ok, text) = env.run(&["profile", "status", "--json"], &h);
    assert!(ok, "{text}");
    let status: Value = serde_json::from_str(&text).unwrap();
    let row = |name: &str| {
        status["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["profile"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(row("default")["pool_current"], true);
    assert_eq!(row("work")["load"], 100.0);
    let agy_limit = |name: &str| {
        status["antigravity"]["limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|limit| limit["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(agy_limit("agy claude")["percent"], 0.0);
    assert_eq!(agy_limit("agy gemini")["percent"], 100.0);
    let (ok, _) = env.run(&["profile", "status"], &h);
    assert!(ok);
    serve_usage(
        &server,
        &[
            ("tok-default", 91.0, 90.0),
            ("tok-personal", 92.0, 90.0),
            ("tok-work", 93.0, 90.0),
        ],
    )
    .await;
    env.age_readings();
    let r = env.resolve("cclaude", &h);
    assert!(r["reason"].contains("agy-claude"), "{r:?}");
    let (ok, text) = env.run(
        &["profile", "unmap", h.join("code/client").to_str().unwrap()],
        &h,
    );
    assert!(ok, "{text}");
    assert_eq!(env.resolve("cclaude", &client)["profile"], "default");

    // ── switch ──
    let (ok, text) = env.run(&["profile", "switch", "default", "work"], &h);
    assert!(!ok && text.contains("global = true"), "{text}");
    let file = std::fs::read_to_string(env.profiles()).unwrap();
    write(
        &env.profiles(),
        &file.replace("global = false", "global = true"),
    );
    let (ok, text) = env.run(&["profile", "switch", "default", "work"], &h);
    assert!(ok, "{text}");
    let read = |p: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(h.join(p)).unwrap()).unwrap()
    };
    assert_eq!(
        read(".claude/.credentials.json")["claudeAiOauth"]["accessToken"],
        "tok-work"
    );
    assert_eq!(
        read(".claude-work/.credentials.json")["claudeAiOauth"]["accessToken"],
        "tok-default"
    );
    assert_eq!(
        read(".claude.json")["oauthAccount"]["emailAddress"],
        "w@example.test"
    );
    assert_eq!(
        read(".claude.json")["mcpServers"]["keep"],
        "tok-default",
        "only the login moves"
    );
    assert!(
        !h.join(".claude/.oauth_refresh.lock").exists(),
        "locks are released"
    );

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/profiles-e2e");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("report.txt"), &env.report).unwrap();
}
