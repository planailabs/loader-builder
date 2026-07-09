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
        log(&format!(
            "teardown: stopping {} (pid {}) and its subtree",
            p.label, p.pid
        ));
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

/// Kill every process in the kill set of `roots` (each non-self root plus its full
/// descendant subtree), recomputing the set each pass so processes forked
/// mid-shutdown are caught; `spare` subtrees are skipped. Cross-platform via
/// `sysinfo` for the process tree + the kill: on unix a graceful SIGTERM → grace →
/// SIGKILL with `waitpid`-reaping; on Windows a forceful terminate (no signals).
/// On `Instant`-less / unknown targets it falls back to a single terminate sweep.
pub fn reap_roots(roots: &[u32], grace: Duration, spare: &[u32]) {
    let initial = kill_set(roots, spare);
    if initial.is_empty() {
        return;
    }
    log(&format!(
        "teardown: stopping {} leftover process(es)",
        initial.len()
    ));

    // Phase 1 — graceful terminate (SIGTERM on unix); wait out the grace window,
    // reaping exits, re-sweeping for workers forked after the first signal.
    for &pid in &initial {
        terminate(pid, false);
    }
    #[cfg(unix)]
    {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            reap_zombies();
            let alive = kill_set(roots, spare);
            if alive.is_empty() {
                return;
            }
            for &pid in &alive {
                terminate(pid, false);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Phase 2 — hard kill (SIGKILL on unix), then poll until the set clears.
    // SIGKILLed processes linger as zombies until waited, and grandchildren only
    // become reapable once they reparent to us, so poll rather than kill once.
    for &pid in &kill_set(roots, spare) {
        terminate(pid, true);
    }
    let hard_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        reap_zombies();
        let left = kill_set(roots, spare);
        if left.is_empty() {
            return;
        }
        if Instant::now() >= hard_deadline {
            log(&format!(
                "teardown: {} process(es) survived the hard kill: {left:?}",
                left.len()
            ));
            return;
        }
        for &pid in &left {
            terminate(pid, true);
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
        matches!(
            self,
            MountState::Unmounted | MountState::LazyDetached | MountState::Stuck
        )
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
            let _ = status_ok(
                Command::new("hdiutil")
                    .arg("detach")
                    .arg("-force")
                    .arg(&m.dest),
            );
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

/// Kill each root's process tree on Windows via `taskkill /T /F`, which terminates
/// Terminate one pid: SIGTERM/SIGKILL on unix (a syscall — `hard` picks which),
/// `Process::kill()` via sysinfo on Windows (always forceful — no signals there).
/// An already-gone pid is a harmless no-op.
fn terminate(pid: u32, hard: bool) {
    // Never signal pid 0/1 or ourselves: `kill(0, …)` hits our whole process group
    // and `kill(1, …)` targets init — both catastrophic footguns if a pid ever
    // resolves wrong. The kill set already excludes self; this is belt-and-braces.
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    #[cfg(unix)]
    {
        // SAFETY: a plain kill(2) on a pid we launched (or its descendant).
        let sig = if hard { libc::SIGKILL } else { libc::SIGTERM };
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
    #[cfg(windows)]
    {
        let _ = hard; // TerminateProcess is unconditional
        use sysinfo::{Pid, ProcessesToUpdate, System};
        let mut sys = System::new();
        let p = Pid::from_u32(pid);
        sys.refresh_processes(ProcessesToUpdate::Some(&[p]), true);
        if let Some(proc_) = sys.process(p) {
            proc_.kill();
        }
    }
}

/// Reap any of our children that have exited (incl. grandchildren reparented to
/// us as the subreaper), so killed processes don't linger as zombies. Unix-only —
/// Windows has no zombie-reaping step (terminated processes just disappear).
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

/// The full set of pids to terminate for a set of `roots`: each root itself
/// (unless it is THIS process — we never kill ourselves) plus the entire
/// descendant subtree of every root. `spare` pids and everything below them are
/// excluded (the live splash). Reads the process tree via [`proc_table`]. Because
/// we walk each tracked root's own subtree, a service that double-forked /
/// `setsid`'d out of our subtree is still reached through its registered parent.
fn kill_set(roots: &[u32], spare: &[u32]) -> Vec<u32> {
    use std::collections::HashSet;
    let me = std::process::id();
    let children = proc_table();
    // Every live pid, so a root that has already exited isn't reported as a target
    // (callers use an empty set to mean "the tree is gone").
    let alive: HashSet<u32> = children
        .values()
        .flatten()
        .copied()
        .chain(children.keys().copied())
        .collect();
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

/// Parent → children map for every process, the basis for [`kill_set`]. Built via
/// `sysinfo` so it's one cross-platform path (Linux/macOS/Windows) with no `ps`
/// or `/proc` parsing of our own.
fn proc_table() -> std::collections::HashMap<u32, Vec<u32>> {
    use sysinfo::{ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for (pid, proc_) in sys.processes() {
        // Skip threads/tasks: on Linux sysinfo lists a process's threads with the
        // process as their parent. Signalling a thread's TID delivers to the whole
        // process — so a reap of OUR subtree would otherwise SIGTERM ourselves.
        if proc_.thread_kind().is_some() {
            continue;
        }
        if let Some(ppid) = proc_.parent() {
            children
                .entry(ppid.as_u32())
                .or_default()
                .push(pid.as_u32());
        }
    }
    children
}

// Reaper tests use real `sleep`/`sh` children — unix only (Windows would need a
// different fixture). The reaper code itself is cross-platform via sysinfo.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// proc_table sees this very process (a sanity check on the sysinfo path).
    #[test]
    fn proc_table_sees_self() {
        let me = std::process::id();
        let table = proc_table();
        let known = table.contains_key(&me) || table.values().any(|kids| kids.contains(&me));
        assert!(known, "our own pid should appear in the process table");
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
        let child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        std::mem::forget(child); // let the reaper, not Drop, own its lifecycle
        assert!(
            kill_set(&[me], &[]).contains(&pid),
            "child must be in the kill set"
        );
        assert!(
            !kill_set(&[me], &[pid]).contains(&pid),
            "spared pid must be excluded"
        );

        // (b) a tracked root with its own subtree. A pipeline is never
        // exec-optimized: sh stays as the parent of both stages.
        let parent = Command::new("sh")
            .args(["-c", "sleep 60 | cat"])
            .spawn()
            .expect("spawn sh");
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
        assert!(
            set.contains(&ppid),
            "the tracked root itself is in the kill set"
        );
        assert!(
            set.len() >= 2,
            "the root's child subtree is included too: {set:?}"
        );

        // Reap everything (self subtree covers the direct child AND the sh tree).
        reap_descendants(Duration::from_secs(3), &[]);
        assert!(
            !kill_set(&[me], &[]).contains(&pid),
            "direct child must be reaped"
        );
        assert!(
            kill_set(&[ppid], &[]).is_empty(),
            "the tracked root's subtree must be reaped"
        );
    }
}
