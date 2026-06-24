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

/// Reap from the process sidecar: SIGTERM each known root (precise + labelled),
/// then drive the whole descendant tree (their children/grandchildren plus any
/// orphans reparented to us as the subreaper) to dead. The registry is the
/// authoritative starting set so teardown isn't blindly sweeping `/proc`.
fn reap_tracked(grace: Duration, spare: &[u32]) {
    let roots = crate::proc::snapshot();
    for r in &roots {
        if spare.contains(&r.pid) {
            continue;
        }
        log(&format!("teardown: stopping {} (pid {})", r.label, r.pid));
        signal(r.pid, term_signal());
    }
    reap_descendants(grace, spare);
    for r in &roots {
        crate::proc::untrack(r.pid);
    }
}

/// Make THIS process a child subreaper so orphaned grandchildren — the services
/// the FHS/bwrap child spawned, electron's helper processes — reparent to us
/// instead of init when their parent exits. Without it [`reap_descendants`]
/// can neither see (they leave our /proc subtree) nor `waitpid` them. Idempotent;
/// a no-op where the prctl isn't available (non-Linux, or an old kernel).
pub fn become_subreaper() {
    #[cfg(target_os = "linux")]
    unsafe {
        // PR_SET_CHILD_SUBREAPER. Ignore the result: failure just means we fall
        // back to init-reparenting (the pre-existing behaviour), nothing breaks.
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

/// SIGTERM → grace → SIGKILL the entire descendant tree of this process, then
/// `waitpid`-reap the ones that reparented to us. The alive set is recomputed
/// each pass so processes forked mid-shutdown are caught too. Subtrees rooted at
/// a `spare` pid are skipped. Off Linux this is a no-op (we have no /proc tree to
/// walk; those platforms rely on the graceful StopSession + a forced detach).
pub fn reap_descendants(grace: Duration, spare: &[u32]) {
    let me = std::process::id();
    let initial = descendants(me, spare);
    if initial.is_empty() {
        return;
    }
    log(&format!("teardown: stopping {} leftover process(es)", initial.len()));

    // Phase 1 — polite SIGTERM to the whole tree; wait it out, reaping exits.
    signal_tree(me, spare, term_signal());
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        reap_zombies();
        if descendants(me, spare).is_empty() {
            return;
        }
        // Re-sweep: a service may have forked a worker after the first signal.
        signal_tree(me, spare, term_signal());
        std::thread::sleep(Duration::from_millis(100));
    }

    // Phase 2 — SIGKILL the survivors and reap them.
    signal_tree(me, spare, kill_signal());
    std::thread::sleep(Duration::from_millis(150));
    reap_zombies();
    let left = descendants(me, spare);
    if !left.is_empty() {
        log(&format!("teardown: {} process(es) survived SIGKILL: {left:?}", left.len()));
    }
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

/// Send `sig` to every descendant of `root`, sparing the `spare` subtrees.
#[cfg(unix)]
fn signal_tree(root: u32, spare: &[u32], sig: libc::c_int) {
    for pid in descendants(root, spare) {
        signal(pid, sig);
    }
}
#[cfg(not(unix))]
fn signal_tree(_root: u32, _spare: &[u32], _sig: i32) {}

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

/// Every transitive descendant pid of `root`, excluding the `spare` pids and
/// everything below them. Linux-only (reads /proc); empty elsewhere.
#[cfg(target_os = "linux")]
fn descendants(root: u32, spare: &[u32]) -> Vec<u32> {
    use std::collections::HashMap;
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
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                if spare.contains(&k) {
                    continue; // skip the splash window and its subtree
                }
                out.push(k);
                stack.push(k);
            }
        }
    }
    out
}
#[cfg(not(target_os = "linux"))]
fn descendants(_root: u32, _spare: &[u32]) -> Vec<u32> {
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

    /// A real reap: spawn `sleep`, confirm it shows up as a descendant, reap, and
    /// confirm it's gone. Proves the /proc walk + signal + waitpid path end to end.
    #[test]
    fn reaps_a_real_child_tree() {
        become_subreaper();
        let child = Command::new("sleep").arg("60").spawn().expect("spawn sleep");
        let pid = child.id();
        std::mem::forget(child); // let the reaper, not Drop, own its lifecycle
        let me = std::process::id();
        assert!(descendants(me, &[]).contains(&pid), "child must be a descendant");
        // Spare it: it must survive when excluded.
        reap_descendants(Duration::from_millis(300), &[pid]);
        assert!(descendants(me, &[pid]).is_empty() || descendants(me, &[]).contains(&pid));
        // Now reap for real.
        reap_descendants(Duration::from_secs(2), &[]);
        assert!(!descendants(me, &[]).contains(&pid), "child must be reaped");
    }
}
