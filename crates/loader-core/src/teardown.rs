//! Teardown as a tiny explicit sidecar state machine.
//!
//! A run leaves two things behind: a tree of processes (the control-plane daemon
//! and its services — ollama / open-webui / llama.cpp — plus electron and its
//! helper processes) and the component mounts those processes execute from.
//! Unmount-while-busy is the failure we must avoid: one leftover grandchild
//! holding a single open file under a FUSE mount turns `fusermount -u` into a
//! lazy `-uz`, and the "safe to unplug" notification then lies while the kernel
//! keeps the squashfs alive in the background.
//!
//! So teardown walks three states in order, never skipping ahead:
//!
//! ```text
//! StopSession ─→ ReapTree ─→ Unmount
//! ```
//!
//! - **StopSession** — ask the project to stop its services gracefully. It holds
//!   the handles; a SIGTERM to the daemon lets it flush models + close cleanly.
//! - **ReapTree** — SIGTERM every remaining descendant, wait out a grace window,
//!   SIGKILL the survivors, and `waitpid`-reap them, so NOTHING still references a
//!   mount. Subtrees rooted at a "spared" pid (the live quitting splash) are left
//!   alone. Depends on this process being a [`become_subreaper`]: orphaned
//!   grandchildren must reparent to us to be visible + waitable.
//! - **Unmount** — drive each component mount through its own little state
//!   machine ([`MountState`]): `Unmounting → (Unmounted | Forcing → LazyDetached |
//!   Stuck)`, verifying the mountpoint actually cleared at each step. Lazy-detach
//!   is the last resort, and a dest still mounted afterwards is logged rather than
//!   silently treated as clean.
//!
//! Host-only: the FHS/NixOS child never tears down (it walks Stack → Done). The
//! host owns the mounts and, as the subreaper, owns the leftover process tree the
//! bwrap child orphaned to it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::lifecycle::Project;
use crate::{find_fusermount, is_mountpoint, log, Mount, MountKind};

/// How long the leftover process tree gets to honour SIGTERM before SIGKILL.
const REAP_GRACE: Duration = Duration::from_secs(8);

/// Drive the teardown state machine to completion (host-side). `spare` holds
/// process ids whose subtrees the reaper must NOT touch — the live quitting
/// splash window.
pub fn run(project: &mut dyn Project, mounts: &[Mount], spare: &[u32]) {
    project.teardown_session(); // StopSession — graceful, the project holds the handles.
    reap_tracked(REAP_GRACE, spare); // ReapTree — nothing may still hold a mount.
    unmount_all(mounts); // Unmount — verified.
}

/// Reap from the process sidecar. The roots are US (catches orphans reparented to
/// the subreaper) plus every tracked process — and, crucially, the WHOLE SUBTREE
/// of each tracked process, so a service that double-forked / `setsid`'d out of
/// our own subtree is still killed via its registered parent. The registry is the
/// authoritative starting set so teardown isn't blindly sweeping `/proc`.
fn reap_tracked(grace: Duration, spare: &[u32]) {
    let me = std::process::id();
    let tracked = crate::proc::snapshot();
    let mut roots = vec![me];
    for p in &tracked {
        if spare.contains(&p.pid) {
            continue;
        }
        log(&format!("teardown: stopping {} (pid {}) and its subtree", p.label, p.pid));
        roots.push(p.pid);
    }
    reap_roots(&roots, grace, spare);
    for p in &tracked {
        crate::proc::untrack(p.pid);
    }
}

/// Make THIS process a child subreaper so orphaned grandchildren — the services
/// the FHS/bwrap child spawned, electron's helper processes — reparent to us
/// instead of init when their parent exits. Without it the reaper can neither see
/// (they leave our /proc subtree) nor `waitpid` them. Idempotent; a no-op where
/// the prctl isn't available (non-Linux, or an old kernel).
pub fn become_subreaper() {
    #[cfg(target_os = "linux")]
    unsafe {
        // PR_SET_CHILD_SUBREAPER. Ignore the result: failure just means we fall
        // back to init-reparenting (the pre-existing behaviour), nothing breaks.
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

/// SIGTERM → grace → SIGKILL every process in the kill set of `roots` (each
/// non-self root plus the full descendant subtree of every root), then
/// `waitpid`-reap the ones that reparented to us. The set is recomputed each pass
/// so processes forked mid-shutdown are caught too; `spare` subtrees are skipped.
/// Off Linux this is a no-op (no /proc tree to walk; those platforms rely on the
/// graceful StopSession + a forced detach).
pub fn reap_roots(roots: &[u32], grace: Duration, spare: &[u32]) {
    let initial = kill_set(roots, spare);
    if initial.is_empty() {
        return;
    }
    log(&format!("teardown: stopping {} leftover process(es)", initial.len()));

    // Phase 1 — polite SIGTERM to the whole set; wait it out, reaping exits.
    for &pid in &initial {
        signal(pid, term_signal());
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        reap_zombies();
        let alive = kill_set(roots, spare);
        if alive.is_empty() {
            return;
        }
        // Re-sweep: a service may have forked a worker after the first signal.
        for &pid in &alive {
            signal(pid, term_signal());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Phase 2 — SIGKILL the survivors, then reap until the set clears. SIGKILLed
    // processes linger as zombies (visible in /proc) until waited; grandchildren
    // only become reapable once they reparent to us, so poll rather than reap once.
    for &pid in &kill_set(roots, spare) {
        signal(pid, kill_signal());
    }
    let hard_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        reap_zombies();
        let left = kill_set(roots, spare);
        if left.is_empty() {
            return;
        }
        if Instant::now() >= hard_deadline {
            log(&format!("teardown: {} process(es) survived SIGKILL: {left:?}", left.len()));
            return;
        }
        // Re-SIGKILL anything new that surfaced (a freshly reparented grandchild).
        for &pid in &left {
            signal(pid, kill_signal());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Reap the descendant tree of a single root (this process, by default). Thin
/// wrapper over [`reap_roots`]; kept for callers/tests that reap one subtree.
pub fn reap_descendants(grace: Duration, spare: &[u32]) {
    reap_roots(&[std::process::id()], grace, spare);
}

/// Where one mount is in its teardown. Each component mount is an independent
/// little state machine driven to a terminal state by [`drive_unmount`]:
///
/// ```text
/// Unmounting ─→ Unmounted            (clean unmount, dest cleared)
///     └──────→ Forcing ─→ LazyDetached   (busy: name detached, fs frees on last close)
///                  └────→ Stuck          (even a forced detach left it mounted)
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountState {
    /// The first clean unmount attempt.
    Unmounting,
    /// Clean unmount failed/left it busy — forcing (lazy / `-force`).
    Forcing,
    /// Terminal: the dest is no longer a mountpoint.
    Unmounted,
    /// Terminal: busy, detached lazily; the kernel frees the fs on the last close.
    LazyDetached,
    /// Terminal: still a mountpoint even after the forced detach.
    Stuck,
}

impl MountState {
    fn is_terminal(self) -> bool {
        matches!(self, MountState::Unmounted | MountState::LazyDetached | MountState::Stuck)
    }
}

/// Drive each component mount through its [`MountState`] machine, logging the
/// non-clean terminal states — never silently treating a busy mount as clean.
pub fn unmount_all(mounts: &[Mount]) {
    for m in mounts {
        match drive_unmount(m) {
            MountState::LazyDetached => log(&format!(
                "teardown: {} was busy — detached lazily, frees on last close",
                m.dest.display()
            )),
            MountState::Stuck => log(&format!(
                "teardown: {} still mounted after a forced detach — left as is",
                m.dest.display()
            )),
            _ => {}
        }
    }
}

/// Run ONE mount's state machine to a terminal state.
fn drive_unmount(m: &Mount) -> MountState {
    if matches!(m.kind, MountKind::None) {
        return MountState::Unmounted; // extracted / linked-in-place: nothing to detach
    }
    let mut state = MountState::Unmounting;
    while !state.is_terminal() {
        state = match state {
            MountState::Unmounting => {
                if clean_unmount(m) && !is_mountpoint(&m.dest) {
                    MountState::Unmounted
                } else {
                    MountState::Forcing
                }
            }
            MountState::Forcing => {
                force_unmount(m);
                if is_mountpoint(&m.dest) {
                    MountState::Stuck
                } else {
                    MountState::LazyDetached
                }
            }
            terminal => terminal,
        };
    }
    state
}

/// The polite unmount for a mount kind (`fusermount -u` / `hdiutil detach`).
fn clean_unmount(m: &Mount) -> bool {
    match m.kind {
        MountKind::Fuse => {
            let fm = find_fusermount().unwrap_or_else(|| "fusermount".into());
            status_ok(Command::new(&fm).arg("-u").arg(&m.dest))
        }
        MountKind::Dmg => status_ok(Command::new("hdiutil").arg("detach").arg(&m.dest)),
        MountKind::None => true,
    }
}

/// The forced fallback: lazy FUSE detach / `hdiutil detach -force`.
fn force_unmount(m: &Mount) {
    match m.kind {
        MountKind::Fuse => {
            let fm = find_fusermount().unwrap_or_else(|| "fusermount".into());
            let _ = status_ok(Command::new(&fm).arg("-uz").arg(&m.dest));
        }
        MountKind::Dmg => {
            let _ = status_ok(Command::new("hdiutil").arg("detach").arg("-force").arg(&m.dest));
        }
        MountKind::None => {}
    }
}

fn status_ok(cmd: &mut Command) -> bool {
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

/// Reclaim stale component mounts a crashed prior run left under `dir`, BEFORE we
/// mount fresh over them. We hold the single-instance lock, so anything still
/// mounted here is ours to detach. Returns the dests that could NOT be cleared
/// (still a mountpoint after a forced/lazy detach) — a non-empty list means the
/// caller should refuse to start rather than silently mount over a busy dest.
pub fn reclaim_stale_mounts(dir: &Path) -> Vec<PathBuf> {
    let mut stuck = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return stuck;
    };
    for e in rd.flatten() {
        let p = e.path();
        if !is_mountpoint(&p) {
            continue;
        }
        log(&format!("teardown: reclaiming stale mount {}", p.display()));
        #[cfg(unix)]
        crate::detach_stale_mount(&p);
        if is_mountpoint(&p) {
            stuck.push(p);
        }
    }
    stuck
}

// ---- process-tree primitives -------------------------------------------------

#[cfg(unix)]
fn term_signal() -> libc::c_int {
    libc::SIGTERM
}
#[cfg(unix)]
fn kill_signal() -> libc::c_int {
    libc::SIGKILL
}
#[cfg(not(unix))]
fn term_signal() -> i32 {
    0
}
#[cfg(not(unix))]
fn kill_signal() -> i32 {
    0
}

/// Send `sig` to one pid. An already-exited pid just yields ESRCH — harmless.
#[cfg(unix)]
fn signal(pid: u32, sig: libc::c_int) {
    // SAFETY: a plain kill(2) on a pid we launched (or its descendant).
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}
#[cfg(not(unix))]
fn signal(_pid: u32, _sig: i32) {}

/// Reap any of our children that have exited (incl. grandchildren reparented to
/// us as the subreaper), so killed processes don't linger as zombies.
#[cfg(unix)]
fn reap_zombies() {
    loop {
        let mut status: libc::c_int = 0;
        // WNOHANG: never block. r > 0 → reaped one; 0 → children remain but none
        // exited; -1 → no children left.
        let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if r <= 0 {
            break;
        }
    }
}
#[cfg(not(unix))]
fn reap_zombies() {}

/// The full set of pids to signal for a set of `roots`: each root itself (unless
/// it is THIS process — we never signal ourselves) plus the entire descendant
/// subtree of every root. `spare` pids and everything below them are excluded
/// (the live splash). Linux-only (reads /proc); empty elsewhere. Because we walk
/// each tracked root's own subtree, a service that double-forked / `setsid`'d out
/// of our subtree is still reached through its registered parent.
#[cfg(target_os = "linux")]
fn kill_set(roots: &[u32], spare: &[u32]) -> Vec<u32> {
    use std::collections::{HashMap, HashSet};
    let me = std::process::id();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Some(ppid) = read_ppid(pid) {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    // Every live pid, so a root that has already exited isn't reported as a target
    // (callers use an empty set to mean "the tree is gone").
    let alive: HashSet<u32> = children.values().flatten().copied().chain(children.keys().copied()).collect();
    let mut seen: HashSet<u32> = HashSet::new();
    let mut stack: Vec<u32> = Vec::new();
    for &r in roots {
        if spare.contains(&r) {
            continue;
        }
        if r != me && alive.contains(&r) {
            seen.insert(r); // kill the root itself (if still alive), but never us
        }
        stack.push(r); // expand its subtree either way
    }
    while let Some(p) = stack.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                if spare.contains(&k) || k == me {
                    continue; // skip the splash subtree and ourselves
                }
                if seen.insert(k) {
                    stack.push(k);
                }
            }
        }
    }
    seen.into_iter().collect()
}
#[cfg(not(target_os = "linux"))]
fn kill_set(_roots: &[u32], _spare: &[u32]) -> Vec<u32> {
    Vec::new()
}

/// The parent pid from `/proc/<pid>/stat`. The comm field is `(…)`-wrapped and
/// may itself contain spaces or parens, so split AFTER the last `)`: the fields
/// past it are `state ppid …`.
#[cfg(target_os = "linux")]
fn read_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// read_ppid survives a comm with spaces and parens (the classic /proc trap).
    #[test]
    fn read_ppid_handles_weird_comm() {
        // We can't fabricate /proc, but our own ppid must parse.
        let me = std::process::id();
        let mine = read_ppid(me);
        assert!(mine.is_some(), "should read our own ppid from /proc");
    }

    /// The reaper, end to end. Both halves live in ONE test on purpose: the reap
    /// kills the whole self-subtree, so two such tests running in parallel (same
    /// test process) would clobber each other's children. Proves: (a) a direct
    /// child is seen, spared when excluded, and reaped; (b) a tracked root's whole
    /// SUBTREE is reaped even via the root alone — the case the sidecar guarantees.
    #[test]
    fn reaps_self_subtree_and_tracked_root_subtree() {
        become_subreaper();
        let me = std::process::id();

        // (a) a direct child.
        let child = Command::new("sleep").arg("60").spawn().expect("spawn sleep");
        let pid = child.id();
        std::mem::forget(child); // let the reaper, not Drop, own its lifecycle
        assert!(kill_set(&[me], &[]).contains(&pid), "child must be in the kill set");
        assert!(!kill_set(&[me], &[pid]).contains(&pid), "spared pid must be excluded");

        // (b) a tracked root with its own subtree. A pipeline is never
        // exec-optimized: sh stays as the parent of both stages.
        let parent = Command::new("sh").args(["-c", "sleep 60 | cat"]).spawn().expect("spawn sh");
        let ppid = parent.id();
        std::mem::forget(parent);
        let mut set = Vec::new();
        for _ in 0..40 {
            set = kill_set(&[ppid], &[]); // poll past the fork-timing race
            if set.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(set.contains(&ppid), "the tracked root itself is in the kill set");
        assert!(set.len() >= 2, "the root's child subtree is included too: {set:?}");

        // Reap everything (self subtree covers the direct child AND the sh tree).
        reap_descendants(Duration::from_secs(3), &[]);
        assert!(!kill_set(&[me], &[]).contains(&pid), "direct child must be reaped");
        assert!(kill_set(&[ppid], &[]).is_empty(), "the tracked root's subtree must be reaped");
    }
}
