//! A mock component service for the loader integration tests.
//!
//! Stands in for a real spawned-from-a-mount service (ollama / open-webui / …):
//! it writes a predefined line to stdout, drops a `<dir>/<name>.started` flag, and
//! then waits. On SIGTERM it writes `<dir>/<name>.stopped` and exits cleanly — so a
//! test can prove the reaper both *reached* it (graceful stop) and that it's gone.
//! With `--child` it first forks a grandchild (`<name>.child`) so a test can prove
//! the reaper kills the whole subtree, not just the tracked root.
//!
//! Usage: `mock-service <flag-dir> <name> [--child]`

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static TERM: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_term(_sig: libc::c_int) {
    // Async-signal-safe: just flip a flag; the main loop does the file write.
    TERM.store(true, Ordering::SeqCst);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(args.get(1).expect("flag-dir arg"));
    let name = args.get(2).cloned().unwrap_or_else(|| "svc".to_string());
    let spawn_child = args.iter().any(|a| a == "--child");

    // Predefined output (the "returns predefined output" contract).
    println!("mock-service {name} up");
    let _ = std::io::stdout().flush();

    if spawn_child {
        // A grandchild of the test's tracked root — must be reaped via the subtree.
        let exe = std::env::current_exe().expect("current_exe");
        let _ = std::process::Command::new(exe)
            .arg(&dir)
            .arg(format!("{name}.child"))
            .spawn();
    }

    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
    }

    std::fs::write(dir.join(format!("{name}.started")), b"1").expect("write .started");

    // Wait until SIGTERM (graceful) — or forever, in which case the reaper SIGKILLs
    // us and no `.stopped` flag is written (which a test can also assert on).
    loop {
        if TERM.load(Ordering::SeqCst) {
            let _ = std::fs::write(dir.join(format!("{name}.stopped")), b"1");
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
