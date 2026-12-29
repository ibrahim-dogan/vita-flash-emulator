//! Whether a game's ActionScript 3 is compiled (`avm2::jit`), and the watch
//! over it: a game that brings the app down while its code is compiled runs
//! without that from then on, unless its settings say otherwise.
//!
//! A note says which game runs and since when. If it's still there at the next
//! start, the app was closed, or it crashed; only a crash leaves a dump.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Compiler;
use crate::platform::data_dir;

fn note() -> PathBuf {
    data_dir().join("compiled_run.txt")
}

fn crashed_games() -> PathBuf {
    data_dir().join("compiler_off.txt")
}

/// Whether to compile this game's code.
pub fn wanted(mode: Compiler, key: &str) -> bool {
    match mode {
        Compiler::On => true,
        Compiler::Off => false,
        Compiler::Auto => !has_crashed(key),
    }
}

/// Whether the game crashed with compiled code before.
pub fn has_crashed(key: &str) -> bool {
    std::fs::read_to_string(crashed_games()).is_ok_and(|list| list.lines().any(|l| l == key))
}

fn remember(key: &str) {
    if has_crashed(key) {
        return;
    }
    tracing::warn!("{key} crashed with compiled code, which stays off for it");
    let mut list = std::fs::read_to_string(crashed_games()).unwrap_or_default();
    list.push_str(key);
    list.push('\n');
    let _ = std::fs::write(crashed_games(), list);
}

/// A game starts with compiled code.
pub fn started(key: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let _ = std::fs::write(note(), format!("{now}\n{key}"));
}

/// The game ended as it should.
pub fn ended() {
    let _ = std::fs::remove_file(note());
}

/// The running game panicked. Returns whether it had compiled code.
pub fn panicked(key: &str) -> bool {
    let compiled = note().exists();
    if compiled {
        remember(key);
        ended();
    }
    compiled
}

/// At the app's start: the game that crashed it the last time, if its code was
/// compiled.
pub fn crashed_last_time() -> Option<String> {
    let text = std::fs::read_to_string(note()).ok()?;
    ended();
    let (since, key) = text.split_once('\n')?;
    if !dumped_since(&dumps_dir(), since.parse().ok()?) {
        return None;
    }
    remember(key);
    Some(key.to_owned())
}

/// Where the system leaves its crash dumps.
fn dumps_dir() -> PathBuf {
    if cfg!(target_os = "vita") { PathBuf::from("ux0:data") } else { data_dir() }
}

/// Whether a homebrew app crashed at or after `since` (seconds since 1970):
/// `psp2core-<seconds>-<id>-eboot.bin.psp2dmp`.
fn dumped_since(dir: &Path, since: u64) -> bool {
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|entry| {
        let name = entry.file_name();
        name.to_str()
            .and_then(|n| n.strip_prefix("psp2core-"))
            .filter(|n| n.contains("eboot.bin"))
            .and_then(|n| n.split('-').next()?.parse::<u64>().ok())
            .is_some_and(|at| at >= since)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_new_dumps_only() {
        let dir = std::env::temp_dir().join(format!("rufflevita-dumps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["psp2core-1000-0x0002-eboot.bin.psp2dmp", "psp2core-3000-0x0003-SceShell.psp2dmp", "psp2core-x"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        assert!(dumped_since(&dir, 900));
        assert!(dumped_since(&dir, 1000));
        assert!(!dumped_since(&dir, 1001));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
