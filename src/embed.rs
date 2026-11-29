//! Hooks for an application that hosts Neovide's own window and reserves a strip of it on the right for a view
//! of its own. Plain Neovide registers no embedder, and every hook then returns what Neovide computes itself.
//!
//! An embedder is called on the main thread from inside the window's own event handling, so it must not call
//! back into the window synchronously: it posts an `EmbedEvent` through its `EmbedProxy` instead.
// The binary compiles this module only so that the window code's calls into it resolve in both crate roots; nothing
// in the binary starts `run`, so most of it is unused there.
#![allow(dead_code)]

use std::cell::Cell;
use std::cell::RefCell;
use std::env;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::create_dir_all;
use std::io::Write;
use std::panic::PanicHookInfo;
use std::panic::set_hook;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Result;
use backtrace::Backtrace;
use flexi_logger::Logger;
use log::trace;
use time::OffsetDateTime;
use time::macros::format_description;
use winit::error::EventLoopError;
use winit::event_loop::EventLoopProxy;
use winit::window::WindowId;

use crate::clipboard::Clipboard;
use crate::clipboard::ClipboardHandle;
use crate::cmd_line;
use crate::errors::StartupErrorOutput;
use crate::errors::handle_startup_errors;
use crate::errors::report_startup_error;
use crate::profiling::startup_profiler;
use crate::renderer::RendererSettings;
use crate::renderer::cursor_renderer::CursorSettings;
use crate::renderer::progress_bar::ProgressBarSettings;
use crate::settings::Config;
use crate::settings::Settings;
use crate::settings::load_last_window_settings;
use crate::settings::neovide_std_datapath;
use crate::version::BUILD_VERSION;
use crate::window::Application;
use crate::window::EventPayload;
use crate::window::UserEvent;
use crate::window::WindowSettings;
use crate::window::create_event_loop;
use crate::window::determine_grid_size;
use crate::window::determine_window_size;

const DEFAULT_BACKTRACES_FILE: &str = "neovide_backtraces.log";
const BACKTRACES_FILE_ENV_VAR: &str = "NEOVIDE_BACKTRACES";
const REQUEST_MESSAGE: &str = "This is a bug and we would love for it to be reported to https://github.com/neovide/neovide/issues";

/// Taken across the spawn of nvim and dropped right after it. An embedder whose process makes descriptors that no
/// child may inherit (and cannot make them close-on-exec atomically) sets one, so the spawn waits until no such
/// descriptor is in the making; plain Neovide sets none.
pub type SpawnGuard = fn() -> Box<dyn std::any::Any>;

static SPAWN_GUARD: OnceLock<SpawnGuard> = OnceLock::new();

/// Sets the guard taken across nvim's spawn. Only the first call counts; call it before `run`.
pub fn set_spawn_guard(guard: SpawnGuard) { let _ = SPAWN_GUARD.set(guard); }

/// The embedder's guard for one spawn, if it set one.
pub(crate) fn spawn_guard() -> Option<Box<dyn std::any::Any>> {
    SPAWN_GUARD.get().map(|guard| guard())
}

#[derive(Clone, Debug, Default)]
pub struct EmbedConfig {
    /// Replaces Neovide's data directory (window size, backtraces). `None`: Neovide's own.
    pub data_dir: Option<PathBuf>,
    /// Replaces Neovide's config file; a missing file means Neovide's defaults, never the user's Neovide config.
    pub config_file: Option<PathBuf>,
    /// The command line handed to Neovide's parser instead of the process's own (argv[0] first).
    pub args: Vec<String>,
    /// Join an nvim that is already running, in attach mode, instead of starting one. `None` (the default) starts
    /// the window's own nvim, and a `--server` in `args` keeps upstream's behaviour.
    pub attach: Option<EmbedAttach>,
}

/// An nvim the window did not start and must leave as it found it (`CmdLineSettings::attach_mode`): the window's
/// first request records what Neovide is about to change there (`_G.__neovide_attach`), `ginit.vim` is not run,
/// nothing maps a quit key, a quit closes the window's channel instead of quitting nvim, the Quit chord and the
/// menu's Quit close the window (on macOS; the chord never reaches nvim as a key), Neovide's own clipboard
/// provider stays out, a `:connect` or `:restart` typed there is not followed ([`Embedder::attached_session_left`]),
/// and the window never starts an nvim of its own (`EmbedEvent::RestartEditor`, a new window).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedAttach {
    /// The nvim's `--listen` address: a unix socket that must be held by this process's own uid, checked on the
    /// connected socket before any request.
    pub server: String,
    /// The longest the session may take to be set up (connected, handshaken, configured and attached): an nvim that
    /// is busy or waiting for a key fails the launch instead of holding the window's thread.
    pub setup_within: Duration,
}

/// Why an attached session ended on nvim's own initiative ([`Embedder::attached_session_left`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachedLeft {
    /// `:connect {addr}` typed in the nvim: it moved this window's UI to another server and closed this window's
    /// channel; the nvim keeps running (unless `:connect!` and no other UI). The window does not follow.
    Connect,
    /// `:restart` typed in the nvim: it quit as `:qa` does and started a new server, which listens at `addr` when
    /// nvim named one, with no UI attached. The window does not follow.
    Restart { addr: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbedEvent {
    /// Move the keys: to the editor (`true`) or away from it (`false`).
    PaneFocus { editor: bool },
    /// The reserved strip or the editor's rectangle changed: lay the window out again.
    Layout,
    /// The editor's visibility (`Embedder::editor_shown`) changed: a shown editor draws its current content.
    Visibility,
    /// Start a new nvim in a window whose editor ended and was kept (`Embedder::editor_ended`).
    RestartEditor,
}

/// Physical pixels the editor leaves free on each side of the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insets {
    pub top: u32,
    pub left: u32,
    pub right: u32,
    pub bottom: u32,
}

pub trait Embedder {
    /// Physical pixels to keep free at the window's right edge, for the given inner width.
    fn reserved_right(&self, _inner_width_px: u32, _scale_factor: f64) -> u32 { 0 }
    /// Physical pixels to keep free on each side, for the given inner size: the editor draws in the rectangle left.
    /// The default keeps only `reserved_right`'s strip, so an embedder that reserves a strip need not know about it.
    fn reserved(&self, inner_width_px: u32, _inner_height_px: u32, scale_factor: f64) -> Insets {
        Insets { right: self.reserved_right(inner_width_px, scale_factor), ..Insets::default() }
    }
    /// Whether a pointer at this window position (physical pixels from the top left) is the editor's: `false` where
    /// one of the embedder's own views lies over the editor's rectangle (a float), whose events are not nvim's.
    fn pointer_is_editors(&self, _x_px: f64, _y_px: f64) -> bool { true }
    /// Whether the editor is shown. While it is not (another view covers it), Neovide prepares and draws no frame
    /// for the window, sets no deadline, and keeps nvim's grid as it is; nvim's redraws are still read, so the first
    /// frame after `EmbedEvent::Visibility` is current.
    fn editor_shown(&self) -> bool { true }
    /// nvim ended with no session to replace it: `true` keeps the window, cleared, for the embedder's other views
    /// (it may send `EmbedEvent::RestartEditor` later); `false` closes it as Neovide does. Asked for every such end,
    /// the quit the embedder itself asked for included: it answers `false` then, or the window outlives the quit.
    fn editor_ended(&self) -> bool { false }
    /// Whether the editor holds the keys; while it does not, window focus changes are not passed to nvim.
    fn editor_has_keys(&self) -> bool { true }
    /// The window exists: add views to it.
    fn window_created(&self, _window: &winit::window::Window, _proxy: EmbedProxy) {}
    /// A frame was drawn, in this much render time (not counting the wait for the next drawable).
    fn frame_drawn(&self, _render: Duration) {}
    /// The window's close button was pressed: `false` keeps the window (the embedder asks the user first).
    fn close_requested(&self) -> bool { true }
    /// An attached session (`EmbedConfig::attach`) ended after its nvim announced it moves this UI. Told when the
    /// session ends, before `editor_ended` is asked about that end, once per end; a `:restart` nvim refuses is not
    /// told. The window does not follow the move.
    fn attached_session_left(&self, _left: AttachedLeft) {}
    /// An attached session (`EmbedConfig::attach`) is up: connected, set up and attached as the window's UI. Told once
    /// per launch, before the window exists, with the session's hang-up.
    fn attached_session_up(&self, _session: AttachedSession) {}
    /// The attached session could not be set up: the window shows `message` instead of the nvim, and no session of
    /// this launch comes up.
    fn attached_start_failed(&self, _message: &str) {}
}

/// An attached session's hang-up, for any of the embedder's threads: it shuts the window's side of the connection,
/// whatever nvim is doing (a nvim waiting for a key still sees the client leave), and nvim then takes the window's UI
/// away as it does for any client that leaves. The window hears that its session ended as it hears any end. Cheap to
/// clone; every clone closes the same connection, once.
#[derive(Clone)]
pub struct AttachedSession(crate::bridge::session::HangUp);

impl AttachedSession {
    /// Closes the window's connection to the nvim. Idempotent.
    pub fn hang_up(&self) { self.0.hang_up() }

    /// Whether this side closed the connection ([`AttachedSession::hang_up`]); an end nvim chose itself (`:qa`, a
    /// `:connect`) leaves it `false`.
    pub fn hung_up(&self) -> bool { self.0.hung_up() }
}

#[derive(Clone)]
pub struct EmbedProxy {
    proxy: EventLoopProxy<EventPayload>,
    window: WindowId,
}

impl EmbedProxy {
    pub fn send(&self, event: EmbedEvent) -> bool {
        self.proxy
            .send_event(EventPayload::for_window(UserEvent::Embedder(event), self.window))
            .is_ok()
    }
}

static CONFIG: OnceLock<EmbedConfig> = OnceLock::new();
thread_local! {
    static EMBEDDER: RefCell<Option<Rc<dyn Embedder>>> = const { RefCell::new(None) };
    /// The editor's rectangle from the last layout, in physical pixels from the window's top left: its left, top,
    /// right and bottom edges, `None` while nothing is reserved. One value for the process, not one per window: with
    /// several windows the latest layout computed decides pointer hit-testing in all of them, which is right only
    /// while a single window is hosted.
    static EDITOR_RECT_PX: Cell<Option<(f64, f64, f64, f64)>> = const { Cell::new(None) };
}

fn with_embedder<T>(f: impl FnOnce(&dyn Embedder) -> T) -> Option<T> {
    // Cloned out of the cell so a hook that registers or drops an embedder cannot meet a live borrow.
    let embedder = EMBEDDER.with(|e| e.borrow().clone());
    embedder.map(|e| f(&*e))
}

pub(crate) fn data_dir() -> Option<PathBuf> { CONFIG.get().and_then(|c| c.data_dir.clone()) }

pub(crate) fn config_file() -> Option<PathBuf> { CONFIG.get().and_then(|c| c.config_file.clone()) }

/// The insets the embedder reserves, each side clamped so the editor keeps a non-negative size after Neovide's own
/// padding (`already`). Records the editor's rectangle for pointer hit-testing.
pub(crate) fn reserved(
    inner_width_px: u32,
    inner_height_px: u32,
    already: Insets,
    scale_factor: f64,
) -> Insets {
    let Some(wanted) = with_embedder(|e| e.reserved(inner_width_px, inner_height_px, scale_factor))
    else {
        return Insets::default();
    };
    let got = clamp_insets(wanted, inner_width_px, inner_height_px, already);
    EDITOR_RECT_PX.with(|r| r.set(editor_rect(got, inner_width_px, inner_height_px)));
    got
}

/// `wanted`, each axis cut so that it and Neovide's own padding never take more than the window: the left side
/// first, then the right from what is left, the top first, then the bottom.
fn clamp_insets(
    wanted: Insets,
    inner_width_px: u32,
    inner_height_px: u32,
    already: Insets,
) -> Insets {
    let free_w = inner_width_px.saturating_sub(already.left.saturating_add(already.right));
    let free_h = inner_height_px.saturating_sub(already.top.saturating_add(already.bottom));
    let left = wanted.left.min(free_w);
    let right = wanted.right.min(free_w - left);
    let top = wanted.top.min(free_h);
    let bottom = wanted.bottom.min(free_h - top);
    Insets { top, left, right, bottom }
}

/// The rectangle the insets leave (left, top, right, bottom edges), `None` when nothing is reserved.
fn editor_rect(
    got: Insets,
    inner_width_px: u32,
    inner_height_px: u32,
) -> Option<(f64, f64, f64, f64)> {
    (got != Insets::default()).then(|| {
        (
            f64::from(got.left),
            f64::from(got.top),
            f64::from(inner_width_px - got.right),
            f64::from(inner_height_px - got.bottom),
        )
    })
}

fn outside(rect: Option<(f64, f64, f64, f64)>, x_px: f64, y_px: f64) -> bool {
    rect.is_some_and(|(l, t, r, b)| x_px < l || x_px >= r || y_px < t || y_px >= b)
}

/// Whether a pointer at this window position is not the editor's: outside its rectangle, or over a view the embedder
/// placed above it.
pub(crate) fn pointer_outside_editor(x_px: f64, y_px: f64) -> bool {
    outside(EDITOR_RECT_PX.with(|r| r.get()), x_px, y_px)
        || with_embedder(|e| !e.pointer_is_editors(x_px, y_px)).unwrap_or(false)
}

pub(crate) fn editor_shown() -> bool { with_embedder(|e| e.editor_shown()).unwrap_or(true) }

pub(crate) fn editor_ended() -> bool { with_embedder(|e| e.editor_ended()).unwrap_or(false) }

pub(crate) fn absorb_window_focus() -> bool {
    with_embedder(|e| !e.editor_has_keys()).unwrap_or(false)
}

pub(crate) fn window_created(
    window: &winit::window::Window,
    proxy: EventLoopProxy<EventPayload>,
    id: WindowId,
) {
    with_embedder(|e| e.window_created(window, EmbedProxy { proxy, window: id }));
}

pub(crate) fn frame_drawn(render: Duration) { with_embedder(|e| e.frame_drawn(render)); }

pub(crate) fn close_requested() -> bool { with_embedder(|e| e.close_requested()).unwrap_or(true) }

pub(crate) fn attached_session_left(left: AttachedLeft) {
    with_embedder(|e| e.attached_session_left(left));
}

pub(crate) fn attached_session_up(hang_up: crate::bridge::session::HangUp) {
    with_embedder(|e| e.attached_session_up(AttachedSession(hang_up)));
}

pub(crate) fn attached_start_failed(message: &str) {
    with_embedder(|e| e.attached_start_failed(message));
}

/// Whether this embedding joins an nvim it did not start (`EmbedConfig::attach`), for code that has no settings.
pub(crate) fn attach_configured() -> bool {
    CONFIG.get().is_some_and(|config| config.attach.is_some())
}

/// Whether the window is attached to an nvim it did not start (`EmbedConfig::attach`), as the settings say.
pub(crate) fn attached(settings: &Settings) -> bool {
    let cmdline = settings.get::<cmd_line::CmdLineSettings>();
    cmdline.attach_mode && cmdline.server.is_some()
}

/// What an attached session's leaving is reported as.
pub(crate) fn left_of(transition: &crate::bridge::SessionTransition) -> AttachedLeft {
    match transition {
        crate::bridge::SessionTransition::Restart(details) => AttachedLeft::Restart {
            addr: Some(details.listen_addr.clone()).filter(|addr| !addr.is_empty()),
        },
        crate::bridge::SessionTransition::Connect { .. } => AttachedLeft::Connect,
    }
}

/// The command line's settings for an attached window: the parsed ones with the server and attach mode set, as the
/// live harness sets them for an attached pane. `server` is the given address whatever `args` or `NEOVIDE_SERVER`
/// said; nvim's own arguments, the child environment and the startup-message capture (for an nvim's own start) are
/// not used.
fn attach_settings(
    mut cmdline: cmd_line::CmdLineSettings,
    attach: &EmbedAttach,
) -> cmd_line::CmdLineSettings {
    cmdline.server = Some(attach.server.clone());
    cmdline.attach_mode = true;
    cmdline.server_setup_within = Some(attach.setup_within);
    cmdline.remote_clipboard = false;
    cmdline.child_env = Vec::new();
    cmdline.neovim_args = Vec::new();
    cmdline.startup_message_capture = false;
    #[cfg(unix)]
    {
        cmdline.server_owner = Some(rustix::process::geteuid().as_raw());
    }
    cmdline
}

/// Runs Neovide with the window hosted by the calling application. Returns when the event loop ends.
pub fn run(config: EmbedConfig, embedder: Rc<dyn Embedder>) -> ExitCode {
    let args = config.args.clone();
    let attach = config.attach.clone();
    let _ = CONFIG.set(config);
    EMBEDDER.with(|e| *e.borrow_mut() = Some(embedder));

    install_panic_hook(&None);

    #[cfg(target_os = "windows")]
    {
        crate::window::platform::configure_process_dpi();
    }

    // This variable is set by the AppImage runtime and causes problems for child processes
    #[cfg(target_os = "linux")]
    unsafe {
        env::remove_var("ARGV0")
    };

    let settings = Arc::new(Settings::new());
    let config = Config::init();
    if let Err(err) = preflight(&settings, args) {
        return report_startup_error(err, StartupErrorOutput::Stderr);
    }
    // Before anything reads the settings to start a session: the window's first session is the attached one.
    if let Some(attach) = &attach {
        settings.set(&attach_settings(settings.get::<cmd_line::CmdLineSettings>(), attach));
    }

    init_logger();

    let event_loop = create_event_loop();
    let clipboard = Clipboard::new(&event_loop);
    let clipboard_handle = ClipboardHandle::new(&clipboard);
    let setup_proxy = event_loop.create_proxy();
    if let Err(err) = setup(setup_proxy, settings.clone(), &config) {
        return handle_startup_errors(err, event_loop, settings.clone(), clipboard);
    }

    // Upstream's `main` also sets the window theme to the background color for a transparent frame, on macOS only.
    // That is left out: this module is platform-neutral, so an embedder that wants it sets the theme itself.
    let window_settings = load_last_window_settings().ok();
    let window_size = determine_window_size(window_settings.as_ref(), &settings);
    let grid_size = determine_grid_size(&window_size, window_settings);

    let mut application = Application::new(
        window_size,
        grid_size,
        config.font,
        event_loop.create_proxy(),
        settings.clone(),
        clipboard,
        clipboard_handle,
    );

    let result = application.run(event_loop);
    match result {
        Ok(_) => application.runtime_tracker.exit_code(),
        Err(EventLoopError::ExitFailure(code)) => ExitCode::from(code as u8),
        _ => ExitCode::FAILURE,
    }
}

/// `preflight` of upstream's `main.rs`, without the passthrough to a plain nvim, the handoff to a running Neovide
/// and the disown: an embedding application owns its window and its process.
fn preflight(settings: &Settings, args: Vec<String>) -> Result<()> {
    // will exit if -h or -v
    cmd_line::handle_command_line_arguments(args, settings)?;

    startup_profiler();

    trace!("Neovide version: {}", BUILD_VERSION);

    Ok(())
}

/// `setup` of upstream's `main.rs`: the settings groups, the config file watcher and the panic hook that writes to
/// the configured backtraces path.
fn setup(
    proxy: EventLoopProxy<EventPayload>,
    settings: Arc<Settings>,
    config: &Config,
) -> Result<()> {
    settings.register::<WindowSettings>();
    settings.register::<RendererSettings>();
    settings.register::<CursorSettings>();
    settings.register::<ProgressBarSettings>();

    Config::watch_config_file(config.clone(), proxy.clone());

    install_panic_hook(&config.backtraces_path);

    Ok(())
}

/// The logger of upstream's `init_logger` without its log-to-file branch. A logger the host application already
/// installed stays: failing to start a second one is not a reason to stop.
fn init_logger() {
    let started = Logger::try_with_env_or_str("neovide = error").and_then(|logger| logger.start());
    if let Err(err) = started {
        eprintln!("Could not start the logger: {err}");
    }
}

/// Where a panic's backtrace goes: the embedder's data directory when it set one, else `configured`, else
/// upstream's own choice (`NEOVIDE_BACKTRACES`, then Neovide's data directory).
fn install_panic_hook(configured: &Option<PathBuf>) {
    let path =
        data_dir().map(|dir| dir.join(DEFAULT_BACKTRACES_FILE)).or_else(|| configured.clone());
    set_hook(Box::new(move |panic_info: &PanicHookInfo<'_>| {
        let backtrace = Backtrace::new();

        let stderr_msg = generate_stderr_log_message(panic_info, &backtrace);
        eprintln!("{stderr_msg}");

        log_panic_to_file(panic_info, &backtrace, &path);
    }));
}

// The four functions below repeat the functions of the same name in upstream's `main.rs`, which the library
// cannot reach.

fn generate_stderr_log_message(panic_info: &PanicHookInfo, backtrace: &Backtrace) -> String {
    if cfg!(debug_assertions) {
        let print_backtrace = match env::var("RUST_BACKTRACE") {
            Ok(x) => x == "full" || x == "1",
            Err(_) => false,
        };

        let backtrace_msg = match print_backtrace {
            true => format!("{backtrace:?}"),
            false => {
                "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
                    .to_owned()
            }
        };

        let panic_msg = generate_panic_message(panic_info);

        format!("{panic_msg}\n{REQUEST_MESSAGE}\n{backtrace_msg}")
    } else {
        let panic_msg = generate_panic_message(panic_info);
        format!("{panic_msg}\n{REQUEST_MESSAGE}")
    }
}

fn log_panic_to_file(panic_info: &PanicHookInfo, backtrace: &Backtrace, path: &Option<PathBuf>) {
    let log_msg = generate_panic_log_message(panic_info, backtrace);

    let file_path = match path {
        Some(v) => v,
        None => &match env::var(BACKTRACES_FILE_ENV_VAR) {
            Ok(v) => PathBuf::from(v),
            Err(_) => neovide_std_datapath().join(DEFAULT_BACKTRACES_FILE),
        },
    };

    if let Some(parent) = file_path.parent() {
        create_dir_all(parent).ok();
    }

    let mut file = match OpenOptions::new()
        .append(true)
        .open(file_path)
        .or_else(|_| File::create(file_path))
    {
        Ok(x) => x,
        Err(e) => {
            eprintln!("Could not create backtraces file. ({e})");
            return;
        }
    };

    match file.write_all(log_msg.as_bytes()) {
        Ok(()) => eprintln!("\nBacktrace saved to {file_path:?}!"),
        Err(e) => eprintln!("Failed writing panic to {file_path:?}: {e}"),
    }
}

fn generate_panic_log_message(panic_info: &PanicHookInfo, backtrace: &Backtrace) -> String {
    let system_time: OffsetDateTime = SystemTime::now().into();

    let timestamp = system_time
        .format(format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"))
        .expect("Failed to parse current time");

    let partial_panic_msg = generate_panic_message(panic_info);
    let full_panic_msg = format!("{timestamp} - {partial_panic_msg}");

    format!("{full_panic_msg}\n{backtrace:?}\n")
}

fn generate_panic_message(panic_info: &PanicHookInfo) -> String {
    // As per the documentation for `.location()`(https://doc.rust-lang.org/std/panic/struct.PanicInfo.html#method.location)
    // the call to location cannot currently return `None`, so we unwrap.
    let location_info = panic_info.location().unwrap();
    let file = location_info.file();
    let line = location_info.line();
    let column = location_info.column();

    let raw_payload = panic_info.payload();

    let payload = match raw_payload
        .downcast_ref::<&str>()
        .map(ToOwned::to_owned)
        // Some panic messages are &str, some are String, try both to see which it is
        .or_else(|| raw_payload.downcast_ref().map(String::as_str))
    {
        Some(msg) => msg.to_owned(),
        None => return "Could not parse panic payload to a string. This is a bug.".to_owned(),
    };

    format!(
        "Neovide panicked with the message '{payload}'. (File: {file}; Line: {line}, Column: {column})"
    )
}

#[cfg(test)]
fn register_for_test(embedder: Rc<dyn Embedder>) {
    EMBEDDER.with(|e| *e.borrow_mut() = Some(embedder));
}

#[cfg(test)]
fn unregister_for_test() {
    EMBEDDER.with(|e| *e.borrow_mut() = None);
    EDITOR_RECT_PX.with(|r| r.set(None));
}

#[cfg(test)]
// The command line's parse reads `NEOVIDE_SERVER`, which `cmd_line`'s serial tests set.
#[serial_test::serial]
mod tests {
    use super::Insets;

    const NONE: Insets = Insets { top: 0, left: 0, right: 0, bottom: 0 };
    const TEN: Insets = Insets { top: 10, left: 10, right: 10, bottom: 10 };

    #[test]
    fn with_no_embedder_every_hook_returns_what_neovide_computes() {
        assert_eq!(super::data_dir(), None);
        assert_eq!(super::config_file(), None);
        assert_eq!(super::reserved(2480, 1400, NONE, 2.0), NONE);
        assert!(!super::pointer_outside_editor(2000.0, 10.0));
        assert!(!super::absorb_window_focus());
        assert!(super::close_requested());
        assert!(super::editor_shown());
        assert!(!super::editor_ended());
        // Told to no one: nothing to answer.
        super::attached_session_left(super::AttachedLeft::Connect);
    }

    fn parsed(args: &[&str]) -> crate::cmd_line::CmdLineSettings {
        use clap::Parser;
        crate::cmd_line::CmdLineSettings::try_parse_from(args.iter().copied())
            .expect("the arguments parse")
    }

    /// An attached window reaches only the given server, in attach mode, as the live harness's attached pane does:
    /// whatever the command line said about a server, nvim's arguments or the clipboard.
    #[test]
    fn an_attached_window_reaches_only_the_given_server_in_attach_mode() {
        let attach = super::EmbedAttach {
            server: "/run/user/1000/nvim.sock".to_owned(),
            setup_within: std::time::Duration::from_secs(4),
        };
        let mut given = parsed(&["neovide", "--server", "/elsewhere.sock", "--", "-u", "NONE"]);
        given.child_env = vec![("A".to_owned(), "1".to_owned())];
        let settings = super::attach_settings(given, &attach);
        assert_eq!(settings.server.as_deref(), Some("/run/user/1000/nvim.sock"));
        assert!(settings.attach_mode);
        assert_eq!(settings.server_setup_within, Some(std::time::Duration::from_secs(4)));
        assert!(
            !settings.remote_clipboard,
            "Neovide's clipboard provider stays out of the person's nvim"
        );
        assert!(settings.child_env.is_empty());
        assert!(
            settings.neovim_args.is_empty(),
            "nvim's arguments are for an nvim of the window's own"
        );
        assert!(!settings.startup_message_capture);
        #[cfg(unix)]
        assert_eq!(settings.server_owner, Some(rustix::process::geteuid().as_raw()));
    }

    /// Only an attach makes a window attached: a `--server` on the command line keeps upstream's behaviour.
    #[test]
    fn a_server_on_the_command_line_is_not_an_attach() {
        assert!(super::EmbedConfig::default().attach.is_none());
        let settings = crate::settings::Settings::new();
        settings.set(&parsed(&["neovide", "--server", "/run/user/1000/nvim.sock"]));
        assert!(!super::attached(&settings), "upstream's --server is Neovide's own window");
        let mut attached = parsed(&["neovide"]);
        attached.attach_mode = true;
        settings.set(&attached);
        assert!(!super::attached(&settings), "attach mode with no server reaches nothing");
        attached.server = Some("/run/user/1000/nvim.sock".to_owned());
        settings.set(&attached);
        assert!(super::attached(&settings));
    }

    #[test]
    fn an_attached_session_that_left_says_why() {
        use crate::bridge::RestartDetails;
        use crate::bridge::SessionTransition;
        let restart = |addr: &str| {
            SessionTransition::Restart(RestartDetails {
                listen_addr: addr.to_owned(),
                channel_config: None,
            })
        };
        assert_eq!(
            super::left_of(&restart("/run/user/1000/new.sock")),
            super::AttachedLeft::Restart { addr: Some("/run/user/1000/new.sock".to_owned()) }
        );
        assert_eq!(super::left_of(&restart("")), super::AttachedLeft::Restart { addr: None });
        assert_eq!(
            super::left_of(&SessionTransition::Connect {
                address: "/a".to_owned(),
                previous_address: None
            }),
            super::AttachedLeft::Connect
        );
    }

    /// An embedder that reserves a right strip only, through `reserved_right` (the default `reserved`
    /// turns it into insets).
    struct Wide(u32);
    impl super::Embedder for Wide {
        fn reserved_right(&self, _inner: u32, _scale: f64) -> u32 { self.0 }
        fn editor_has_keys(&self) -> bool { false }
    }

    fn right(px: u32) -> Insets { Insets { right: px, ..NONE } }

    #[test]
    fn the_reserved_strip_never_leaves_the_editor_less_than_nothing() {
        super::register_for_test(std::rc::Rc::new(Wide(5000)));
        // 2480 px wide, 40 px of Neovide's own padding: at most 2440 px can be reserved.
        assert_eq!(super::reserved(2480, 1400, Insets { left: 40, ..NONE }, 2.0), right(2440));
        assert!(super::pointer_outside_editor(2479.0, 10.0));
        assert!(super::absorb_window_focus());
        super::unregister_for_test();
    }

    #[test]
    fn the_pointer_is_in_the_strip_only_right_of_its_left_edge() {
        super::register_for_test(std::rc::Rc::new(Wide(880)));
        // Records the last layout: the strip starts at 1600 px.
        let _ = super::reserved(2480, 1400, NONE, 2.0);
        assert!(!super::pointer_outside_editor(1599.0, 10.0));
        assert!(super::pointer_outside_editor(1600.0, 10.0));
        super::unregister_for_test();
    }

    #[test]
    fn a_window_that_shrank_below_the_strip_keeps_a_valid_layout() {
        super::register_for_test(std::rc::Rc::new(Wide(880)));
        // 800 px wide with 10 px of Neovide's own padding: the strip takes 790 px, never the 880 asked for.
        assert_eq!(super::reserved(800, 600, right(10), 1.0), right(790));
        assert_eq!(super::reserved(0, 0, NONE, 1.0), NONE);
        assert!(!super::pointer_outside_editor(0.0, 0.0));
        super::unregister_for_test();
    }

    /// An embedder that reserves all four sides, with a view over the editor at x 400-599, y 300-399.
    struct Framed(Insets);
    impl super::Embedder for Framed {
        fn reserved(&self, _w: u32, _h: u32, _scale: f64) -> Insets { self.0 }
        fn pointer_is_editors(&self, x: f64, y: f64) -> bool {
            !((400.0..600.0).contains(&x) && (300.0..400.0).contains(&y))
        }
    }

    #[test]
    fn four_sides_leave_a_rectangle_and_the_pointer_is_the_editors_only_inside_it() {
        let insets = Insets { top: 80, left: 240, right: 600, bottom: 120 };
        super::register_for_test(std::rc::Rc::new(Framed(insets)));
        assert_eq!(super::reserved(2400, 1500, NONE, 2.0), insets);
        // The rectangle is x 240..1800, y 80..1380.
        for (x, y, outside) in [
            (240.0, 80.0, false),
            (1799.0, 1379.0, false),
            (239.0, 500.0, true),
            (1800.0, 500.0, true),
            (1000.0, 79.0, true),
            (1000.0, 1380.0, true),
            // The embedder's view over the editor.
            (450.0, 350.0, true),
            (650.0, 350.0, false),
        ] {
            assert_eq!(super::pointer_outside_editor(x, y), outside, "({x}, {y})");
        }
        super::unregister_for_test();
    }

    #[test]
    fn each_axis_is_clamped_left_and_top_first() {
        let wanted = Insets { top: 900, left: 700, right: 700, bottom: 900 };
        // 1000 x 1200 with 10 px of Neovide's own padding on each side: 980 x 1180 to share.
        let got = super::clamp_insets(wanted, 1000, 1200, TEN);
        assert_eq!(got, Insets { top: 900, left: 700, right: 280, bottom: 280 });
        // Zero, and a window smaller than the padding.
        assert_eq!(super::clamp_insets(wanted, 0, 0, NONE), NONE);
        assert_eq!(super::clamp_insets(wanted, 15, 15, TEN), NONE);
        assert_eq!(super::editor_rect(NONE, 100, 100), None);
    }

    /// `run` repeats upstream's startup (`src/main.rs`'s `main`, `preflight` and `setup`) without the handoff, the
    /// disown and the user's own command line. When upstream changes `main.rs`, compare `run` with it, carry over
    /// what applies, and set this hash to the new file's.
    #[test]
    fn run_was_compared_with_this_main_rs() {
        const MAIN_RS_FNV1A64: u64 = 0x3878_6294_d2cd_56a5;
        let source = include_str!("main.rs");
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in source.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(
            hash, MAIN_RS_FNV1A64,
            "src/main.rs changed (hash {hash:#018x}): compare embed::run with it"
        );
    }
}
