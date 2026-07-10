//! The project-agnostic loader runtime substrate: logging, the component-mount
//! machinery (squashfs FUSE-mount + extract, dmg attach, windows dir-in-place), the
//! NixOS FHS-entry (squashfuse-mount the closure + bubblewrap re-exec), the
//! component-pool discovery, the cache root + single-instance lock. The launch-time
//! progress UI (splash window / dialog / terminal bar / notification) lives in
//! `loader-splash`; this module re-exports its surface and keeps a thin [`show_splash`]
//! wrapper that injects the cache tools dir + the localized empty-text default.
//!
//! Extracted verbatim from the plan.ai launcher's main.rs. The consuming launcher
//! re-exports these (`pub(crate) use loader_core::*`) and its lifecycle state machine
//! drives them; project-specific concerns (electron, control plane, UI server, GPU
//! flavour detection, update/apply, i18n splash text) stay in the launcher.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

// Embedded static tools (non-empty only where applicable; see build.rs).
pub const SQUASHFUSE_LL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/squashfuse_ll"));
pub const UNSQUASHFS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/unsquashfs"));
pub const BWRAP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bwrap"));
// Userspace overlay (rootless-container tool): unions the host /nix/store with the helper
// closure where kernel overlayfs is restricted, so the host app's own store closure stays
// visible instead of being shadowed. Empty off-linux / when unset (dev / bare cargo).
pub const FUSE_OVERLAYFS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fuse-overlayfs"));

// The launch-time progress UI (splash window / dialog / terminal bar / notification) is
// its own library now; re-export its surface so consumers (and this crate's lifecycle)
// keep calling `notify` / `kill_spinner` / `Splash` / `SplashOpts` unqualified. The
// `show_splash` entry point is wrapped below to inject the cache-derived tools dir and
// the localized empty-text default.
pub use loader_splash::{
    kill_spinner, notify, SpinnerHandle, Splash, SplashLevel, SplashOpts, TermBar,
};

pub struct Mount {
    pub dest: PathBuf,
    pub kind: MountKind,
}
pub enum MountKind {
    Fuse,
    Dmg,
    None,
}

pub fn log(msg: &str) {
    eprintln!("[plan-ai] {msg}");
}

/// Show the splash — the one entry point every progress site uses. Thin wrapper over
/// [`loader_splash::show_splash`] that injects this crate's two owned concerns: the
/// cache-derived tools dir (where the embedded spinner is materialized) and the localized
/// empty-text default (i18n lives here, not in the splash library).
pub fn show_splash(opts: SplashOpts) -> Option<Splash> {
    let tools = cache_root().join("root").join("tools");
    if opts.text.is_empty() {
        let text = crate::i18n::t("starting-preparing", opts.brand);
        return loader_splash::show_splash(
            SplashOpts {
                text: &text,
                ..opts
            },
            &tools,
        );
    }
    loader_splash::show_splash(opts, &tools)
}

/// Show a level message (info / warning / error) with its symbol — the
/// [`show_splash`] sibling for notices, injecting the cache-derived tools dir.
/// `title` is the product brand (the window title + notification summary).
pub fn show_message(level: SplashLevel, text: &str, title: &str) -> Option<Splash> {
    let tools = cache_root().join("root").join("tools");
    loader_splash::show_message(level, text, title, &tools)
}

/// Roots beside the launcher where the shared components/ pool lives.
pub fn external_roots(here: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(ai) = std::env::var_os("APPIMAGE") {
        if let Some(d) = Path::new(&ai).parent() {
            roots.push(d.to_path_buf());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(p) = here.ancestors().nth(3) {
            roots.push(p.to_path_buf());
        }
    }
    roots.push(here.to_path_buf());
    if let Some(p) = here.parent() {
        roots.push(p.to_path_buf());
    }
    roots
}

/// This bundle's target key for the per-platform component group dir.
pub const POOL_TARGET: &str = if cfg!(target_os = "windows") {
    "win-x64"
} else if cfg!(target_os = "macos") {
    "mac-arm64"
} else if cfg!(target_arch = "aarch64") {
    "linux-arm64"
} else {
    "linux-x64"
};

// This launcher's product id (EXPECTED_PRODUCT), baked from loader.toml `[manifest].product`.
include!(concat!(env!("OUT_DIR"), "/product.rs"));

/// Does a component-pool `manifest.json` belong to THIS product? Reads its `product`
/// field and compares to the baked [`EXPECTED_PRODUCT`]. A drive can host more than one
/// product (e.g. this bundle in a `<product>/` subfolder beside a different product at the
/// drive root); without this check, pool discovery would walk up and silently adopt the
/// neighbour's components, then fail to launch in confusing ways. Skipped (always true)
/// when EXPECTED_PRODUCT is empty — bare-cargo/dev builds don't bake it. A manifest missing
/// `product` is treated as a mismatch so a foreign/legacy pool can't be adopted by accident.
fn manifest_is_ours(manifest: &Path) -> bool {
    if EXPECTED_PRODUCT.is_empty() {
        return true;
    }
    let Ok(txt) = fs::read_to_string(manifest) else {
        return false;
    };
    let found = serde_json::from_str::<serde_json::Value>(&txt)
        .ok()
        .and_then(|v| {
            v.get("product")
                .and_then(|p| p.as_str())
                .map(str::to_string)
        });
    match found {
        Some(p) if p == EXPECTED_PRODUCT => true,
        other => {
            log(&format!(
                "ignoring component pool {} — product {:?} != {EXPECTED_PRODUCT:?}",
                manifest.display(),
                other.as_deref().unwrap_or("<unset>")
            ));
            false
        }
    }
}

/// Resolve a `components/` root to the actual pool dir this target reads — but only if the
/// pool's manifest declares THIS product (see [`manifest_is_ours`]).
pub fn resolve_pool(base: &Path) -> Option<PathBuf> {
    let group = base.join(POOL_TARGET);
    if group.join("manifest.json").exists() {
        return manifest_is_ours(&group.join("manifest.json")).then_some(group);
    }
    if base.join("manifest.json").exists() {
        return manifest_is_ours(&base.join("manifest.json")).then(|| base.to_path_buf());
    }
    None
}

/// The drive root (where models/ + data/ live) for a resolved pool dir.
pub fn pool_drive_root(comp: &Path) -> Option<PathBuf> {
    let mut p = Some(comp);
    while let Some(cur) = p {
        if cur.file_name().is_some_and(|n| n == "components") {
            return cur.parent().map(Path::to_path_buf);
        }
        p = cur.parent();
    }
    comp.parent().map(Path::to_path_buf)
}

pub fn components_dir(here: &Path) -> Option<PathBuf> {
    if let Some(c) = std::env::var_os("PLANAI_COMPONENTS") {
        if let Some(p) = resolve_pool(&PathBuf::from(c)) {
            return Some(p);
        }
    }
    for r in external_roots(here) {
        if let Some(p) = resolve_pool(&r.join("components")) {
            return Some(p);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(entries) = fs::read_dir("/Volumes") {
            for e in entries.flatten() {
                if let Some(p) = resolve_pool(&e.path().join("components")) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// NixOS detection (always false off linux).
pub fn is_nixos() -> bool {
    if std::env::var_os("PLANAI_NIX_LD").is_some() {
        return true;
    }
    cfg!(target_os = "linux")
        && (Path::new("/etc/NIXOS").exists() || Path::new("/run/current-system/sw").exists())
}

/// Are we the copy re-executed inside the NixOS FHS sandbox (`PLANAI_FHS_REEXEC`)? The
/// host parent already took the run lock and mounted the components, so the child only
/// walks the stack. Always false off NixOS — the var is set solely by [`maybe_run_in_fhs`].
pub fn in_fhs() -> bool {
    std::env::var_os("PLANAI_FHS_REEXEC").is_some()
}

/// NixOS FHS entry: squashfuse-mount (or extract) the FHS-closure store, then in an
/// outer bubblewrap namespace provide it as /nix/store and re-exec OURSELF as a child
/// (PLANAI_FHS_REEXEC=1). Returns the child's exit code, or None when the FHS path
/// doesn't apply / can't be set up (caller runs bare).
#[cfg(target_os = "linux")]
pub fn maybe_run_in_fhs(exe: &Path, comp: Option<&Path>, spinner: &SpinnerHandle) -> Option<i32> {
    if in_fhs() || std::env::var_os("PLANAI_DEV").is_some() || !is_nixos() {
        return None;
    }
    let comp = comp?;
    // Re-exec OURSELF as the FHS child: it re-enters the lifecycle with PLANAI_FHS_REEXEC=1
    // and walks Prepare → Stack → Teardown → Done while the host waits.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let reexec = [(
        std::ffi::OsString::from("PLANAI_FHS_REEXEC"),
        std::ffi::OsString::from("1"),
    )];
    fhs_run(comp, spinner, exe, &args, &reexec)
}

/// Run a bundled foreign binary with the loader runtime, entering the NixOS FHS sandbox
/// when one is required so a generic (non-Nix) ELF tool finds its dynamic loader + libs.
/// Off NixOS — or in dev, or already inside the sandbox — it execs `bin` directly. `comp`
/// is the component pool (where the FHS helper store lives — pass what `components_dir`
/// resolved); `envs` are extra environment entries for the child. Never returns. This is
/// the loader-owned home for product CLI passthroughs (`<launcher> ollama …` etc.) so the
/// FHS entry is shared with the lifecycle's own re-exec rather than reinvented per product.
pub fn exec_bundled_tool(
    comp: Option<&Path>,
    bin: &Path,
    args: &[std::ffi::OsString],
    envs: &[(std::ffi::OsString, std::ffi::OsString)],
) -> ! {
    #[cfg(target_os = "linux")]
    {
        if !in_fhs() && std::env::var_os("PLANAI_DEV").is_none() && is_nixos() {
            if let Some(comp) = comp {
                let spinner: SpinnerHandle = std::sync::Arc::new(std::sync::Mutex::new(None));
                if let Some(code) = fhs_run(comp, &spinner, bin, args, envs) {
                    std::process::exit(code);
                }
                log("NixOS FHS: sandbox unavailable — running the tool bare");
            }
        }
    }
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    match cmd.status() {
        Ok(st) => std::process::exit(st.code().unwrap_or(1)),
        Err(e) => {
            log(&format!("failed to run {}: {e}", bin.display()));
            std::process::exit(1);
        }
    }
}

/// Enter the NixOS FHS sandbox and run `program args` with `envs` applied, returning the
/// child's exit code — or None when the helper store/wrapper isn't available so the caller
/// runs the program bare. Shared by the lifecycle's self re-exec ([`maybe_run_in_fhs`]) and
/// the bundled-tool passthrough ([`exec_bundled_tool`]): squashfuse-mount (or extract) the
/// FHS-closure store, then provide it as /nix/store in an outer bubblewrap namespace.
#[cfg(target_os = "linux")]
fn fhs_run(
    comp: &Path,
    spinner: &SpinnerHandle,
    program: &Path,
    args: &[std::ffi::OsString],
    envs: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<i32> {
    let wrapper = fs::read_to_string(comp.join("nixos-fhs.path"))
        .ok()?
        .trim()
        .to_string();
    if wrapper.is_empty() {
        return None;
    }
    let squashfs = comp.join("nixos-fhs.squashfs");
    if !squashfs.exists() {
        log("NixOS FHS: helper squashfs missing — generic binaries may not run");
        return None;
    }
    let tools = cache_root().join("root").join("tools");
    let bwrap = ensure_tool(&tools, "bwrap", BWRAP).or_else(|| {
        log("NixOS FHS: no embedded bwrap — running bare");
        None
    })?;
    let store_root = cache_root().join("root").join("dist").join("nixos-fhs");
    detach_stale_mount(&store_root);
    if fs::create_dir_all(&store_root).is_err() {
        return None;
    }
    let mut mounted = false;
    if let Some(sf) = ensure_tool(&tools, "squashfuse_ll", SQUASHFUSE_LL) {
        let mut cmd = Command::new(&sf);
        cmd.arg(&squashfs).arg(&store_root);
        if let Some(fm) = find_fusermount() {
            cmd.env("FUSERMOUNT_PROG", fm);
        }
        mounted = cmd.status().map(|s| s.success()).unwrap_or(false) && is_mountpoint(&store_root);
    }
    if !mounted {
        let us = ensure_tool(&tools, "unsquashfs", UNSQUASHFS)?;
        log("NixOS FHS: FUSE mount failed — extracting helper store");
        let ok = Command::new(&us)
            .args(["-f", "-no-progress", "-d"])
            .arg(&store_root)
            .arg(&squashfs)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            log("NixOS FHS: extract failed — running bare");
            return None;
        }
    }
    kill_spinner(spinner);
    let mut cmd = Command::new(&bwrap);
    cmd.args(["--dev-bind", "/", "/"]);
    // How /nix/store is provided inside the sandbox, best first:
    //  - overlay      : kernel rw-overlay merging helper closure + host store (where allowed)
    //  - fuse-overlay : userspace union of the two, for machines that forbid kernel overlayfs
    //  - bind         : last resort — shadow the host store with the helper closure alone
    // The union modes keep the host app's OWN store closure visible; the bare bind hides it,
    // which only works if the helper closure is transitively complete for what's run.
    let mut overlay_mount: Option<PathBuf> = None;
    let mode = if fhs_store_mode(&bwrap) == "overlay" {
        cmd.arg("--overlay-src")
            .arg(&store_root)
            .arg("--overlay-src")
            .arg("/nix/store")
            .args(["--ro-overlay", "/nix/store"]);
        "overlay"
    } else if let Some(merged) = fuse_overlay_store(&tools, &store_root) {
        // Bind the userspace-unioned view over /nix/store — one mount, no mkdir into the
        // host's RO store, no kernel overlayfs.
        cmd.arg("--ro-bind").arg(&merged).arg("/nix/store");
        overlay_mount = Some(merged);
        "fuse-overlay"
    } else {
        // Per-entry `--ro-bind X /nix/store/X` can't work on NixOS: bwrap must mkdir
        // each mountpoint inside the host's read-only /nix/store. Bind the whole helper
        // closure over /nix/store in one mount — no mkdir into the RO store, no overlayfs.
        cmd.arg("--ro-bind").arg(&store_root).arg("/nix/store");
        "bind"
    };
    log(&format!(
        "NixOS FHS: entering sandbox (store provided via {mode})"
    ));
    cmd.arg("--").arg(&wrapper).arg(program).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let code = match cmd.status() {
        Ok(s) => Some(s.code().unwrap_or(0)),
        Err(e) => {
            log(&format!(
                "NixOS FHS: bwrap spawn failed: {e} — running bare"
            ));
            None
        }
    };
    // Unmount the union view (references store_root) before the closure mount under it.
    if let Some(merged) = &overlay_mount {
        let fm = find_fusermount().unwrap_or_else(|| "fusermount".into());
        let _ = Command::new(&fm).arg("-u").arg(merged).status();
    }
    if mounted {
        let fm = find_fusermount().unwrap_or_else(|| "fusermount".into());
        let _ = Command::new(&fm).arg("-u").arg(&store_root).status();
    }
    code
}

/// Union the host /nix/store with the helper FHS closure via userspace fuse-overlayfs — no
/// kernel overlayfs, so it works on machines that restrict it. Returns the merged mountpoint
/// to bind over /nix/store, or None when fuse-overlayfs isn't embedded or the mount fails
/// (caller falls back to the bare closure bind). Unmount with fusermount, like the squashfuse
/// mount. Lowerdirs are read-only and left-priority, so helper entries win on any hash clash.
#[cfg(target_os = "linux")]
fn fuse_overlay_store(tools: &Path, store_root: &Path) -> Option<PathBuf> {
    let fo = ensure_tool(tools, "fuse-overlayfs", FUSE_OVERLAYFS)?;
    let merged = cache_root().join("root").join("dist").join("nixos-merged");
    detach_stale_mount(&merged);
    fs::create_dir_all(&merged).ok()?;
    let mut cmd = Command::new(&fo);
    cmd.arg("-o")
        .arg(format!("lowerdir={}:/nix/store", store_root.display()))
        .arg(&merged);
    if let Some(fm) = find_fusermount() {
        cmd.env("FUSERMOUNT_PROG", fm);
    }
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false) && is_mountpoint(&merged);
    ok.then_some(merged)
}

/// Probe unprivileged overlayfs via the embedded bwrap, returning "overlay" or "bind".
#[cfg(target_os = "linux")]
pub fn fhs_store_mode(bwrap: &Path) -> &'static str {
    let probe = cache_root().join("ovl-probe");
    let low = probe.join("low");
    let low2 = probe.join("low2");
    let _ = fs::create_dir_all(&low);
    let _ = fs::create_dir_all(&low2);
    let _ = fs::write(low.join("marker"), b"ok");
    let ok = Command::new(bwrap)
        .args(["--ro-bind", "/", "/", "--overlay-src"])
        .arg(&low)
        .arg("--overlay-src")
        .arg(&low2)
        .args(["--ro-overlay", "/tmp", "cat", "/tmp/marker"])
        .output()
        .map(|o| o.status.success() && o.stdout == b"ok")
        .unwrap_or(false);
    let _ = fs::remove_dir_all(&probe);
    if ok {
        "overlay"
    } else {
        "bind"
    }
}

/// Single-instance guard: exclusive advisory lock on a file in the cache root.
/// Ok(File) = locked (keep alive). Err(true) = another instance holds it.
/// Err(false) = couldn't lock (proceed anyway).
pub fn acquire_instance_lock() -> Result<std::fs::File, bool> {
    use fs2::FileExt;
    let path = cache_root().join("instance.lock");
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let file = match fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => {
            log(&format!(
                "instance lock: cannot open {} ({e}) — skipping guard",
                path.display()
            ));
            return Err(false);
        }
    };
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(_) => Err(true),
    }
}

/// Take the single-instance guard for a host run, ready to hand to the lifecycle
/// [`crate::lifecycle::Ctx`]. The FHS child is part of the same run (the host already
/// holds the lock), so it never takes its own → `None` — FHS is the loader's concern,
/// so the detection is internal, not a caller parameter. If another instance already
/// holds it, a second launch would fight over the supervisor socket + ports, so notify
/// the user (localized, `{$brand}`) and exit. `Err(false)` from the primitive (couldn't
/// create the lock file) proceeds unguarded → `None`.
pub fn acquire_run_lock(brand: &str) -> Option<std::fs::File> {
    if in_fhs() {
        return None;
    }
    match acquire_instance_lock() {
        Ok(f) => Some(f),
        Err(true) => {
            log(&format!(
                "another {brand} instance is already running — exiting"
            ));
            notify(brand, &crate::i18n::t("already-running", brand));
            std::process::exit(0);
        }
        Err(false) => None,
    }
}

/// The prepared component tree (`PLANAI_RESOURCES`), where the mounted components
/// (runtime/ ollama/ ow-assets/ …) live. Falls back to `dist` for dev layouts.
pub fn resources_root() -> PathBuf {
    std::env::var_os("PLANAI_RESOURCES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("dist"))
}

/// The writable USB-side root holding models/ + data/ (`PLANAI_PORTABLE_ROOT`); else
/// the launcher's own dir. The update apply + relaunch resolve the drive through this.
pub fn portable_root() -> PathBuf {
    if let Some(p) = std::env::var_os("PLANAI_PORTABLE_ROOT") {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Create `p` (best-effort) and return it.
pub fn ensure_dir(p: PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(&p);
    p
}

/// The leaf dir name under the OS cache base (`<base>/<name>`). Product-specific —
/// set once at startup from [`crate::lifecycle::Project::cache_dir_name`] (the
/// lifecycle does this; a consumer with pre-lifecycle cache_root() callers — e.g.
/// CLI subcommands — should call this in `main` first). Defaults to `plan-ai`.
static CACHE_DIR_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set the cache leaf dir name (see [`CACHE_DIR_NAME`]). First call wins; later
/// calls (and calls after any `cache_root()`) are ignored, so set it before use.
pub fn set_cache_dir_name(name: &str) {
    let _ = CACHE_DIR_NAME.set(name.to_string());
}

fn cache_dir_name() -> &'static str {
    CACHE_DIR_NAME
        .get()
        .map(String::as_str)
        .unwrap_or("plan-ai")
}

pub fn cache_root() -> PathBuf {
    if let Some(c) = std::env::var_os("PLANAI_CACHE") {
        return PathBuf::from(c);
    }
    let base = if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches"))
    } else if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
    };
    base.unwrap_or_else(std::env::temp_dir)
        .join(cache_dir_name())
}

/// Flush filesystem write buffers to disk on exit, so data the stack wrote to the
/// (USB) drive — service data dirs, model stores under the portable root — is
/// persisted before the user pulls it, then tell them (in their locale) it's safe to
/// unplug. Best-effort; call AFTER tearing the component mounts down for max safety.
pub fn flush_drive(brand: &str) {
    #[cfg(unix)]
    {
        // sync(1) flushes all mounted filesystems' buffers (incl. the USB).
        let _ = Command::new("sync").status();
    }
    #[cfg(windows)]
    {
        // Flush the volume that holds the portable root (models/ + data/).
        let root = portable_root();
        if let Some(drive) = root
            .to_str()
            .map(|s| s.trim_start_matches(r"\\?\"))
            .and_then(|s| s.chars().next())
        {
            let _ = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!("Write-VolumeCache -DriveLetter {drive}"),
                ])
                .status();
        }
    }
    notify(brand, &crate::i18n::t("safe-to-unplug", brand));
}

/// Locate the prepared component tree (PLANAI_RESOURCES). A running launcher mounts it
/// at `<cache>/root/dist` and exports the env; a standalone CLI invocation inherits
/// neither, so fall back to that well-known path and export it so resource resolvers
/// work. None if nothing's mounted.
pub fn ensure_resources() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PLANAI_RESOURCES")
        .map(PathBuf::from)
        .filter(|p| p.exists())
    {
        return Some(p);
    }
    let dist = cache_root().join("root").join("dist");
    if dist.exists() {
        std::env::set_var("PLANAI_RESOURCES", &dist);
        return Some(dist);
    }
    None
}

/// Pick the component flavour base name present in `comp` for this OS's format.
pub fn pick_base(comp: &Path, prefix: &str) -> Option<String> {
    for ent in fs::read_dir(comp).ok()?.flatten() {
        let n = ent.file_name().to_string_lossy().into_owned();
        if !n.starts_with(prefix) {
            continue;
        }
        #[cfg(target_os = "windows")]
        if ent.path().is_dir() {
            return Some(n);
        }
        #[cfg(target_os = "macos")]
        if n.ends_with(".dmg") {
            return Some(n.trim_end_matches(".dmg").to_string());
        }
        #[cfg(target_os = "linux")]
        if n.ends_with(".squashfs") {
            return Some(n.trim_end_matches(".squashfs").to_string());
        }
    }
    None
}

/// Write an embedded tool to `dir` once and return its path.
pub fn ensure_tool(dir: &Path, name: &str, bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    let p = dir.join(name);
    if !p.exists() {
        fs::create_dir_all(dir).ok()?;
        fs::write(&p, bytes).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
        }
    }
    Some(p)
}

/// Resolve an OS-suffixed tool inside a component pool dir: `<base>-windows.exe` /
/// `<base>-darwin` / `<base>-linux`, falling back to the bare `<base>[.exe]` — so one
/// pool can hold every platform's copy side by side.
pub fn pool_tool(comp: &Path, base: &str) -> Option<PathBuf> {
    let names: [String; 2] = if cfg!(target_os = "windows") {
        [format!("{base}-windows.exe"), format!("{base}.exe")]
    } else if cfg!(target_os = "macos") {
        [format!("{base}-darwin"), base.to_string()]
    } else {
        [format!("{base}-linux"), base.to_string()]
    };
    names.iter().map(|n| comp.join(n)).find(|p| p.exists())
}

/// Copy a pool tool ([`pool_tool`]) into the writable `tools` dir + make it executable,
/// so it runs even off a FAT32 USB (no exec bit). On Windows the redist DLLs the pool
/// ships beside the tool (e.g. VCRUNTIME140.dll for an msvc-linked exe) are copied next
/// to the destination .exe — the loader searches the exe's own dir first, so without
/// them it dies with "VCRUNTIME140.dll not found". On copy failure the tool runs from
/// the pool path instead, where those DLLs already sit beside it.
pub fn prepare_pool_tool(comp: &Path, tools: &Path, base: &str) -> Option<PathBuf> {
    let src = pool_tool(comp, base)?;
    let name = if cfg!(target_os = "windows") {
        format!("{base}.exe")
    } else {
        base.to_string()
    };
    let dst = tools.join(name);
    let _ = fs::create_dir_all(tools);
    if fs::copy(&src, &dst).is_err() {
        return Some(src);
    }
    #[cfg(target_os = "windows")]
    if let Some(dir) = src.parent() {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll")) {
                    if let Some(fname) = p.file_name() {
                        let _ = fs::copy(&p, tools.join(fname));
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
    }
    Some(dst)
}

pub fn is_mountpoint(p: &Path) -> bool {
    match (
        fs::metadata(p),
        p.parent().and_then(|pp| fs::metadata(pp).ok()),
    ) {
        (Ok(a), Some(b)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                return a.dev() != b.dev();
            }
            #[allow(unreachable_code)]
            false
        }
        _ => false,
    }
}

pub fn find_fusermount() -> Option<String> {
    if let Ok(p) = std::env::var("FUSERMOUNT_PROG") {
        return Some(p);
    }
    let mut dirs: Vec<String> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(String::from)
        .collect();
    dirs.extend(["/run/wrappers/bin", "/usr/bin", "/bin", "/usr/local/bin"].map(String::from));
    for name in ["fusermount3", "fusermount"] {
        for d in &dirs {
            if !d.is_empty() && Path::new(d).join(name).exists() {
                return Some(format!("{d}/{name}"));
            }
        }
    }
    None
}

/// Tear down a stale mount leaked by a crashed prior run before remounting onto it.
#[cfg(unix)]
pub fn detach_stale_mount(dest: &Path) {
    if !is_mountpoint(dest) {
        return;
    }
    log(&format!(
        "{}: stale mount from a prior run — detaching before remount",
        dest.display()
    ));
    #[cfg(target_os = "macos")]
    {
        if !Command::new("hdiutil")
            .arg("detach")
            .arg(dest)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            let _ = Command::new("hdiutil")
                .arg("detach")
                .arg("-force")
                .arg(dest)
                .status();
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let fm = find_fusermount().unwrap_or_else(|| "fusermount".into());
        if !Command::new(&fm)
            .arg("-u")
            .arg(dest)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            let _ = Command::new(&fm).arg("-uz").arg(dest).status();
        }
    }
}

/// A dev override directory for a component slot: `PLANAI_OVERRIDE_<SLOT>` (uppercased,
/// `-`→`_`) pointing at an existing dir. Lets `--with <slot>=<dir>` run a locally-built
/// component in place of the pooled one — generic "replace this component with this
/// folder", over every mounted slot (runtime / ollama / app / usbd / hermes / …).
pub fn override_dir(slot: &str) -> Option<PathBuf> {
    let key = format!(
        "PLANAI_OVERRIDE_{}",
        slot.to_ascii_uppercase().replace('-', "_")
    );
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// Apply `--with <slot>=<dir>` dev overrides to the process env: each becomes a
/// `PLANAI_OVERRIDE_<SLOT>` var [`override_dir`]/[`provide_or_override`] read at mount
/// time. Generic over every mounted slot. `Err` carries a malformed spec for the caller
/// to surface; call this BEFORE snapshotting the env so a post-update relaunch keeps them.
pub fn apply_slot_overrides(specs: &[String]) -> Result<(), String> {
    for spec in specs {
        let Some((name, dir)) = spec.split_once('=') else {
            return Err(format!("--with: expected <slot>=<dir>, got {spec}"));
        };
        let key = format!(
            "PLANAI_OVERRIDE_{}",
            name.to_ascii_uppercase().replace('-', "_")
        );
        let p = Path::new(dir)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(dir));
        log(&format!("dev override: {key}={}", p.display()));
        std::env::set_var(&key, &p);
    }
    Ok(())
}

/// Make an override dir available at `dest` (symlink; junction/copy on windows) — the
/// same in-place shape provide() leaves for a windows dir, so teardown is a no-op
/// (`MountKind::None`).
pub fn link_override(dir: &Path, dest: &Path) -> std::io::Result<MountKind> {
    #[cfg(unix)]
    detach_stale_mount(dest);
    let _ = fs::remove_dir_all(dest);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir, dest)?;
    #[cfg(windows)]
    {
        if !make_junction(dest, dir) {
            std::os::windows::fs::symlink_dir(dir, dest).or_else(|_| copy_dir(dir, dest))?;
        }
    }
    log(&format!(
        "{}: dev override — {} (used in place)",
        dest.display(),
        dir.display()
    ));
    Ok(MountKind::None)
}

/// `provide()`, unless a dev override dir is set for `slot` (`PLANAI_OVERRIDE_<slot>`,
/// e.g. via `--with <slot>=<dir>`) — then link that local folder in place instead.
/// Generic "replace this component with this folder"; used by a consumer's mount loop.
pub fn provide_or_override(
    comp: &Path,
    base: &str,
    dest: &Path,
    slot: &str,
    tools_dir: &Path,
    force_extract: bool,
) -> std::io::Result<MountKind> {
    match override_dir(slot) {
        Some(dir) => link_override(&dir, dest),
        None => provide(comp, base, dest, tools_dir, force_extract),
    }
}

/// Create a directory junction at `dest` -> `src` via `cmd /C mklink /J`, returning
/// whether it took. `cmd` treats `/` as a switch introducer, so a forward-slashed path
/// (e.g. a pool resolved with `/`-separators, as when the launcher is run from a
/// forward-slashed cwd) makes mklink read `/Users`, `/foo` as invalid switches and the
/// junction silently fails — so we feed it BACKSLASH-separated paths. (The Rust symlink/
/// copy fallbacks accept either separator, so only the cmd builtin needs this.)
#[cfg(target_os = "windows")]
fn make_junction(dest: &Path, src: &Path) -> bool {
    let win = |p: &Path| p.to_string_lossy().replace('/', "\\");
    Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(win(dest))
        .arg(win(src))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Extract `squashfs` into a per-version dir under `<dist>/.slots/<base>-<tag>/`
/// and symlink `dest` at it, instead of extracting in place. Benefits: a different
/// build's leftover files can't survive at `dest` (each version is its own dir),
/// the swap is atomic (one symlink), and old versions are GC'd rather than piling
/// up read-only. The version `tag` is a cheap fingerprint of the squashfs (size +
/// mtime) — extraction is skipped when that version is already unpacked.
#[cfg(unix)]
fn extract_versioned(
    base: &str,
    squashfs: &Path,
    dest: &Path,
    tools_dir: &Path,
) -> std::io::Result<MountKind> {
    let us = ensure_tool(tools_dir, "unsquashfs", UNSQUASHFS)
        .ok_or_else(|| std::io::Error::other("no unsquashfs available"))?;
    let tag = version_tag(squashfs);
    let slots = dest
        .parent()
        .map(|p| p.join(".slots"))
        .unwrap_or_else(|| PathBuf::from(".slots"));
    let vdir = slots.join(format!("{base}-{tag}"));
    let marker = vdir.join(".extracted"); // written only after a full, successful extract

    if !marker.exists() {
        let _ = fs::remove_dir_all(&vdir); // clear a half-extracted leftover
        fs::create_dir_all(&vdir)?;
        log(&format!("{base}: extracting v{tag} (squashfs)"));
        let ok = Command::new(&us)
            .args(["-f", "-no-progress", "-d"])
            .arg(&vdir)
            .arg(squashfs)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = fs::remove_dir_all(&vdir);
            return Err(std::io::Error::other("unsquashfs failed"));
        }
        let _ = fs::write(&marker, tag.as_bytes());
    } else {
        log(&format!("{base}: reusing extracted v{tag}"));
    }

    // Point `dest` at the versioned dir (replacing the empty dir provide() made for
    // the FUSE attempt). teardown sees MountKind::None — nothing to unmount.
    let _ = fs::remove_dir_all(dest);
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    std::os::unix::fs::symlink(&vdir, dest)?;
    gc_old_versions(&slots, base, &tag);
    Ok(MountKind::None)
}

/// A cheap content fingerprint for a squashfs artifact: its size + mtime, hex.
/// Avoids hashing a multi-hundred-MB file on every launch; size+mtime changes
/// whenever an update rewrites the artifact.
#[cfg(unix)]
fn version_tag(p: &Path) -> String {
    fs::metadata(p)
        .ok()
        .map(|m| {
            let size = m.len();
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{size:x}-{mtime:x}")
        })
        .unwrap_or_else(|| "0".to_string())
}

/// Remove every `<slots>/<base>-*` version dir except the one we just linked, so
/// stale extracted assets from prior versions don't accumulate on the drive.
#[cfg(unix)]
fn gc_old_versions(slots: &Path, base: &str, keep_tag: &str) {
    let keep = format!("{base}-{keep_tag}");
    let prefix = format!("{base}-");
    if let Ok(rd) = fs::read_dir(slots) {
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(n) = name.to_str() else { continue };
            if n.starts_with(&prefix) && n != keep {
                log(&format!("{base}: removing stale extracted {n}"));
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
}

/// Make a component available at `dest`. Returns how it was provided (for teardown).
pub fn provide(
    comp: &Path,
    base: &str,
    dest: &Path,
    tools_dir: &Path,
    force_extract: bool,
) -> std::io::Result<MountKind> {
    #[cfg(target_os = "windows")]
    {
        let dir = comp.join(base);
        if dir.is_dir() {
            let _ = fs::remove_dir_all(dest);
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let junction = make_junction(dest, &dir);
            if junction {
                log(&format!("{base}: directory junction (used in place)"));
                return Ok(MountKind::None);
            }
            std::os::windows::fs::symlink_dir(&dir, dest).or_else(|_| copy_dir(&dir, dest))?;
            log(&format!("{base}: directory used in place"));
            return Ok(MountKind::None);
        }
    }
    #[cfg(unix)]
    detach_stale_mount(dest);
    // A prior versioned extract leaves `dest` as a SYMLINK into `.slots/`. Drop it
    // before the mountpoint logic below (remove_dir_all chokes on a symlinked dir,
    // and squashfuse needs a real empty dir to mount onto).
    #[cfg(unix)]
    if dest
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = fs::remove_file(dest);
    }
    let squashfs = comp.join(format!("{base}.squashfs"));
    if squashfs.exists() {
        // Start from a clean `dest` for the FUSE attempt (a populated dir makes the
        // mount fail). The extract fallback no longer writes here — it extracts into
        // a per-version `.slots/<base>-<tag>/` dir and symlinks `dest` at it (see
        // [`extract_versioned`]), so stale files from a different build can't survive
        // in place and old versions are GC'd rather than overwritten.
        #[cfg(unix)]
        if !is_mountpoint(dest) {
            let _ = fs::remove_dir_all(dest);
        }
        fs::create_dir_all(dest)?;
        if !force_extract {
            if let Some(sf) = ensure_tool(tools_dir, "squashfuse_ll", SQUASHFUSE_LL) {
                let mut cmd = Command::new(&sf);
                cmd.arg(&squashfs).arg(dest);
                if let Some(fm) = find_fusermount() {
                    cmd.env("FUSERMOUNT_PROG", fm);
                }
                if cmd.status().map(|s| s.success()).unwrap_or(false) && is_mountpoint(dest) {
                    log(&format!("{base}: mounted (squashfs)"));
                    return Ok(MountKind::Fuse);
                }
            }
        }
        #[cfg(unix)]
        {
            return extract_versioned(base, &squashfs, dest, tools_dir);
        }
        #[cfg(not(unix))]
        {
            if let Some(us) = ensure_tool(tools_dir, "unsquashfs", UNSQUASHFS) {
                log(&format!("{base}: extracting (squashfs)"));
                let ok = Command::new(&us)
                    .args(["-f", "-no-progress", "-d"])
                    .arg(dest)
                    .arg(&squashfs)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    return Ok(MountKind::None);
                }
            }
            return Err(std::io::Error::other("mount/extract squashfs failed"));
        }
    }
    let dmg = comp.join(format!("{base}.dmg"));
    if dmg.exists() {
        fs::create_dir_all(dest)?;
        let attach = |extra: &[&str]| {
            Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-noverify"])
                .args(extra)
                .arg("-mountpoint")
                .arg(dest)
                .arg(&dmg)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        if attach(&[]) || attach(&["-imagekey", "diskimage-class=CRawDiskImage"]) {
            log(&format!("{base}: mounted (dmg)"));
            return Ok(MountKind::Dmg);
        }
        return Err(std::io::Error::other("hdiutil attach failed"));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("component {base} not found"),
    ))
}

#[allow(dead_code)] // used only on windows (dir-in-place fallback)
pub fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let to = dst.join(ent.file_name());
        if ent.file_type()?.is_dir() {
            copy_dir(&ent.path(), &to)?;
        } else {
            fs::copy(ent.path(), &to)?;
        }
    }
    Ok(())
}

// Component-mount teardown now lives in the `teardown` sidecar (per-mount state
// machine + process-tree reap); see `crate::teardown::unmount_all`.

#[cfg(test)]
mod override_tests {
    use super::*;

    #[test]
    fn override_dir_reads_env_and_link_override_links_in_place() {
        let base = std::env::temp_dir().join(format!("loader-override-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("local-build");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("marker"), b"ok").unwrap();

        // override_dir: PLANAI_OVERRIDE_<SLOT> (uppercased, '-'→'_'), only when a dir.
        std::env::set_var("PLANAI_OVERRIDE_OW_ASSETS", &src);
        assert_eq!(override_dir("ow-assets").as_deref(), Some(src.as_path()));
        assert!(override_dir("missing").is_none());
        std::env::set_var("PLANAI_OVERRIDE_NOPE", "/no/such/dir");
        assert!(
            override_dir("nope").is_none(),
            "non-dir override is ignored"
        );

        // link_override: the dir is reachable at dest (in place), teardown is a no-op.
        let dest = base.join("dist").join("ow-assets");
        let kind = link_override(&src, &dest).unwrap();
        assert!(matches!(kind, MountKind::None));
        assert_eq!(fs::read_to_string(dest.join("marker")).unwrap(), "ok");

        std::env::remove_var("PLANAI_OVERRIDE_OW_ASSETS");
        std::env::remove_var("PLANAI_OVERRIDE_NOPE");
        let _ = fs::remove_dir_all(&base);
    }
}
