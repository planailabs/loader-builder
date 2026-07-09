//! The process sidecar: a registry of the processes the loader launched and is
//! responsible for stopping.
//!
//! Teardown consults this so it knows EXACTLY what it started — the control-plane
//! daemon, electron, llmfit, the FHS child — instead of inferring the set from
//! process topology alone. Each entry is a *root*; its children and grandchildren
//! (e.g. the daemon's ollama / open-webui / llama.cpp services) are reached by
//! walking the root's subtree during the reap. The registry gives teardown a
//! definitive, labelled starting set so it isn't blindly sweeping `/proc`.
//!
//! A process leaves the registry when we `wait()` it ourselves (the project's
//! graceful stop) via [`untrack`], or when teardown has reaped it.

use std::process::{Child, Command};
use std::sync::{Mutex, OnceLock};

/// One tracked process root.
#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub label: String,
}

static REG: OnceLock<Mutex<Vec<Proc>>> = OnceLock::new();

fn reg() -> &'static Mutex<Vec<Proc>> {
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

/// Record a process root we launched. Returns the pid for convenience so call
/// sites can `let pid = track(child.id(), "electron");` inline.
pub fn track(pid: u32, label: &str) -> u32 {
    if let Ok(mut g) = reg().lock() {
        // Defensive: a recycled pid shouldn't double-register.
        g.retain(|p| p.pid != pid);
        g.push(Proc {
            pid,
            label: label.to_string(),
        });
    }
    pid
}

/// Drop a root from the registry — we stopped + `wait()`ed it ourselves, so
/// teardown needn't reap it again.
pub fn untrack(pid: u32) {
    if let Ok(mut g) = reg().lock() {
        g.retain(|p| p.pid != pid);
    }
}

/// A snapshot of the currently tracked roots, for teardown to act on.
pub fn snapshot() -> Vec<Proc> {
    reg().lock().map(|g| g.clone()).unwrap_or_default()
}

/// Spawn `cmd` and track the child as `label`. The common case — keeps the
/// "launch a managed process" intent in one place.
pub fn spawn_tracked(cmd: &mut Command, label: &str) -> std::io::Result<Child> {
    let child = cmd.spawn()?;
    track(child.id(), label);
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_untrack_snapshot_roundtrip() {
        // Use high synthetic pids unlikely to collide with the test runner's set.
        track(900001, "alpha");
        track(900002, "beta");
        track(900001, "alpha-again"); // re-track same pid → no duplicate
        let snap = snapshot();
        assert_eq!(
            snap.iter().filter(|p| p.pid == 900001).count(),
            1,
            "no dup for re-tracked pid"
        );
        assert!(snap.iter().any(|p| p.pid == 900002 && p.label == "beta"));
        untrack(900001);
        untrack(900002);
        let snap = snapshot();
        assert!(
            !snap.iter().any(|p| p.pid == 900001 || p.pid == 900002),
            "both untracked"
        );
    }
}
