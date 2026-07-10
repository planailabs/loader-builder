//! Minimal cross-platform splash window, rendered on the CPU (no GPU/GL/D3D).
//!
//! Two modes:
//!   - default (indeterminate): an animated ring spinner + optional `--text` label,
//!     shown while the launcher mounts the runtime; closed when the launcher kills
//!     it. Does NOT read stdin (so an inherited /dev/null can't close it early)
//!     unless `--watch-stdin` is passed — then the launcher pipes stdin and holds
//!     it open, and EOF (= the launcher died) closes the window. Protocol lines
//!     are ignored in this mode; only EOF matters.
//!   - `--progress` (determinate): a progress bar fed over STDIN, used while a
//!     staged update is applied. Protocol (zenity-compatible), one line each:
//!     `<0..100>`  set percent      `#<text>`  set label      EOF / `100` close
//!
//! Rendering uses winit (window) + softbuffer (a CPU framebuffer blitted via the
//! platform's 2D path: GDI / CoreGraphics / X11-Wayland shm). This deliberately
//! avoids any GPU API: eframe's glow needed desktop OpenGL ≥2.0 and wgpu needed a
//! Direct3D adapter — neither exists on a display-only VM (virtio "DOD" GPU) or
//! many RDP/headless sessions, where the old splash silently failed. A CPU blit
//! works anywhere a window can be shown.
//!
//! There is deliberately NO max-lifetime timer: a mount or update can legitimately
//! take arbitrarily long, and a wall-clock cap would close the splash mid-update
//! (looking crashed/done while work continues). Orphan protection is stdin EOF
//! instead — `--progress` reads stdin natively and `--watch-stdin` covers the
//! indeterminate mode — which fires exactly when the launcher is actually gone.

use std::io::BufRead;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

// Colour scheme (CANVAS / BRAND / TEXT / TRACK), baked at build time from
// loader.toml [spinner] via build.rs (env PLANAI_SPINNER_*); defaults to the plan.ai
// palette when unconfigured. A calm slate surface (not pure black, so light text stays
// legible), the brand accent, and a dim track for the spinner trail / progress groove.
include!(concat!(env!("OUT_DIR"), "/colors.rs"));
const FRAME: Duration = Duration::from_millis(33); // ~30fps; plenty for a splash
const WIN_W: u32 = 320;
const WIN_H: u32 = 180;
/// Vertical centre (as a fraction of window height) of the main graphic — the
/// spinner ring, the progress bar, and the level badge all sit here so the
/// different modes occupy the same spot. The label sits below at 0.70.
const GRAPHIC_CY: f32 = 0.40;

/// Selftest closes after this many painted frames (proof the window renders) or this
/// wall-clock cap, whichever comes first — so the probe never hangs.
const SELFTEST_FRAMES: u32 = 6;
const SELFTEST_MAX: Duration = Duration::from_secs(5);

/// Vendored sans-serif (Roboto-Regular, Apache-2.0) for anti-aliased label text.
const FONT_TTF: &[u8] = include_bytes!("../assets/Roboto-Regular.ttf");

#[derive(Parser)]
#[command(name = "plan-ai-spinner", about = "plan.ai splash spinner")]
struct Args {
    /// Label shown under the spinner / bar.
    #[arg(long, default_value = "")]
    text: String,
    /// Window title.
    #[arg(long, default_value = "plan.ai")]
    title: String,
    /// Determinate progress-bar mode: read 0..100 percentages + `#labels` on stdin.
    #[arg(long)]
    progress: bool,
    /// Indeterminate-mode parent watch: the launcher pipes stdin and holds it open;
    /// close when it hits EOF (= the launcher died). Content is ignored. Only pass
    /// this with an explicitly piped stdin — an inherited /dev/null is instant EOF.
    #[arg(long)]
    watch_stdin: bool,
    /// Self-test: open the window, render a few frames, then exit 0. Used to verify
    /// the splash actually comes up in a given environment (a window + a framebuffer).
    /// Exits non-zero if the window/surface can't be created or never rendered.
    #[arg(long)]
    selftest: bool,
    /// Message mode: show a static notice with a level symbol instead of the
    /// animated spinner — `info` (ℹ), `warning` (⚠), or `error` (✕). The window
    /// stays open until stdin EOF (the launcher closes it), same as the spinner.
    #[arg(long, value_enum)]
    level: Option<Level>,
    /// Preview: cycle through every mode (spinner, progress, info, warning, error),
    /// 5 seconds each, looping, until the window is closed. For eyeballing the look.
    #[arg(long)]
    show_all_modes: bool,
}

/// Severity of a `--level` message — picks the symbol + accent colour.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    /// The glyph drawn inside the badge disc.
    fn glyph(self) -> &'static str {
        match self {
            Level::Info => "i",
            Level::Warning => "!",
            Level::Error => "×",
        }
    }
    /// The badge accent colour (blue / amber / red).
    fn accent(self) -> (u8, u8, u8) {
        match self {
            Level::Info => (66, 135, 245),
            Level::Warning => (240, 170, 40),
            Level::Error => (220, 70, 60),
        }
    }
}

#[derive(Default)]
struct Shared {
    frac: f32,
    label: String,
    closed: bool,
}

struct App {
    progress: bool,
    watch_stdin: bool,
    selftest: bool,
    /// Some(level) → static message badge instead of the animated spinner.
    level: Option<Level>,
    /// Preview mode: cycle every mode 5s each (overrides progress/level per phase).
    show_all_modes: bool,
    title: String,
    shared: Arc<Mutex<Shared>>,
    started: Instant,
    frames: u32,
    window: Option<Rc<Window>>,
    /// Eased progress actually drawn — walks toward the target `frac` each frame so the
    /// bar glides instead of jumping between reported percentages.
    shown_frac: f32,
    // Context must outlive the surface, so keep it alive in the struct.
    _context: Option<softbuffer::Context<Rc<Window>>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    init_error: Option<String>,
    stdin_started: bool,
    proxy: winit::event_loop::EventLoopProxy<()>,
    font: fontdue::Font,
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let shared = Arc::new(Mutex::new(Shared {
        frac: 0.0,
        label: args.text.clone(),
        closed: false,
    }));

    let event_loop = match EventLoop::new() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("plan-ai-spinner: cannot create event loop: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    event_loop.set_control_flow(ControlFlow::wait_duration(FRAME));
    let proxy = event_loop.create_proxy();
    let font = match fontdue::Font::from_bytes(FONT_TTF, fontdue::FontSettings::default()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("plan-ai-spinner: bad embedded font: {e}");
            return std::process::ExitCode::from(2);
        }
    };

    let mut app = App {
        progress: args.progress,
        watch_stdin: args.watch_stdin,
        selftest: args.selftest,
        level: args.level,
        show_all_modes: args.show_all_modes,
        title: args.title.clone(),
        shared,
        started: Instant::now(),
        frames: 0,
        window: None,
        shown_frac: 0.0,
        _context: None,
        surface: None,
        init_error: None,
        stdin_started: false,
        proxy,
        font,
    };

    let run = event_loop.run_app(&mut app);

    if args.selftest {
        if let Some(err) = &app.init_error {
            eprintln!("plan-ai-spinner: selftest FAILED — {err}");
            return std::process::ExitCode::from(2);
        }
        if let Err(e) = run {
            eprintln!("plan-ai-spinner: selftest FAILED — event loop error: {e}");
            return std::process::ExitCode::from(2);
        }
        if app.frames >= 1 {
            println!(
                "plan-ai-spinner: selftest ok ({} frames rendered)",
                app.frames
            );
            return std::process::ExitCode::SUCCESS;
        }
        eprintln!("plan-ai-spinner: selftest FAILED — window opened but never rendered");
        return std::process::ExitCode::from(1);
    }
    if let Err(e) = run {
        eprintln!("plan-ai-spinner: event loop error: {e}");
        return std::process::ExitCode::from(1);
    }
    std::process::ExitCode::SUCCESS
}

impl App {
    /// Should the splash close now? (stdin EOF / `100` / the launcher asked, or the
    /// selftest cap.) Deliberately no wall-clock lifetime: the splash must outlast
    /// arbitrarily long mounts/updates and only ever close on an explicit signal.
    fn should_close(&self) -> bool {
        if self.init_error.is_some() {
            return true;
        }
        if self.selftest {
            return self.frames >= SELFTEST_FRAMES || self.started.elapsed() >= SELFTEST_MAX;
        }
        self.shared.lock().map(|s| s.closed).unwrap_or(true)
    }

    fn render(&mut self) {
        let (Some(window), Some(surface)) = (self.window.as_ref(), self.surface.as_mut()) else {
            return;
        };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return;
        };
        if surface.resize(nw, nh).is_err() {
            return;
        }
        let mut buf = match surface.buffer_mut() {
            Ok(b) => b,
            Err(_) => return,
        };
        let (frac, label) = self
            .shared
            .lock()
            .map(|s| (s.frac, s.label.clone()))
            .unwrap_or((0.0, String::new()));
        // Ease the drawn fraction toward the reported target (~15%/frame), snapping when
        // within half a percent so it settles cleanly. about_to_wait keeps redrawing each
        // ~33ms tick, so the bar animates between steps instead of jumping. ponytail: fixed
        // per-frame factor, not time-corrected — fine at a steady ~30fps splash.
        self.shown_frac += (frac - self.shown_frac) * 0.15;
        if (frac - self.shown_frac).abs() < 0.005 {
            self.shown_frac = frac;
        }
        let scale = (w as f32 / WIN_W as f32).max(1.0); // honour HiDPI physical size

        for px in buf.iter_mut() {
            *px = CANVAS;
        }
        let mut fb = Frame {
            buf: &mut buf,
            w,
            h,
        };
        // In preview mode the active mode + label come from the elapsed phase;
        // otherwise from the flags. One place decides, so the draw arms stay shared.
        let (mode, label) = if self.show_all_modes {
            preview_mode(self.started.elapsed().as_secs_f32())
        } else if let Some(level) = self.level {
            (Mode::Level(level), label)
        } else if self.progress {
            (Mode::Progress(self.shown_frac), label)
        } else {
            (Mode::Spinner, label)
        };
        // Wrap the label up front: message mode needs its height to centre the
        // badge + text as one group; spinner/progress just drop it under the graphic.
        let lbl_px = 15.0 * scale;
        let lbl_line_h = self
            .font
            .horizontal_line_metrics(lbl_px)
            .map(|m| m.new_line_size)
            .unwrap_or(lbl_px * 1.3);
        let lines: Vec<String> = if label.is_empty() {
            Vec::new()
        } else {
            let max_w = w as f32 - 24.0 * scale; // 12px side margins
                                                 // Cap lines to the lower-2/3 of the window so wrapping can't overflow.
            let max_lines = (((h as f32 * 0.66) / lbl_line_h).floor() as usize).max(1);
            wrap_text(&self.font, lbl_px, &label, max_w, max_lines)
        };
        let draw_label = |fb: &mut Frame, font: &fontdue::Font, top: i32| {
            for (i, line) in lines.iter().enumerate() {
                draw_text_centered(
                    fb,
                    font,
                    lbl_px,
                    line,
                    top + (i as f32 * lbl_line_h) as i32,
                    TEXT,
                );
            }
        };
        match mode {
            // The badge sits exactly where the spinner ring does (same GRAPHIC_CY,
            // its own radius accounted for by centring on that point), so switching
            // modes doesn't shift the graphic. The label stays at the same bottom
            // band for EVERY mode, so messages read consistently.
            Mode::Level(level) => draw_symbol(
                &mut fb,
                &self.font,
                scale,
                level,
                (h as f32 * GRAPHIC_CY) as i32,
            ),
            Mode::Progress(f) => draw_progress(&mut fb, &self.font, scale, f),
            Mode::Spinner => draw_spinner(&mut fb, scale, self.started.elapsed().as_secs_f32()),
        }
        draw_label(&mut fb, &self.font, (h as f32 * 0.70) as i32);
        let _ = buf.present();
        self.frames += 1;
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return; // already created (e.g. resume after suspend)
        }
        let attrs = Window::default_attributes()
            .with_title(self.title.clone())
            .with_inner_size(LogicalSize::new(WIN_W, WIN_H))
            .with_resizable(false)
            .with_decorations(false);
        let window = match event_loop.create_window(attrs) {
            Ok(win) => Rc::new(win),
            Err(e) => {
                self.init_error = Some(format!("could not create window: {e}"));
                event_loop.exit();
                return;
            }
        };
        let context = match softbuffer::Context::new(window.clone()) {
            Ok(c) => c,
            Err(e) => {
                self.init_error = Some(format!("could not create softbuffer context: {e}"));
                event_loop.exit();
                return;
            }
        };
        let surface = match softbuffer::Surface::new(&context, window.clone()) {
            Ok(s) => s,
            Err(e) => {
                self.init_error = Some(format!("could not create softbuffer surface: {e}"));
                event_loop.exit();
                return;
            }
        };
        // Stdin is read when the launcher pipes it: `--progress` interprets the
        // zenity protocol, `--watch-stdin` only watches for EOF (parent death).
        // Without either flag the indeterminate splash must NOT read stdin, so an
        // inherited /dev/null EOF can't close it early.
        if (self.progress || self.watch_stdin) && !self.selftest && !self.stdin_started {
            spawn_stdin_reader(self.shared.clone(), self.proxy.clone(), self.progress);
            self.stdin_started = true;
        }
        // Centre on the monitor the window landed on (else the primary one): place its
        // top-left at monitor_origin + (monitor_size - window_size) / 2.
        let monitor = window
            .current_monitor()
            .or_else(|| event_loop.primary_monitor());
        if let Some(mon) = monitor {
            let ms = mon.size();
            let mp = mon.position();
            let ws = window.outer_size();
            let x = mp.x + ((ms.width as i32 - ws.width as i32) / 2).max(0);
            let y = mp.y + ((ms.height as i32 - ws.height as i32) / 2).max(0);
            window.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
        }
        round_corners(&window);
        window.request_redraw();
        self._context = Some(context);
        self.surface = Some(surface);
        self.window = Some(window);
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        // A stdin update arrived — repaint promptly instead of waiting for the tick.
        if let Some(w) = self.window.as_ref() {
            w.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::CloseRequested => event_loop.exit(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.should_close() {
            event_loop.exit();
            return;
        }
        if let Some(w) = self.window.as_ref() {
            w.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::wait_duration(FRAME));
    }
}

/// Read stdin on a background thread until EOF, nudging the event loop to repaint
/// after each line. With `interpret` (progress mode) lines are parsed as the
/// zenity-style protocol; without it (`--watch-stdin`) content is ignored — the
/// thread exists purely to detect EOF. Either way EOF means the launcher closed
/// the pipe (or died), which closes the window.
fn spawn_stdin_reader(
    shared: Arc<Mutex<Shared>>,
    proxy: winit::event_loop::EventLoopProxy<()>,
    interpret: bool,
) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if !interpret {
                continue;
            }
            let line = line.trim();
            if let Ok(mut s) = shared.lock() {
                if let Some(text) = line.strip_prefix('#') {
                    s.label = text.trim().to_string();
                } else if let Ok(pct) = line.parse::<u32>() {
                    s.frac = (pct.min(100) as f32) / 100.0;
                    if pct >= 100 {
                        s.closed = true;
                    }
                }
            }
            let _ = proxy.send_event(());
        }
        // EOF: the launcher closed the pipe → close the window.
        if let Ok(mut s) = shared.lock() {
            s.closed = true;
        }
        let _ = proxy.send_event(());
    });
}

/// Logical corner radius, matching plan-ai-design's `rounded-xl` (0.75rem = 12px).
const CORNER_RADIUS: f64 = 12.0;

/// Best-effort native rounded corners for the undecorated splash window.
/// softbuffer presents opaque XRGB buffers on every backend (no alpha channel),
/// so the rounding must come from the window system, not the framebuffer:
///   - Windows 11: DWM's per-window corner preference (radius is system-chosen;
///     silently a no-op on Windows 10 → square corners there).
///   - macOS: corner-radius + mask on the content view's CALayer; the window is
///     made non-opaque with a clear background so the clipped corners show through.
///   - linux/X11: the X Shape extension clips the bounding region to a rounded
///     rect (hard-edged corner steps — invisible at this radius).
///   - linux/Wayland: no client-side equivalent without an alpha buffer — square.
///
/// Purely cosmetic: every path here is allowed to fail silently.
#[allow(unused_variables)]
fn round_corners(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        #[link(name = "dwmapi")]
        extern "system" {
            fn DwmSetWindowAttribute(
                hwnd: isize,
                attr: u32,
                value: *const core::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
        const DWMWCP_ROUND: i32 = 2;
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(h) = handle.as_raw() else {
            return;
        };
        let pref = DWMWCP_ROUND;
        unsafe {
            DwmSetWindowAttribute(
                h.hwnd.get(),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&pref as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(h) = handle.as_raw() else {
            return;
        };
        let view = h.ns_view.as_ptr() as *mut AnyObject;
        unsafe {
            let _: () = msg_send![view, setWantsLayer: true];
            let layer: *mut AnyObject = msg_send![view, layer];
            let ns_window: *mut AnyObject = msg_send![view, window];
            if layer.is_null() || ns_window.is_null() {
                return;
            }
            // CALayer's cornerRadius is in points (logical px) — no scale factor.
            let _: () = msg_send![layer, setCornerRadius: CORNER_RADIUS];
            let _: () = msg_send![layer, setMasksToBounds: true];
            let _: () = msg_send![ns_window, setOpaque: false];
            let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![ns_window, setBackgroundColor: clear];
            // The drop shadow was cached from the square shape; recompute it.
            let _: () = msg_send![ns_window, invalidateShadow];
        }
    }
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use x11rb::protocol::shape::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::{ClipOrdering, Rectangle};
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let wid = match handle.as_raw() {
            RawWindowHandle::Xlib(h) => h.window as u32,
            RawWindowHandle::Xcb(h) => h.window.get(),
            _ => return, // Wayland
        };
        let size = window.inner_size(); // physical px, like the shape region
        let (w, h) = (size.width, size.height);
        let r = ((CORNER_RADIUS * window.scale_factor()).round() as u32)
            .min(w / 2)
            .min(h / 2);
        if r == 0 || w == 0 || h == 0 {
            return;
        }
        // Horizontal inset of a corner pixel row: how far the quarter-circle arc
        // pulls in from the window edge at this row's centre.
        let inset = |row: u32| -> i32 {
            let fy = r as f64 - (row as f64 + 0.5);
            let rr = r as f64;
            (rr - (rr * rr - fy * fy).max(0.0).sqrt()).ceil() as i32
        };
        // One 1px-tall rect per corner row + one body rect between the corners.
        let mut rects = Vec::with_capacity(2 * r as usize + 1);
        for y in 0..r {
            let i = inset(y);
            let width = (w as i32 - 2 * i).max(0) as u16;
            rects.push(Rectangle {
                x: i as i16,
                y: y as i16,
                width,
                height: 1,
            });
            rects.push(Rectangle {
                x: i as i16,
                y: (h - 1 - y) as i16,
                width,
                height: 1,
            });
        }
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
        let Ok((conn, _)) = x11rb::connect(None) else {
            return;
        };
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::BOUNDING,
            ClipOrdering::UNSORTED,
            wid,
            0,
            0,
            &rects,
        );
        let _ = x11rb::connection::Connection::flush(&conn);
    }
}

// ---------------------------------------------------------------------------
// CPU drawing — a tiny software rasterizer over softbuffer's 0x00RRGGBB buffer.
// ---------------------------------------------------------------------------

struct Frame<'a> {
    buf: &'a mut [u32],
    w: u32,
    h: u32,
}

fn rgb((r, g, b): (u8, u8, u8)) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

/// Linear blend of two colours by `t` in 0..=1 (for the spinner trail fade).
fn lerp(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

impl Frame<'_> {
    #[inline]
    fn put(&mut self, x: i32, y: i32, color: u32) {
        if x >= 0 && y >= 0 && (x as u32) < self.w && (y as u32) < self.h {
            self.buf[(y as u32 * self.w + x as u32) as usize] = color;
        }
    }
    /// Alpha-blend `color` over the existing pixel by coverage `cov` (0..=255). Used for
    /// the anti-aliased font glyphs.
    #[inline]
    fn put_blend(&mut self, x: i32, y: i32, color: (u8, u8, u8), cov: u8) {
        if cov == 0 || x < 0 || y < 0 || (x as u32) >= self.w || (y as u32) >= self.h {
            return;
        }
        let idx = (y as u32 * self.w + x as u32) as usize;
        let dst = self.buf[idx];
        let (dr, dg, db) = ((dst >> 16) as u8, (dst >> 8) as u8, dst as u8);
        let a = cov as f32 / 255.0;
        let mix = |s: u8, d: u8| (s as f32 * a + d as f32 * (1.0 - a)).round() as u8;
        self.buf[idx] = rgb((mix(color.0, dr), mix(color.1, dg), mix(color.2, db)));
    }
    fn fill_rect(&mut self, x: i32, y: i32, rw: i32, rh: i32, color: u32) {
        for dy in 0..rh {
            for dx in 0..rw {
                self.put(x + dx, y + dy, color);
            }
        }
    }
    fn fill_disc(&mut self, cx: i32, cy: i32, r: i32, color: u32) {
        let r2 = r * r;
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r2 {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }
    /// A rounded thick line from (x0,y0) to (x1,y1): step the segment and stamp a
    /// disc of radius `r` at each step (cheap, gives rounded caps).
    fn fill_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: i32, color: u32) {
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt().max(1.0);
        let steps = len.ceil() as i32;
        for s in 0..=steps {
            let t = s as f32 / steps as f32;
            self.fill_disc(
                (x0 + dx * t).round() as i32,
                (y0 + dy * t).round() as i32,
                r,
                color,
            );
        }
    }
}

/// Indeterminate spinner: radial lines (spokes) around a centre, with the leading line
/// at full brand colour and a trail that fades toward the track colour as it rotates.
fn draw_spinner(fb: &mut Frame, scale: f32, t: f32) {
    const SPOKES: usize = 12;
    let cx = fb.w as f32 / 2.0;
    let cy = fb.h as f32 * GRAPHIC_CY;
    let inner = 9.0 * scale;
    let outer = 24.0 * scale;
    let thick = (2.5 * scale).round().max(1.0) as i32;
    let head = (t * 1.1) * SPOKES as f32; // ~1.1 rev/s
    for i in 0..SPOKES {
        let ang = (i as f32 / SPOKES as f32) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let (c, s) = (ang.cos(), ang.sin());
        // Distance (in spoke-steps) behind the rotating head → brightness.
        let d = (head - i as f32).rem_euclid(SPOKES as f32) / SPOKES as f32; // 0 = head … 1 = far trail
        let bright = (1.0 - d).powf(1.5);
        let color = rgb(lerp(TRACK, BRAND, bright));
        fb.fill_line(
            cx + c * inner,
            cy + s * inner,
            cx + c * outer,
            cy + s * outer,
            thick,
            color,
        );
    }
}

/// Which visual the window is drawing this frame. One enum so the render arms are
/// shared between the flag-driven path and the `--show-all-modes` preview.
enum Mode {
    Spinner,
    Progress(f32),
    Level(Level),
}

/// The preview phase for `--show-all-modes`: five modes, 5 s each, looping.
/// Returns the mode to draw and the label to show under it.
fn preview_mode(secs: f32) -> (Mode, String) {
    let phase = ((secs / 5.0) as u32) % 5;
    let within = (secs % 5.0) / 5.0; // 0..1 within the phase — animates the bar
    match phase {
        0 => (Mode::Spinner, "Spinner — preparing…".into()),
        1 => (Mode::Progress(within), "Progress — downloading…".into()),
        2 => (Mode::Level(Level::Info), "Info — heads up".into()),
        3 => (Mode::Level(Level::Warning), "Warning — check this".into()),
        _ => (Mode::Level(Level::Error), "Error — something failed".into()),
    }
}

/// Static level badge centred at `cy`: a filled accent disc with a centred glyph
/// (ℹ/⚠/✕ rendered as `i`/`!`/`×`) — the message-mode counterpart to the spinner.
fn draw_symbol(fb: &mut Frame, font: &fontdue::Font, scale: f32, level: Level, cy: i32) {
    let cx = fb.w as i32 / 2;
    let r = (22.0 * scale).round() as i32;
    fb.fill_disc(cx, cy, r, rgb(level.accent()));
    // White glyph centred on the disc centre by its own rasterized bitmap box (not
    // by font baseline metrics), so `i`/`!`/`×` sit dead-centre regardless of glyph.
    let ch = level.glyph().chars().next().unwrap_or('?');
    draw_glyph_centered(fb, font, 30.0 * scale, ch, cx, cy, (255, 255, 255));
}

/// Draw a single glyph with its rasterized bitmap box centred on `(cx, cy)`.
fn draw_glyph_centered(
    fb: &mut Frame,
    font: &fontdue::Font,
    px: f32,
    ch: char,
    cx: i32,
    cy: i32,
    color: (u8, u8, u8),
) {
    let (m, bitmap) = font.rasterize(ch, px.max(6.0));
    let gx = cx - m.width as i32 / 2;
    let gy = cy - m.height as i32 / 2;
    for j in 0..m.height {
        for i in 0..m.width {
            fb.put_blend(gx + i as i32, gy + j as i32, color, bitmap[j * m.width + i]);
        }
    }
}

/// Determinate progress bar: a track with a BRAND-filled portion + a percentage label.
fn draw_progress(fb: &mut Frame, font: &fontdue::Font, scale: f32, frac: f32) {
    let frac = frac.clamp(0.0, 1.0);
    let bw = (220.0 * scale) as i32;
    let bh = (12.0 * scale) as i32;
    let x = fb.w as i32 / 2 - bw / 2;
    let y = (fb.h as f32 * GRAPHIC_CY) as i32;
    fb.fill_rect(x, y, bw, bh, rgb(TRACK));
    let fill = (bw as f32 * frac) as i32;
    fb.fill_rect(x, y, fill, bh, rgb(BRAND));
    let pct = format!("{}%", (frac * 100.0).round() as i32);
    draw_text_centered(
        fb,
        font,
        16.0 * scale,
        &pct,
        y + bh + (12.0 * scale) as i32,
        TEXT,
    );
}

/// Total horizontal advance of `text` at size `px` — the width the rasterizer
/// will actually use (kerning-free, same as `draw_text_centered`'s layout).
fn text_width(font: &fontdue::Font, px: f32, text: &str) -> f32 {
    text.chars()
        .map(|c| font.metrics(c, px).advance_width)
        .sum()
}

/// Greedy word-wrap of `text` to at most `max_w` px per line at size `px`: words
/// are packed while they fit; a single word wider than the line is hard-broken.
/// Returns at most `max_lines` lines — when the text is longer, the last kept
/// line is ellipsized (`…`) and re-trimmed until it fits.
fn wrap_text(
    font: &fontdue::Font,
    px: f32,
    text: &str,
    max_w: f32,
    max_lines: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text_width(font, px, &candidate) <= max_w {
            cur = candidate;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        // The word alone may still be too wide (a URL, a long path): hard-break it.
        for ch in word.chars() {
            cur.push(ch);
            if text_width(font, px, &cur) > max_w && cur.chars().count() > 1 {
                let overflow = cur.pop().unwrap();
                lines.push(std::mem::take(&mut cur));
                cur.push(overflow);
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if max_lines > 0 && lines.len() > max_lines {
        lines.truncate(max_lines);
        let last = lines.last_mut().expect("max_lines > 0");
        last.push('…');
        while text_width(font, px, last) > max_w && last.chars().count() > 1 {
            last.pop(); // the ellipsis
            last.pop(); // the char before it
            last.push('…');
        }
    }
    lines
}

/// Render anti-aliased text from the embedded sans-serif font, horizontally centred,
/// with its top at `top_y`. `px` is the pixel height; coverage is alpha-blended over
/// whatever's already drawn.
fn draw_text_centered(
    fb: &mut Frame,
    font: &fontdue::Font,
    px: f32,
    text: &str,
    top_y: i32,
    color: (u8, u8, u8),
) {
    let px = px.max(6.0);
    // Total advance for horizontal centring.
    let total_w = text_width(font, px, text);
    let ascent = font
        .horizontal_line_metrics(px)
        .map(|m| m.ascent)
        .unwrap_or(px);
    let baseline = top_y + ascent.round() as i32;
    let mut pen_x = fb.w as f32 / 2.0 - total_w / 2.0;
    for ch in text.chars() {
        let (m, bitmap) = font.rasterize(ch, px);
        let gx = pen_x.round() as i32 + m.xmin;
        let gy = baseline - m.height as i32 - m.ymin;
        for j in 0..m.height {
            for i in 0..m.width {
                fb.put_blend(gx + i as i32, gy + j as i32, color, bitmap[j * m.width + i]);
            }
        }
        pen_x += m.advance_width;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font() -> fontdue::Font {
        fontdue::Font::from_bytes(FONT_TTF, fontdue::FontSettings::default())
            .expect("embedded font")
    }

    #[test]
    fn short_text_stays_one_line() {
        let f = font();
        let lines = wrap_text(&f, 15.0, "Starting…", 300.0, 3);
        assert_eq!(lines, vec!["Starting…".to_string()]);
    }

    #[test]
    fn long_text_wraps_and_every_line_fits() {
        let f = font();
        let text = "Komponenten werden heruntergeladen 3 von 12 — 25,4 MB/s verbleibend";
        let max_w = 296.0; // the label area at scale 1 (320 - 2×12 margins)
        let lines = wrap_text(&f, 15.0, text, max_w, 10);
        assert!(lines.len() > 1, "expected a wrap, got {lines:?}");
        for line in &lines {
            assert!(
                text_width(&f, 15.0, line) <= max_w,
                "line wider than {max_w}px: {line:?}"
            );
        }
        // No words lost or reordered by wrapping.
        let rejoined: Vec<&str> = lines.iter().flat_map(|l| l.split_whitespace()).collect();
        let original: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(rejoined, original);
    }

    #[test]
    fn overlong_word_hard_breaks() {
        let f = font();
        let text = "https://updates.plan.ai/components/runtime-linux-x64-0.1.0.squashfs";
        let max_w = 200.0;
        let lines = wrap_text(&f, 15.0, text, max_w, 10);
        assert!(lines.len() > 1, "expected a hard break, got {lines:?}");
        for line in &lines {
            assert!(
                text_width(&f, 15.0, line) <= max_w,
                "line wider than {max_w}px: {line:?}"
            );
        }
        assert_eq!(lines.concat(), text, "hard break must not lose characters");
    }

    #[test]
    fn truncation_ellipsizes_last_line_within_width() {
        let f = font();
        let text = "ein sehr langer Text der niemals in zwei Zeilen passen wird weil er immer weiter geht und geht";
        let max_w = 200.0;
        let lines = wrap_text(&f, 15.0, text, max_w, 2);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[1].ends_with('…'),
            "last line not ellipsized: {:?}",
            lines[1]
        );
        assert!(
            text_width(&f, 15.0, &lines[1]) <= max_w,
            "ellipsized line still too wide"
        );
    }
}
