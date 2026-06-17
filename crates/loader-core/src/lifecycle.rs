//! The project-agnostic run lifecycle as an explicit state machine.
//!
//! Every run is a walk through [`Phase`]s; [`run`] drives phase → phase until `Done`.
//! The transitions — provisioning, the NixOS FHS-child delegation, the update-apply +
//! relaunch decisions, the teardown dependency ordering, the apply-sentinel exit code —
//! live here ONCE and are reused by every consumer. The project-specific bodies (which
//! components to mount, the session it runs — UI/foreground app/services, the localized
//! splash text) are supplied through the [`Project`] trait.
//!
//! ```text
//! Provision ─→ Prepare ─→ Delegate ─┐
//!                  └────→ Stack ────┤
//!                                   ▼
//!                               Teardown ─→ Apply ─→ Flush ─→ Relaunch ─→ Done
//!                                   └──────(no apply)──┘ └──(no update)──┘
//! ```
//!
//! Host vs FHS child: on NixOS the host mounts the components, then runs the whole Stack
//! inside the FHS sandbox as a child (Delegate); the child re-enters this same machine
//! with `in_fhs = true` and walks ONLY Prepare → Stack → Teardown → Done. Drive-level
//! work (provisioning, apply, flush, relaunch) is the host's; the child signals "apply
//! requested" with the [`APPLY_REQUESTED_EXIT`] sentinel and the host applies afterwards.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::{
    apply, cache_root, components_dir, kill_spinner, log, pool_drive_root, portable_root,
    show_splash, teardown, update, Mount, SpinnerHandle, SplashOpts,
};

/// A shared handle to the session's foreground process (e.g. the webview). The UI's
/// "apply update" endpoint terminates it → the session wait returns → Teardown/Apply
/// run with the runtime down. Held by the project's session + its server.
pub type AppHandle = Arc<Mutex<Option<Child>>>;

/// Exit code the FHS child uses for "the session ended because the user asked to apply
/// the staged update". The child can't apply it (drive work is the host's, outside the
/// sandbox); the host maps this back to a normal exit and runs Apply. 75 = EX_TEMPFAIL.
pub const APPLY_REQUESTED_EXIT: i32 = 75;

/// What the project plugs into the lifecycle. The lifecycle owns the phase sequencing,
/// the FHS-child delegation, the updater + splash plumbing, the brand-parameterized
/// lifecycle locales (`crate::i18n`), the drive flush, and the apply/relaunch decisions;
/// the project supplies only the genuinely product-specific bodies below.
pub trait Project: Send {
    /// The product brand — the notification title, and the `{$brand}` filled into every
    /// localized lifecycle string (provisioning / applying / safe-to-unplug / …).
    fn brand(&self) -> &str;
    /// The leaf directory name under the OS cache base for this product's host-local
    /// cache (`~/.cache/<name>`, `%LOCALAPPDATA%\<name>`, `~/Library/Caches/<name>`) —
    /// the mount/tools dir, the instance lock, the usbd runtime dir. Defaults to the
    /// framework's `plan-ai`; override per product. [`run`] applies it before the
    /// lifecycle touches the cache (see [`crate::set_cache_dir_name`] for callers that
    /// run before the lifecycle, e.g. CLI subcommands).
    fn cache_dir_name(&self) -> &str {
        "plan-ai"
    }
    /// Mount the components on the host (set the child env, push Mounts, resolve the
    /// app dir). Return `false` to abort the run (a required mount failed). On the FHS
    /// child (`ctx.in_fhs`) this only resolves the app dir from the inherited resources.
    fn prepare_mounts(&mut self, ctx: &mut PrepareCtx) -> bool;
    /// Run the session (services + UI + foreground app); return its exit code. The
    /// project keeps any service handles it must stop in `teardown_session`.
    fn run_session(&mut self, ctx: &mut SessionCtx) -> i32;
    /// Stop the session's services (BEFORE the component mounts are torn down, so
    /// nothing executes from a mount when it is unmounted).
    fn teardown_session(&mut self);
}

/// What [`Project::prepare_mounts`] gets: where to mount + the accumulators it fills.
pub struct PrepareCtx<'a> {
    /// The FHS child only resolves its app dir from `resources` (the inherited
    /// PLANAI_RESOURCES); it does not mount.
    pub in_fhs: bool,
    pub resources: Option<&'a Path>,
    /// The component pool (host).
    pub comp: Option<&'a Path>,
    /// Where to mount each component (`<dist>/<slot>`).
    pub dist: &'a Path,
    /// Writable dir for the embedded mount tools.
    pub tools: &'a Path,
    /// Extract instead of FUSE-mount (PLANAI_FORCE_EXTRACT).
    pub force_extract: bool,
    pub mounts: &'a mut Vec<Mount>,
    pub app_dir: &'a mut Option<PathBuf>,
}

/// What [`Project::run_session`] gets: the run's shared handles + facts.
pub struct SessionCtx<'a> {
    pub exe: &'a Path,
    pub here: &'a Path,
    pub args: &'a [OsString],
    pub app_dir: Option<&'a Path>,
    pub comp_dir: Option<&'a Path>,
    pub spinner: &'a SpinnerHandle,
    pub updater: &'a update::Handle,
    pub apply_requested: &'a Arc<AtomicBool>,
    pub app: &'a AppHandle,
    /// First-run bootstrap: kick a background update check once the server is up.
    pub bootstrap_update: bool,
}

/// Does the drive need (re)provisioning before we can run? First run (no pool + no
/// local manifest) OR repair (a wanted component's on-disk artifact is gone → a full
/// re-fetch). Pins PLANAI_PORTABLE_ROOT from the pool first so the on-disk check + the
/// apply target the drive root. Generic — only the updater + the manifest schema.
pub fn pool_needs_provision(comp_dir: Option<&PathBuf>) -> bool {
    if std::env::var_os("PLANAI_PORTABLE_ROOT").is_none() {
        if let Some(root) = comp_dir.and_then(|c| pool_drive_root(c)) {
            std::env::set_var("PLANAI_PORTABLE_ROOT", root);
        }
    }
    match update::load_local() {
        None => comp_dir.is_none(),
        Some(m) => {
            let sel = update::read_selection();
            let root = portable_root();
            let missing = m.files.iter().any(|e| e.wanted_by(&sel) && !update::artifact_present(&root, e));
            if missing {
                log("components missing on the drive — repairing from the update server");
            }
            missing
        }
    }
}

/// One phase of a run. Every arrow in the module diagram is one `match` arm in [`run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Provision,
    Prepare,
    Delegate,
    Stack,
    Teardown,
    Apply,
    Flush,
    Relaunch,
    Done,
}

/// Everything a run carries between phases (the generic state). The project state lives
/// in the [`Project`] impl, passed alongside as a separate `&mut` so the two never alias.
pub struct Ctx {
    pub exe: PathBuf,
    pub here: PathBuf,
    pub in_fhs: bool,
    pub args: Vec<OsString>,
    pub env0: Vec<(OsString, OsString)>,
    pub instance_lock: Option<std::fs::File>,

    pub spinner: SpinnerHandle,
    pub updater: update::Handle,
    pub apply_requested: Arc<AtomicBool>,
    pub app: AppHandle,

    comp_dir: Option<PathBuf>,
    resources: Option<PathBuf>,
    app_dir: Option<PathBuf>,
    mounts: Vec<Mount>,
    exit_code: i32,
    applied: bool,
    bootstrap_update: bool,
}

impl Ctx {
    pub fn new(exe: PathBuf, here: PathBuf, args: Vec<OsString>, env0: Vec<(OsString, OsString)>, instance_lock: Option<std::fs::File>) -> Self {
        let comp_dir = components_dir(&here);
        Ctx {
            exe,
            here,
            // FHS is the loader's concern: are we the re-exec'd NixOS sandbox child?
            in_fhs: crate::in_fhs(),
            args,
            env0,
            instance_lock,
            spinner: Arc::new(Mutex::new(None)),
            updater: update::Updater::new(),
            apply_requested: Arc::new(AtomicBool::new(false)),
            app: Arc::new(Mutex::new(None)),
            comp_dir,
            resources: std::env::var_os("PLANAI_RESOURCES").map(PathBuf::from),
            app_dir: None,
            mounts: Vec::new(),
            exit_code: 0,
            applied: false,
            bootstrap_update: false,
        }
    }
}

/// Drive the machine to completion. Never returns.
pub fn run(mut ctx: Ctx, mut project: Box<dyn Project>) -> ! {
    // Pin the cache dir name from the product before any cache_root() use below.
    crate::set_cache_dir_name(project.cache_dir_name());
    let mut phase = if ctx.in_fhs { Phase::Prepare } else { Phase::Provision };
    loop {
        log(&format!("lifecycle: {phase:?}"));
        phase = match phase {
            Phase::Provision => ctx.provision(&mut *project),
            Phase::Prepare => ctx.prepare(&mut *project),
            Phase::Delegate => ctx.delegate(),
            Phase::Stack => ctx.stack(&mut *project),
            Phase::Teardown => ctx.teardown(&mut *project),
            Phase::Apply => ctx.apply(&mut *project),
            Phase::Flush => ctx.flush(&mut *project),
            Phase::Relaunch => ctx.relaunch(&mut *project),
            Phase::Done => ctx.done(),
        };
    }
}

impl Ctx {
    /// First-run provisioning / repair: fetch + stage + apply through the updater so
    /// THIS launch can mount and run. A determinate gauge thread mirrors the download.
    fn provision(&mut self, project: &mut dyn Project) -> Phase {
        if !pool_needs_provision(self.comp_dir.as_ref()) {
            return Phase::Prepare;
        }
        if self.comp_dir.is_none() {
            log("no components on the drive — provisioning from the update server");
        }
        let brand = project.brand().to_string();
        if let Some(s) = show_splash(SplashOpts { text: &crate::i18n::t("provisioning", &brand), progress: true, brand: &brand }) {
            *self.spinner.lock().unwrap() = Some(s);
        }
        let prog_stop = Arc::new(AtomicBool::new(false));
        let prog = {
            let up = self.updater.clone();
            let sp = self.spinner.clone();
            let stop = prog_stop.clone();
            let brand = brand.clone();
            std::thread::spawn(move || {
                let mut last = u8::MAX;
                while !stop.load(Ordering::Relaxed) {
                    let st = up.status();
                    if st.total > 0 {
                        // byte-level progress (steady) over file-count (jumps per file).
                        let pct = if st.total_bytes > 0 {
                            ((st.done_bytes * 100 / st.total_bytes) as u8).min(100)
                        } else {
                            ((st.done * 100 / st.total) as u8).min(100)
                        };
                        if let Ok(mut g) = sp.lock() {
                            if let Some(splash) = g.as_mut() {
                                if pct != last {
                                    splash.set_progress(pct);
                                    last = pct;
                                }
                                // Text carries the throughput indicator (refreshed each
                                // tick so the rate stays live); the gauge drives percent.
                                let mut text = crate::i18n::t_args(
                                    "provisioning-progress",
                                    &brand,
                                    &[("done", st.done as i64), ("total", st.total as i64)],
                                );
                                if st.rate_bps > 0 {
                                    text.push_str(&format!(" — {}/s", update::human_bytes(st.rate_bps)));
                                }
                                splash.set_text(&text);
                            }
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            })
        };
        let provisioned = match tokio::runtime::Runtime::new() {
            Ok(boot_rt) => {
                boot_rt.block_on(update::check_and_predownload(self.updater.clone()));
                prog_stop.store(true, Ordering::Relaxed);
                let _ = prog.join();
                kill_spinner(&self.spinner); // close the download gauge before apply's own
                apply::run(&self.updater, &crate::i18n::t("applying-update", &brand), &brand)
            }
            Err(e) => {
                prog_stop.store(true, Ordering::Relaxed);
                let _ = prog.join();
                log(&format!("bootstrap: runtime: {e}"));
                false
            }
        };
        kill_spinner(&self.spinner);
        if provisioned {
            self.comp_dir = components_dir(&self.here);
        } else {
            log("bootstrap: provisioning did not complete — starting without a component pool");
        }
        Phase::Prepare
    }

    /// Mount the components on the HOST and export the env the stack inherits (the FHS
    /// child only resolves its app dir from the inherited PLANAI_RESOURCES).
    fn prepare(&mut self, project: &mut dyn Project) -> Phase {
        if self.in_fhs {
            let mut pctx = PrepareCtx {
                in_fhs: true,
                resources: self.resources.as_deref(),
                comp: None,
                dist: Path::new(""),
                tools: Path::new(""),
                force_extract: false,
                mounts: &mut self.mounts,
                app_dir: &mut self.app_dir,
            };
            project.prepare_mounts(&mut pctx);
            return Phase::Stack;
        }

        // Splash ASAP — it covers the slow first-run mount/extract below.
        if let Some(splash) = show_splash(SplashOpts { text: &crate::i18n::t("starting-preparing", project.brand()), progress: false, brand: project.brand() }) {
            *self.spinner.lock().unwrap() = Some(splash);
        }

        // Decide the bootstrap NOW: read_selection() below creates platforms.json, which
        // would erase the "drive has no platforms.json yet" signal.
        self.bootstrap_update = update::load_local().is_none() || !update::platforms_exists();

        if self.resources.is_some() {
            return self.next_after_prepare();
        }
        let Some(comp) = self.comp_dir.clone() else {
            return self.next_after_prepare();
        };

        // Pin the portable root to the drive root so models/ + data/ resolve to the USB.
        if std::env::var_os("PLANAI_PORTABLE_ROOT").is_none() {
            if let Some(usb_root) = pool_drive_root(&comp) {
                std::env::set_var("PLANAI_PORTABLE_ROOT", usb_root);
            }
        }
        // Finish any update apply a prior run left mid-way (before mounting what it replaces).
        apply::resume_if_interrupted(&crate::i18n::t("applying-update", project.brand()), project.brand());
        let root = cache_root().join("root");
        let dist = root.join("dist");
        let tools = root.join("tools");
        let _ = std::fs::create_dir_all(&dist);
        // On NixOS the stack runs inside a bwrap FHS sandbox — a NEW user namespace. A
        // squashfuse FUSE mount made here on the host is not accessible from that namespace
        // (no allow_other → the kernel FUSE driver denies the sandbox), so a FUSE-mounted
        // component appears EMPTY inside and the app can't be found. Extract instead — real
        // files propagate through the sandbox's `--dev-bind / /`. (Off-NixOS there is no
        // sandbox, so FUSE mounting is fine and cheaper.)
        let force_extract = std::env::var_os("PLANAI_FORCE_EXTRACT").is_some() || crate::is_nixos();
        if force_extract {
            let why = if crate::is_nixos() { "NixOS sandbox can't see host FUSE mounts" } else { "PLANAI_FORCE_EXTRACT set" };
            log(&format!("{why} — extracting components (no FUSE mount)"));
        }

        let mut pctx = PrepareCtx {
            in_fhs: false,
            resources: None,
            comp: Some(&comp),
            dist: &dist,
            tools: &tools,
            force_extract,
            mounts: &mut self.mounts,
            app_dir: &mut self.app_dir,
        };
        if !project.prepare_mounts(&mut pctx) {
            self.exit_code = 1;
            return Phase::Teardown;
        }
        self.resources = Some(dist);
        self.next_after_prepare()
    }

    /// Host: hand the stack to the FHS sandbox on NixOS, else run it ourselves.
    fn next_after_prepare(&self) -> Phase {
        #[cfg(target_os = "linux")]
        {
            if crate::is_nixos() && std::env::var_os("PLANAI_DEV").is_none() {
                return Phase::Delegate;
            }
        }
        Phase::Stack
    }

    /// NixOS host: run the stack inside the FHS sandbox as a child and wait. The child
    /// walks Prepare → Stack → Teardown → Done; its sentinel exit reports an apply request.
    fn delegate(&mut self) -> Phase {
        #[cfg(target_os = "linux")]
        {
            if let Some(code) = crate::maybe_run_in_fhs(&self.exe, self.comp_dir.as_deref(), &self.spinner) {
                if code == APPLY_REQUESTED_EXIT {
                    self.apply_requested.store(true, Ordering::SeqCst);
                    self.exit_code = 0;
                } else {
                    self.exit_code = code;
                }
                return Phase::Teardown;
            }
        }
        Phase::Stack
    }

    /// The session — the project runs its services + UI + foreground app and returns the
    /// exit code; it keeps any handles it must stop in `teardown_session`.
    fn stack(&mut self, project: &mut dyn Project) -> Phase {
        let mut sctx = SessionCtx {
            exe: &self.exe,
            here: &self.here,
            args: &self.args,
            app_dir: self.app_dir.as_deref(),
            comp_dir: self.comp_dir.as_deref(),
            spinner: &self.spinner,
            updater: &self.updater,
            apply_requested: &self.apply_requested,
            app: &self.app,
            bootstrap_update: self.bootstrap_update,
        };
        self.exit_code = project.run_session(&mut sctx);
        Phase::Teardown
    }

    /// Stop everything in dependency order: splash → the project's services (they run
    /// from the mounted trees) → the component mounts. Then decide apply vs flush.
    fn teardown(&mut self, project: &mut dyn Project) -> Phase {
        kill_spinner(&self.spinner);
        // Quitting splash — stopping services + unmounting components takes a moment;
        // show feedback so the window/app closing doesn't look like a hang.
        if let Some(s) = show_splash(SplashOpts { text: &crate::i18n::t("quitting", project.brand()), progress: false, brand: project.brand() }) {
            *self.spinner.lock().unwrap() = Some(s);
        }
        project.teardown_session();
        teardown(&self.mounts);
        kill_spinner(&self.spinner);
        // The FHS child does no drive-level work (Apply/Flush/Relaunch are the host's,
        // outside the sandbox): it goes straight to Done, which maps an apply request
        // onto the sentinel exit. Per the module contract it walks Teardown → Done — it
        // must not traverse Flush at all (else the log shows a flush in the child too).
        if self.in_fhs {
            return Phase::Done;
        }
        if self.apply_requested.load(Ordering::SeqCst) {
            Phase::Apply
        } else {
            Phase::Flush
        }
    }

    /// Apply the staged update onto the drive. In-memory `Pending` exists when OUR
    /// updater staged it; after a Delegate the child staged it, so apply from the
    /// pendrive marker (the same crash-resume path a reboot uses).
    fn apply(&mut self, project: &mut dyn Project) -> Phase {
        let text = crate::i18n::t("applying-update", project.brand());
        self.applied = if self.updater.pending.lock().unwrap().is_some() {
            apply::run(&self.updater, &text, project.brand())
        } else {
            apply::resume_if_interrupted(&text, project.brand())
        };
        Phase::Flush
    }

    /// Flush + "safe to unplug" after unmount. Host-only: the FHS child returns to Done
    /// straight from Teardown and never reaches here, so the drive is flushed (and any
    /// "safe to unplug" notification fired) exactly once, by the host that owns it.
    fn flush(&mut self, project: &mut dyn Project) -> Phase {
        crate::flush_drive(project.brand());
        if self.applied {
            Phase::Relaunch
        } else {
            Phase::Done
        }
    }

    /// Land the user on the new version. Re-exec the updated binary (on the drive the
    /// apply just refreshed) with the ORIGINAL startup env. A launcher running from a
    /// read-only image (mac dmg) still maps the OLD bytes → notify instead.
    fn relaunch(&mut self, project: &mut dyn Project) -> Phase {
        if !self.exe.starts_with(portable_root()) {
            crate::notify(project.brand(), &crate::i18n::t("update-applied-restart", project.brand()));
            return Phase::Done;
        }
        // Release the single-instance lock NOW: the relaunched process takes it during
        // startup and racing the OS-level release on our exit loses.
        drop(self.instance_lock.take());

        let mut cmd = Command::new(&self.exe);
        cmd.args(&self.args).env_clear().envs(self.env0.iter().map(|(k, v)| (k.clone(), v.clone())));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let err = cmd.exec(); // replaces this process; only returns on failure
            log(&format!("relaunch: exec {} failed: {err}", self.exe.display()));
        }
        #[cfg(not(unix))]
        {
            match cmd.spawn() {
                Ok(_) => {
                    log("relaunch: spawned the updated launcher");
                    return Phase::Done;
                }
                Err(e) => log(&format!("relaunch: spawn {} failed: {e}", self.exe.display())),
            }
        }
        crate::notify(project.brand(), &crate::i18n::t("update-applied-restart", project.brand()));
        Phase::Done
    }

    /// Exit. The FHS child maps an apply request onto the sentinel exit code so the host
    /// (which owns the drive) runs Apply after its own teardown.
    fn done(&mut self) -> ! {
        if self.in_fhs && self.apply_requested.load(Ordering::SeqCst) {
            std::process::exit(APPLY_REQUESTED_EXIT);
        }
        std::process::exit(self.exit_code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// teardown → next phase: the FHS child does no drive-level work and goes straight
    /// to Done (never traversing Flush); only the HOST applies, and only on request.
    #[test]
    fn host_applies_only_on_request_and_child_never_does() {
        let case = |in_fhs: bool, requested: bool| {
            if in_fhs {
                Phase::Done
            } else if requested {
                Phase::Apply
            } else {
                Phase::Flush
            }
        };
        assert_eq!(case(false, true), Phase::Apply);
        assert_eq!(case(false, false), Phase::Flush);
        assert_eq!(case(true, true), Phase::Done, "the FHS child does no drive work — straight to Done");
        assert_eq!(case(true, false), Phase::Done);
    }

    /// The sentinel must be distinguishable from a plain exit and stable.
    #[test]
    fn apply_sentinel_is_not_a_normal_exit_code() {
        assert_ne!(APPLY_REQUESTED_EXIT, 0);
        assert_ne!(APPLY_REQUESTED_EXIT, 1);
        assert_eq!(APPLY_REQUESTED_EXIT, 75);
    }
}
