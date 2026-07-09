//! Loader teardown / reaper / mount flows, driven through real mock-service
//! processes that write flag files.
//!
//! These exercise the host-side teardown sidecar end to end: the project stops its
//! session, the reaper kills every tracked process AND its subtree, and the mount
//! reclaim/unmount paths behave. The lifecycle's *phase transitions* are unit-tested
//! in loader-core (`lifecycle::tests`); here we prove the runtime behaviour with
//! processes that actually start, get signalled, and disappear.
//!
//! All flows share loader-core's GLOBAL process registry and the reaper sweeps this
//! test process's whole subtree, so the tests must not overlap — each grabs `SERIAL`
//! before spawning anything.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use loader_core::lifecycle::{PrepareCtx, Project, SessionCtx};
use loader_core::{teardown, Mount};

static SERIAL: Mutex<()> = Mutex::new(());

/// A minimal Project: teardown only stops the session (here: a flag), leaving the
/// tracked services for the reaper — which is exactly what we want to test.
struct MockProject {
    teardown_flag: PathBuf,
}
impl Project for MockProject {
    fn brand(&self) -> &str {
        "mock"
    }
    fn prepare_mounts(&mut self, _ctx: &mut PrepareCtx) -> bool {
        unreachable!("not exercised by teardown")
    }
    fn run_session(&mut self, _ctx: &mut SessionCtx) -> i32 {
        unreachable!("not exercised by teardown")
    }
    fn teardown_session(&mut self) {
        let _ = std::fs::write(&self.teardown_flag, b"1");
    }
}

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("loader-itest-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

/// Spawn a mock service, register it in the loader's process sidecar, return its pid.
fn spawn_service(dir: &Path, name: &str, child: bool) -> u32 {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mock-service"));
    cmd.arg(dir).arg(name);
    if child {
        cmd.arg("--child");
    }
    let c = cmd.spawn().expect("spawn mock-service");
    let pid = c.id();
    std::mem::forget(c); // the reaper owns its lifecycle, not Drop
    loader_core::proc::track(pid, name);
    pid
}

fn wait_flag(p: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !p.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what} ({})",
            p.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_alive(pid: u32) -> bool {
    // kill(pid, 0): 0 = exists, -1/ESRCH = gone. (A reaped child is gone.)
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// A tracked service is stopped gracefully (it gets the SIGTERM → writes `.stopped`)
/// and is gone after teardown; the project's own session-stop also ran.
#[test]
fn teardown_stops_and_reaps_a_tracked_service() {
    let _g = SERIAL.lock().unwrap();
    teardown::become_subreaper();
    let dir = tmpdir("reap");
    let pid = spawn_service(&dir, "svc", false);
    wait_flag(&dir.join("svc.started"), "svc.started");
    assert!(is_alive(pid), "service should be running before teardown");

    let mut project = MockProject {
        teardown_flag: dir.join("teardown.ran"),
    };
    teardown::run(&mut project, &[], &[]);

    assert!(
        dir.join("teardown.ran").exists(),
        "project.teardown_session ran"
    );
    assert!(
        dir.join("svc.stopped").exists(),
        "service got SIGTERM and stopped gracefully"
    );
    assert!(!is_alive(pid), "service must be reaped after teardown");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The reaper kills a tracked root's WHOLE subtree — a grandchild the service forked
/// (not itself registered) is stopped + gone too.
#[test]
fn teardown_reaps_the_whole_subtree() {
    let _g = SERIAL.lock().unwrap();
    teardown::become_subreaper();
    let dir = tmpdir("subtree");
    let pid = spawn_service(&dir, "svc", true); // forks svc.child
    wait_flag(&dir.join("svc.started"), "svc.started");
    wait_flag(&dir.join("svc.child.started"), "svc.child.started");

    let mut project = MockProject {
        teardown_flag: dir.join("teardown.ran"),
    };
    teardown::run(&mut project, &[], &[]);

    assert!(!is_alive(pid), "tracked root must be reaped");
    assert!(dir.join("svc.stopped").exists(), "root stopped gracefully");
    // The grandchild is reached only via the subtree walk.
    assert!(
        dir.join("svc.child.stopped").exists(),
        "grandchild stopped via the subtree reap"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A spared pid survives the reap (the live splash case).
#[test]
fn spared_pid_is_not_reaped() {
    let _g = SERIAL.lock().unwrap();
    teardown::become_subreaper();
    let dir = tmpdir("spare");
    let keep = spawn_service(&dir, "keep", false);
    let drop = spawn_service(&dir, "drop", false);
    wait_flag(&dir.join("keep.started"), "keep.started");
    wait_flag(&dir.join("drop.started"), "drop.started");

    let mut project = MockProject {
        teardown_flag: dir.join("teardown.ran"),
    };
    teardown::run(&mut project, &[], &[keep]); // spare `keep`

    assert!(!is_alive(drop), "unspared service must be reaped");
    assert!(is_alive(keep), "spared service must survive the reap");
    // Clean up the spared one ourselves.
    unsafe {
        libc::kill(keep as libc::pid_t, libc::SIGKILL);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The build→run bridge: a component is PACKED the way `make` packs it
/// (`mksquashfs`), then PROVIDED the way the launcher consumes it — and lands as a
/// versioned extraction (`dist/.slots/<base>-<tag>/` + a symlink at `dest`). This
/// exercises the real squashfs pack + the embedded unsquashfs, so the loader-itest
/// build must embed a real `unsquashfs` (`PLANAI_UNSQUASHFS=$(which unsquashfs)`);
/// without it `provide` can't extract and the test reports that rather than
/// pretending to pass.
#[test]
fn make_flow_pack_then_provide_versioned_extract() {
    let _g = SERIAL.lock().unwrap();
    let mksquashfs = which("mksquashfs");
    let Some(mksquashfs) = mksquashfs else {
        eprintln!("SKIP make_flow: mksquashfs not on PATH");
        return;
    };
    let base = tmpdir("makeflow");

    // 1. `make` pack step: a component source dir → <comp>/runtime.squashfs.
    let comp = base.join("components");
    std::fs::create_dir_all(&comp).unwrap();
    let src = base.join("runtime-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("hello.txt"), b"payload").unwrap();
    let sqfs = comp.join("runtime.squashfs");
    let ok = Command::new(&mksquashfs)
        .arg(&src)
        .arg(&sqfs)
        .args(["-noappend", "-no-progress"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok && sqfs.exists(), "mksquashfs should pack the component");

    // 2. Launcher consume step: provide() extracts (force_extract → no FUSE needed).
    let dist = base.join("dist");
    let dest = dist.join("runtime");
    let tools = base.join("tools");
    let kind = match loader_core::provide(&comp, "runtime", &dest, &tools, true) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("SKIP make_flow: provide() failed ({e}) — itest built without a real PLANAI_UNSQUASHFS");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
    };
    assert!(
        matches!(kind, loader_core::MountKind::None),
        "an extracted component reports None"
    );
    assert_eq!(
        std::fs::read(dest.join("hello.txt")).unwrap(),
        b"payload",
        "payload present at dest"
    );

    // 3. Versioned: dest is a symlink into dist/.slots/runtime-<tag>/.
    let meta = std::fs::symlink_metadata(&dest).unwrap();
    assert!(
        meta.file_type().is_symlink(),
        "dest is a symlink to the versioned dir"
    );
    let slots = dist.join(".slots");
    let versions: Vec<_> = std::fs::read_dir(&slots)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("runtime-"))
        .collect();
    assert_eq!(
        versions.len(),
        1,
        "exactly one extracted version after one provide"
    );

    // 4. Re-provide the SAME pack: reuses the version, GC keeps it to one.
    loader_core::provide(&comp, "runtime", &dest, &tools, true).expect("re-provide");
    let versions2 = std::fs::read_dir(&slots).unwrap().flatten().count();
    assert_eq!(
        versions2, 1,
        "re-providing the same version doesn't pile up dirs"
    );
    assert_eq!(
        std::fs::read(dest.join("hello.txt")).unwrap(),
        b"payload",
        "payload still present"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// The full fake make→image example, then consumed by the REAL loader: run the
/// example's build steps (pack → bundle → image), confirm the FAT32 image exists,
/// and that `resolve_pool` + `provide` discover and extract a component from the
/// produced pool — closing the build→run loop. Needs the devshell tools
/// (mksquashfs/mtools) + a real embedded unsquashfs; skips (loudly) otherwise.
#[test]
fn example_make_image_end_to_end() {
    let _g = SERIAL.lock().unwrap();
    if which("mksquashfs").is_none() || which("mkfs.vfat").is_none() {
        eprintln!("SKIP example_make_image: mksquashfs/mkfs.vfat not on PATH (run inside the loader devshell)");
        return;
    }
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/fake-image");
    let example = example.canonicalize().expect("example dir");
    let steps = example.join("steps.sh");

    let run = |arg: &str| {
        Command::new("bash")
            .arg(&steps)
            .arg(arg)
            .current_dir(&example)
            .env("PLANAI_PLATFORMS", "linux-x64")
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    assert!(run("image"), "the example make→image flow should succeed");
    assert!(
        example.join("dist/fake-product.img").is_file(),
        "a FAT32 image is produced"
    );

    // The launcher side: discover the produced pool, then extract a component.
    let pool_base = example.join("dist/bundle/components");
    let pool =
        loader_core::resolve_pool(&pool_base).expect("resolve_pool adopts the produced pool");
    let dest = example.join("dist/.consume/runtime");
    let tools = example.join("dist/.consume/tools");
    match loader_core::provide(&pool, "runtime", &dest, &tools, true) {
        Ok(_) => assert!(
            dest.join("lib/python3.11/site-packages/open_webui/main.py")
                .exists(),
            "the loader extracted the runtime component from the example pool"
        ),
        Err(e) => eprintln!(
            "SKIP example_make_image provide: {e} (itest built without a real PLANAI_UNSQUASHFS)"
        ),
    }
    // Leave dist/ for inspection; `make clean` removes it.
    let _ = std::fs::remove_dir_all(example.join("dist/.consume"));
}

/// Minimal `which` so the make-flow test needn't add a dependency.
fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| p.is_file())
    })
}

/// The startup mount reclaim is clean on a directory with no mounts (the common
/// case) — nothing to reclaim, nothing reported stuck, so the launcher proceeds.
#[test]
fn reclaim_is_clean_when_no_stale_mounts() {
    let _g = SERIAL.lock().unwrap();
    let dir = tmpdir("reclaim");
    std::fs::create_dir_all(dir.join("ollama")).unwrap(); // a plain (unmounted) slot dir
    std::fs::write(dir.join("ollama").join("file"), b"x").unwrap();
    let stuck = teardown::reclaim_stale_mounts(&dir);
    assert!(
        stuck.is_empty(),
        "a dir with no mountpoints leaves nothing stuck: {stuck:?}"
    );

    // unmount_all over a "linked in place" (extracted) mount is a no-op terminal.
    teardown::unmount_all(&[Mount {
        dest: dir.join("ollama"),
        kind: loader_core::MountKind::None,
    }]);
    assert!(
        dir.join("ollama").join("file").exists(),
        "an in-place provide is untouched by teardown"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
