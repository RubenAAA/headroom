//! Find a tool binary on `PATH`, never in the current directory.
//!
//! A relative `PATH` entry (`.`, `bin`, or an empty one, which means the cwd)
//! resolves against the cwd, and the cwd is usually the project being worked
//! on. A file there named `ast-grep` or `difft` would run in place of the real
//! tool, and the pinned cache would never be consulted (upstream `7a0f15f5`).
//! Such entries are skipped, and so is an absolute entry that is the cwd.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The first `candidates` file on `PATH`, searching absolute entries other
/// than the cwd. Directories are walked in order, candidates within each.
pub fn which_outside_cwd(candidates: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let cwd = std::env::current_dir().ok();
    which_in(&path, cwd.as_deref(), candidates)
}

fn which_in(path: &OsStr, cwd: Option<&Path>, candidates: &[&str]) -> Option<PathBuf> {
    let cwd = cwd.and_then(|d| d.canonicalize().ok());
    for dir in std::env::split_paths(path) {
        if !dir.is_absolute() || (cwd.is_some() && dir.canonicalize().ok() == cwd) {
            continue;
        }
        for candidate in candidates {
            let exe = if cfg!(target_os = "windows") && !candidate.ends_with(".exe") {
                format!("{candidate}.exe")
            } else {
                (*candidate).to_string()
            };
            let full = dir.join(exe);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_in(dir: &Path) -> PathBuf {
        let exe = if cfg!(target_os = "windows") {
            "faketool.exe"
        } else {
            "faketool"
        };
        let p = dir.join(exe);
        std::fs::write(&p, b"").unwrap();
        p
    }

    /// `.`, an empty entry, a relative `bin`, and the cwd named absolutely
    /// all point at the project directory; none of them may supply the tool.
    #[test]
    fn relative_entries_and_the_cwd_are_skipped() {
        let cwd = tempfile::tempdir().unwrap();
        tool_in(cwd.path());
        std::fs::create_dir(cwd.path().join("bin")).unwrap();
        tool_in(&cwd.path().join("bin"));
        let real = tempfile::tempdir().unwrap();
        let want = tool_in(real.path());

        let only_cwd = std::env::join_paths([
            PathBuf::from("."),
            PathBuf::new(),
            PathBuf::from("bin"),
            cwd.path().to_path_buf(),
        ])
        .unwrap();
        assert_eq!(which_in(&only_cwd, Some(cwd.path()), &["faketool"]), None);

        let with_real = std::env::join_paths([
            PathBuf::from("."),
            PathBuf::new(),
            cwd.path().to_path_buf(),
            real.path().to_path_buf(),
        ])
        .unwrap();
        assert_eq!(
            which_in(&with_real, Some(cwd.path()), &["faketool"]),
            Some(want)
        );
    }

    /// An absolute entry outside the cwd is used as before.
    #[test]
    fn an_absolute_entry_outside_the_cwd_is_used() {
        let cwd = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        let want = tool_in(real.path());
        let path = std::env::join_paths([real.path()]).unwrap();
        assert_eq!(
            which_in(&path, Some(cwd.path()), &["other", "faketool"]),
            Some(want)
        );
    }
}
