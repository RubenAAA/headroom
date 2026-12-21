//! `headroom profile`: Claude Code account profiles (see
//! `headroom_proxy::profiles` for the model).

use std::path::{Path, PathBuf};

use clap::Subcommand;
use headroom_proxy::profiles::{self, POOL, Profiles, USAGE_TTL_SECS, UsageCache, now_unix, tilde};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum ProfileCommand {
    /// Every profile's account, usage and pool state (the dashboard).
    Status {
        /// Read usage now instead of using a reading under five minutes old.
        #[arg(long)]
        refresh: bool,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create profile dirs, link the shared setup into the hub, and add a
    /// launcher symlink per profile.
    Setup {
        /// Show what would change and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Repoint symlinks that lead somewhere else. Real files are never
        /// touched.
        #[arg(long)]
        relink: bool,
        /// Where the launcher symlinks go (default ~/.local/bin).
        #[arg(long)]
        bin_dir: Option<PathBuf>,
    },
    /// Which profile a launcher should start, as KEY=VALUE lines
    /// (`profile`, `config_dir`, `flags`, `reason`). For `claude-launcher`.
    Resolve {
        #[arg(long)]
        launcher: String,
        /// Folder the session starts in (default: the current one).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Bind a folder (default: the current one) to a profile, or to `pool`.
    /// With no arguments, list the bindings.
    Map {
        profile: Option<String>,
        dir: Option<PathBuf>,
    },
    /// Remove a folder's binding (default: the current folder).
    Unmap { dir: Option<PathBuf> },
    /// Exchange two profiles' logins under their running sessions. Needs
    /// `[switch] global = true`.
    Switch { a: String, b: String },
}

fn load() -> Result<Profiles> {
    let path = profiles::config_path();
    match Profiles::load(&path)? {
        Some(p) => Ok(p),
        None => Err(format!(
            "no profile file at {}; start from contrib/claude/profiles.example.toml",
            tilde(&path)
        )
        .into()),
    }
}

pub fn run(command: ProfileCommand) -> Result<()> {
    match command {
        ProfileCommand::Status { refresh, json } => status(refresh, json),
        ProfileCommand::Setup {
            dry_run,
            relink,
            bin_dir,
        } => setup(dry_run, relink, bin_dir),
        ProfileCommand::Resolve { launcher, cwd } => resolve(&launcher, cwd),
        ProfileCommand::Map { profile, dir } => map(profile, dir),
        ProfileCommand::Unmap { dir } => unmap(dir),
        ProfileCommand::Switch { a, b } => {
            let p = load()?;
            profiles::switch_logins(&p, &a, &b)?;
            println!("{a} and {b} exchanged logins.");
            for name in [&a, &b] {
                if let Some(account) = profiles::signed_in_as(&p, name) {
                    println!("  {name}: {account}");
                }
            }
            Ok(())
        }
    }
}

fn refreshed_cache(p: &Profiles, ttl: i64, force: bool) -> UsageCache {
    let mut cache = UsageCache::load();
    if profiles::refresh_usage(p, &mut cache, ttl, now_unix(), force)
        && let Err(e) = cache.save()
    {
        eprintln!("headroom: could not save usage readings: {e}");
    }
    cache
}

fn status(refresh: bool, json: bool) -> Result<()> {
    let p = load()?;
    let cache = refreshed_cache(&p, if refresh { 0 } else { USAGE_TTL_SECS }, refresh);
    let now = now_unix();
    if json {
        let rows: Vec<_> = p
            .profiles
            .iter()
            .map(|(name, profile)| {
                let usage = cache.profiles.get(name);
                serde_json::json!({
                    "profile": name,
                    "launcher": profile.launcher,
                    "dir": p.dir(name),
                    "hub": *name == p.hub,
                    "pool_member": p.pool.members.contains(name),
                    "pool_current": cache.pool_current.as_deref() == Some(name.as_str()),
                    "load": usage.and_then(|u| u.load(now)),
                    "usage": usage,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "now": now,
                "pool": {"members": p.pool.members, "threshold": p.pool.threshold},
                "map": p.map,
                "profiles": rows,
                "antigravity": cache.antigravity,
            }))?
        );
        return Ok(());
    }
    for (name, profile) in &p.profiles {
        let mut tags = Vec::new();
        if *name == p.hub {
            tags.push("hub".to_string());
        }
        if cache.pool_current.as_deref() == Some(name.as_str()) {
            tags.push("pool pick".to_string());
        } else if p.pool.members.contains(name) {
            tags.push("pool".to_string());
        }
        let tags = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        println!(
            "{name}  ({}, {}){tags}",
            profile.launcher,
            tilde(&p.dir(name))
        );
        if let Some(account) = profiles::signed_in_as(&p, name) {
            println!("  {account}");
        }
        let Some(usage) = cache.profiles.get(name) else {
            println!("  no reading");
            continue;
        };
        for limit in &usage.limits {
            let reset = limit
                .resets_at
                .filter(|r| *r > now)
                .map(|r| format!("  resets in {}", span(r - now)))
                .unwrap_or_default();
            let percent = if limit.resets_at.is_some_and(|r| r <= now) {
                0.0
            } else {
                limit.percent
            };
            println!(
                "  {:<10} {} {:>3.0}%{reset}",
                limit.name,
                bar(percent),
                percent
            );
        }
        if usage.observed_at > 0 {
            println!("  read {} ago", span(now - usage.observed_at));
        }
        if let Some(error) = &usage.error {
            println!("  last read failed: {error}");
        }
    }
    println!("\nantigravity (agy)");
    if let Some(usage) = &cache.antigravity {
        for limit in &usage.limits {
            let reset = limit
                .resets_at
                .filter(|reset| *reset > now)
                .map(|reset| format!("  resets in {}", span(reset - now)))
                .unwrap_or_default();
            let percent = if limit.resets_at.is_some_and(|reset| reset <= now) {
                0.0
            } else {
                limit.percent
            };
            println!(
                "  {:<10} {} {:>3.0}%{reset}",
                limit.name,
                bar(percent),
                percent
            );
        }
        if usage.observed_at > 0 {
            println!("  read {} ago", span(now - usage.observed_at));
        }
        if let Some(error) = &usage.error {
            println!("  last read failed: {error}");
        }
    } else {
        println!("  no reading");
    }
    if !p.map.is_empty() {
        println!("\nfolders:");
        for (dir, target) in &p.map {
            println!("  {dir} -> {target}");
        }
    }
    Ok(())
}

fn bar(percent: f64) -> String {
    let filled = ((percent.clamp(0.0, 100.0) / 10.0).round()) as usize;
    format!("[{}{}]", "#".repeat(filled), ".".repeat(10 - filled))
}

fn span(secs: i64) -> String {
    let secs = secs.max(0);
    match secs {
        s if s < 90 => format!("{s}s"),
        s if s < 5400 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d{}h", s / 86_400, (s % 86_400) / 3600),
    }
}

fn setup(dry_run: bool, relink: bool, bin_dir: Option<PathBuf>) -> Result<()> {
    let p = load()?;
    let bin = bin_dir.unwrap_or_else(|| profiles::home().join(".local").join("bin"));
    let steps = profiles::plan_setup(&p, relink, Some(&bin));
    for step in &steps {
        println!("{step}");
    }
    if dry_run {
        println!("(dry run: nothing changed)");
        return Ok(());
    }
    profiles::apply_setup(&steps)?;
    let skipped = steps
        .iter()
        .filter(|s| matches!(s, profiles::Step::Skip { .. }))
        .count();
    if skipped > 0 {
        println!(
            "{skipped} entr{} left as they are",
            if skipped == 1 { "y" } else { "ies" }
        );
    }
    Ok(())
}

fn resolve(launcher: &str, cwd: Option<PathBuf>) -> Result<()> {
    let p = load()?;
    let cwd = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    // The launcher waits on this: one quick read when the readings are stale,
    // never a wait on a profile that is backing off.
    let (resolved, cache) = profiles::resolve(&p, launcher, &cwd, || {
        refreshed_cache(&p, USAGE_TTL_SECS, false)
    })?;
    if let Some(cache) = cache
        && let Err(e) = cache.save()
    {
        eprintln!("headroom: could not save the pool pick: {e}");
    }
    println!("profile={}", resolved.profile);
    println!(
        "config_dir={}",
        resolved
            .config_dir
            .as_deref()
            .map(Path::display)
            .map(|d| d.to_string())
            .unwrap_or_default()
    );
    println!("flags={}", resolved.flags.join(" "));
    println!("reason={}", resolved.reason);
    Ok(())
}

/// The folder as it goes in the file: absolute, `~/` for the home dir.
fn map_key(dir: Option<PathBuf>) -> Result<String> {
    let dir = match dir {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let dir = std::fs::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(tilde(&dir))
}

fn edit_map(p: &Profiles, change: impl FnOnce(&mut toml_edit::Table)) -> Result<()> {
    let text = std::fs::read_to_string(&p.path)?;
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    if !doc.contains_key("map") {
        doc["map"] = toml_edit::table();
    }
    let table = doc["map"]
        .as_table_mut()
        .ok_or("[map] in the profile file is not a table")?;
    change(table);
    let updated = doc.to_string();
    // Refuse to write a file the loader would then reject.
    let probe = std::env::temp_dir().join(format!("headroom-profiles-{}.toml", std::process::id()));
    std::fs::write(&probe, &updated)?;
    let checked = Profiles::load(&probe);
    let _ = std::fs::remove_file(&probe);
    checked?;
    std::fs::write(&p.path, updated)?;
    Ok(())
}

fn map(profile: Option<String>, dir: Option<PathBuf>) -> Result<()> {
    let p = load()?;
    let Some(profile) = profile else {
        if p.map.is_empty() {
            println!("No folder bindings.");
        }
        for (dir, target) in &p.map {
            println!("{dir} -> {target}");
        }
        return Ok(());
    };
    if profile != POOL && !p.profiles.contains_key(&profile) {
        return Err(format!("no profile `{profile}`").into());
    }
    let key = map_key(dir)?;
    edit_map(&p, |table| {
        table[key.as_str()] = toml_edit::value(profile.as_str());
    })?;
    println!("{key} -> {profile}");
    Ok(())
}

fn unmap(dir: Option<PathBuf>) -> Result<()> {
    let p = load()?;
    let key = map_key(dir)?;
    if !p.map.contains_key(&key) {
        return Err(format!("{key} has no binding").into());
    }
    edit_map(&p, |table| {
        table.remove(&key);
    })?;
    println!("{key}: binding removed");
    Ok(())
}
