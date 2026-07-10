//! The loader's launch-time progress UI — the single splash abstraction every progress
//! site drives, plus its fallback chain and the embedded native spinner binary.
//!
//! [`show_splash`] picks the best backend that can actually render here: the native
//! [plan-ai-spinner] window (proven once by a `--selftest`), else a desktop progress
//! dialog (zenity/kdialog/yad/dialog on linux), else an in-process terminal bar
//! ([`TermBar`]), else a one-shot desktop [`notify`]ication — always yielding something.
//! [`Splash`] hides which backend won behind `set_text`/`set_progress`/`close`.
//!
//! Extracted from loader-core's runtime substrate so the progress UI is a self-contained
//! library: loader-core embeds nothing splash-related itself, re-exports these symbols,
//! and drives them with the cache-derived tools dir + localized text (it keeps a thin
//! `show_splash` wrapper that injects both).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The cross-built splash spinner binary, embedded at build time from
/// `PLANAI_SPINNER_BIN` (empty in dev / bare cargo — see build.rs; then
/// [`materialize_spinner`] uses the `PLANAI_SPINNER` dev override instead).
pub const SPINNER_BIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/spinner"));

/// The localized default isn't available here (i18n lives in loader-core); the wrapper
/// there resolves empty text before delegating, so this generic stand-in is only hit by
/// a direct library caller that passes empty text.
const DEFAULT_TEXT: &str = "Starting…";

fn log(msg: &str) {
    eprintln!("[plan-ai] {msg}");
}

/// Best-effort cross-platform desktop notification (notify-rust).
pub fn notify(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .show();
}

/// A running splash — the single shared progress abstraction for GUI + terminal.
pub enum Splash {
    Proc(std::process::Child),
    Term(TermBar),
    Notify,
}

impl Splash {
    pub fn set_text(&mut self, text: &str) {
        match self {
            Splash::Proc(child) => write_proc_line(child, &format!("#{text}")),
            Splash::Term(bar) => bar.set_text(text),
            Splash::Notify => {}
        }
    }
    pub fn set_progress(&mut self, pct: u8) {
        match self {
            Splash::Proc(child) => write_proc_line(child, &pct.min(100).to_string()),
            Splash::Term(bar) => bar.set_progress(pct),
            Splash::Notify => {}
        }
    }
    pub fn close(self) {
        match self {
            Splash::Proc(mut child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Splash::Term(bar) => bar.close(),
            Splash::Notify => {}
        }
    }
    /// The splash window's process id, when it is a subprocess (GUI/dialog
    /// backend). Lets a teardown process-tree reaper spare the live "quitting"
    /// splash — and its subtree — while it kills everything else.
    pub fn pid(&self) -> Option<u32> {
        match self {
            Splash::Proc(child) => Some(child.id()),
            _ => None,
        }
    }
}

fn write_proc_line(child: &mut std::process::Child, line: &str) {
    if let Some(stdin) = child.stdin.as_mut() {
        use std::io::Write;
        let _ = writeln!(stdin, "{line}");
        let _ = stdin.flush();
    }
}

/// In-process terminal progress backend (a single `\r`-redrawn line on stderr).
pub struct TermBar {
    label: String,
    progress: bool,
    pct: u8,
}

impl TermBar {
    const WIDTH: usize = 24;
    fn new(label: String, progress: bool) -> Self {
        let bar = TermBar {
            label,
            progress,
            pct: 0,
        };
        bar.draw();
        bar
    }
    fn draw(&self) {
        use std::io::Write;
        let mut err = std::io::stderr();
        if self.progress {
            let filled = (self.pct as usize * Self::WIDTH) / 100;
            let bar: String = "█".repeat(filled) + &"░".repeat(Self::WIDTH - filled);
            let _ = write!(err, "\r[plan-ai] {} ▕{}▏ {:>3}%", self.label, bar, self.pct);
        } else {
            let _ = write!(err, "\r[plan-ai] {} …", self.label);
        }
        let _ = err.flush();
    }
    fn set_text(&mut self, text: &str) {
        self.label = text.to_string();
        self.draw();
    }
    fn set_progress(&mut self, pct: u8) {
        self.pct = pct.min(100);
        self.draw();
    }
    fn close(self) {
        use std::io::Write;
        let _ = writeln!(std::io::stderr());
    }
}

/// Shared handle to the launch-time splash (closed on /api/ready, timeout, or exit).
pub type SpinnerHandle = std::sync::Arc<std::sync::Mutex<Option<Splash>>>;

/// Close the splash if it's still up. Idempotent (Option::take).
pub fn kill_spinner(h: &SpinnerHandle) {
    if let Ok(mut g) = h.lock() {
        if let Some(splash) = g.take() {
            splash.close();
        }
    }
}

/// Options for the splash window.
#[derive(Clone, Copy)]
pub struct SplashOpts<'a> {
    pub text: &'a str,
    pub progress: bool,
    /// Product brand — the dialog/notification title, and the brand filled into the
    /// localized default when `text` is empty. Pass [`crate::lifecycle::Project::brand`].
    pub brand: &'a str,
}

/// Severity of a [`show_message`] notice — the spinner draws its symbol + accent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SplashLevel {
    Info,
    Warning,
    Error,
}

impl SplashLevel {
    /// The `--level` value the spinner binary expects.
    fn flag(self) -> &'static str {
        match self {
            SplashLevel::Info => "info",
            SplashLevel::Warning => "warning",
            SplashLevel::Error => "error",
        }
    }
}

/// Is `bin` an executable on $PATH?
#[cfg(target_os = "linux")]
fn in_path(bin: &str) -> bool {
    which::which(bin).is_ok()
}

#[cfg(target_os = "linux")]
fn spawn_system_progress_dialog(opts: SplashOpts) -> Option<std::process::Child> {
    use std::io::IsTerminal;
    use std::process::Stdio;
    let title = opts.brand;
    let text = if opts.text.is_empty() {
        DEFAULT_TEXT.to_string()
    } else {
        opts.text.to_string()
    };
    let have_display = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|k| std::env::var_os(k).map(|v| !v.is_empty()).unwrap_or(false));
    if have_display && in_path("zenity") {
        let mut c = Command::new("zenity");
        c.args(["--progress", "--no-cancel", "--auto-close", "--width=360"]);
        if !opts.progress {
            c.arg("--pulsate");
        }
        return c
            .arg(format!("--title={title}"))
            .arg(format!("--text={text}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    if have_display && in_path("kdialog") {
        return Command::new("kdialog")
            .arg(format!("--title={title}"))
            .args(["--progressbar", &text, "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    if have_display && in_path("yad") {
        let mut c = Command::new("yad");
        c.args(["--progress", "--no-buttons", "--auto-close"]);
        if !opts.progress {
            c.arg("--pulsate");
        }
        return c
            .arg(format!("--title={title}"))
            .arg(format!("--text={text}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    if std::io::stderr().is_terminal() && in_path("dialog") {
        return Command::new("dialog")
            .args(["--title", title, "--gauge", &text, "8", "70", "0"])
            .stdin(Stdio::piped())
            .spawn()
            .ok();
    }
    log("no system dialog (zenity/kdialog/yad/dialog) found — no splash");
    None
}

/// Write the embedded splash spinner (or a PLANAI_SPINNER dev override) into
/// `tools_dir` + chmod +x. `tools_dir` is the loader's `<cache>/root/tools`
/// (passed by loader-core, which owns the cache root).
fn materialize_spinner(tools_dir: &Path) -> Option<PathBuf> {
    let _ = fs::create_dir_all(tools_dir);
    let name = if cfg!(target_os = "windows") {
        "plan-ai-spinner.exe"
    } else {
        "plan-ai-spinner"
    };
    let bin = tools_dir.join(name);
    let written = if !SPINNER_BIN.is_empty() {
        match fs::write(&bin, SPINNER_BIN) {
            Ok(()) => true,
            Err(e) => {
                log(&format!("spinner: write {} failed: {e}", bin.display()));
                false
            }
        }
    } else if let Some(dev) = std::env::var_os("PLANAI_SPINNER")
        .map(PathBuf::from)
        .filter(|p| p.exists())
    {
        match fs::copy(&dev, &bin) {
            Ok(_) => true,
            Err(e) => {
                log(&format!("spinner: copy dev override failed: {e}"));
                false
            }
        }
    } else {
        log("spinner: no embedded binary (built without PLANAI_SPINNER_BIN) and no PLANAI_SPINNER override");
        false
    };
    if !written {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
    }
    Some(bin)
}

/// Probe ONCE whether the embedded splash window can come up here (cached).
fn splash_renders_here(tools_dir: &Path) -> bool {
    use std::process::Stdio;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let Some(bin) = materialize_spinner(tools_dir) else { return false };
        let mut cmd = Command::new(&bin);
        cmd.arg("--selftest").stdin(Stdio::null()).stdout(Stdio::null());
        if std::env::var_os("PLANAI_SPINNER_DEBUG").is_some() {
            cmd.stderr(Stdio::inherit());
        } else {
            cmd.stderr(Stdio::null());
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => { log(&format!("spinner: selftest spawn failed: {e}")); return false; }
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let ok = status.success();
                    if ok {
                        log("spinner: selftest passed — GUI splash usable here");
                    } else {
                        log(&format!("spinner: selftest failed ({status}) — falling back (set PLANAI_SPINNER_DEBUG to see why)"));
                    }
                    return ok;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        log("spinner: selftest timed out — falling back");
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => { log(&format!("spinner: selftest wait failed: {e}")); return false; }
            }
        }
    })
}

/// The one place the embedded spinner subprocess is launched. `configure` adds
/// the mode flags + stdin wiring; the shared glue (materialize the binary, silence
/// stdout, route stderr per `PLANAI_SPINNER_DEBUG`, spawn + log) lives here so
/// every caller — splash, level message, future modes — reuses it.
fn spawn_spinner(
    tools_dir: &Path,
    configure: impl FnOnce(&mut Command),
) -> Option<std::process::Child> {
    use std::process::Stdio;
    let bin = materialize_spinner(tools_dir)?;
    let mut cmd = Command::new(&bin);
    configure(&mut cmd);
    cmd.stdout(Stdio::null());
    cmd.stderr(if std::env::var_os("PLANAI_SPINNER_DEBUG").is_some() {
        Stdio::inherit()
    } else {
        Stdio::null()
    });
    match cmd.spawn() {
        Ok(child) => Some(child),
        Err(e) => {
            log(&format!("spinner: spawn {} failed: {e}", bin.display()));
            None
        }
    }
}

/// Spawn the embedded splash window in the chosen mode (progress bar / spinner).
fn spawn_splash_window(opts: SplashOpts, tools_dir: &Path) -> Option<std::process::Child> {
    use std::process::Stdio;
    spawn_spinner(tools_dir, |cmd| {
        cmd.arg("--text").arg(opts.text).stdin(Stdio::piped());
        cmd.arg(if opts.progress {
            "--progress"
        } else {
            "--watch-stdin"
        });
    })
}

/// Show the splash — the one entry point every progress site uses. `tools_dir` is where
/// the embedded spinner binary is materialized (the loader's `<cache>/root/tools`).
pub fn show_splash(opts: SplashOpts, tools_dir: &Path) -> Option<Splash> {
    // Prefer the native spinner window wherever it can actually render — proven
    // once by a selftest (a real window + framebuffer). The system progress
    // dialog is a genuine LAST resort, not a NixOS default: NixOS used to
    // short-circuit straight to it, so the indeterminate splashes (starting /
    // quitting) showed a system *progress bar* even inside the FHS sandbox where
    // the spinner renders fine (is_nixos() stays true there). Let the selftest
    // decide everywhere; on bare NixOS (no FHS / no dynamic linker) it fails fast
    // and we still fall back.
    if splash_renders_here(tools_dir) {
        if let Some(child) = spawn_splash_window(opts, tools_dir) {
            log("splash spinner shown");
            return Some(Splash::Proc(child));
        }
    }
    Some(fallback_splash(opts))
}

/// Show a static level message — `info` / `warning` / `error` with its symbol —
/// as the native spinner window (`--level`), falling back to a desktop
/// notification where the window can't render. Returns a [`Splash`] handle so the
/// caller closes it the same way as a splash (the window watches stdin and also
/// dies when killed). `tools_dir` is the loader's `<cache>/root/tools`.
pub fn show_message(
    level: SplashLevel,
    text: &str,
    title: &str,
    tools_dir: &Path,
) -> Option<Splash> {
    if splash_renders_here(tools_dir) {
        if let Some(child) = spawn_level_window(level, text, title, tools_dir) {
            log(&format!("splash: {} message shown", level.flag()));
            return Some(Splash::Proc(child));
        }
    }
    // No window here — the message still has to reach the user.
    notify(title, text);
    log(&format!(
        "splash: {} message via desktop notification (no window)",
        level.flag()
    ));
    Some(Splash::Notify)
}

/// Spawn the spinner in `--level` message mode (static badge + watched stdin).
fn spawn_level_window(
    level: SplashLevel,
    text: &str,
    title: &str,
    tools_dir: &Path,
) -> Option<std::process::Child> {
    use std::process::Stdio;
    spawn_spinner(tools_dir, |cmd| {
        cmd.arg("--level")
            .arg(level.flag())
            .arg("--text")
            .arg(text)
            .arg("--title")
            .arg(title)
            .arg("--watch-stdin") // stay up until the launcher closes us (or dies)
            .stdin(Stdio::piped());
    })
}

/// The non-GUI splash, tried in order, ALWAYS yielding something.
fn fallback_splash(opts: SplashOpts) -> Splash {
    #[cfg(target_os = "linux")]
    if let Some(child) = spawn_system_progress_dialog(opts) {
        return Splash::Proc(child);
    }
    if let Some(s) = term_splash(opts) {
        return s;
    }
    let text = if opts.text.is_empty() {
        DEFAULT_TEXT.to_string()
    } else {
        opts.text.to_string()
    };
    notify(opts.brand, &text);
    log("splash: no GUI/dialog/tty available — showed a desktop notification");
    Splash::Notify
}

fn term_splash(opts: SplashOpts) -> Option<Splash> {
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        log("splash: terminal progress line (no GUI/dialog available)");
        return Some(Splash::Term(TermBar::new(
            opts.text.to_string(),
            opts.progress,
        )));
    }
    None
}
