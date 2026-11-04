//! A [`crate::demo_harness::DemoHarness`]-shaped harness backed by a **real** `nvim --embed`
//! connection, for an external host (e.g. a GTK4 `GtkGLArea`) to embed frame-by-frame.
//!
//! This exists for the neovibe P2 feasibility phase: P1's [`crate::demo_harness::DemoHarness`]
//! proved a bare [`renderer::Renderer`] can be driven with fabricated content and no winit window;
//! this module proves the same renderer can instead be driven by a *live* Neovim session — still
//! with no winit-owned `Window`, no `window::application::Application`, and no
//! `window::window_wrapper::WinitWindowWrapper` anywhere in the picture — while a headless
//! `winit::event_loop::EventLoop<window::EventPayload>` (never `run_app`, never a `Window`
//! created on it) delivers that session's async redraw traffic to the render thread.
//!
//! It reuses exactly the real plumbing the baseline P2 phase traced and
//! `examples/embedded_nvim_smoke.rs` proved end-to-end:
//! - [`bridge::NeovimRuntime::launch`] to spawn/attach the real `nvim --embed` child (internally
//!   this also spawns and owns the real `editor::Editor`, on its own tokio task, that turns
//!   nvim's redraw notifications into [`renderer::DrawCommand`] batches — this module never
//!   constructs an `Editor` itself, it only ever sees the batches that side already produced,
//!   arriving as `UserEvent::DrawCommandBatch`);
//! - [`winit::platform::pump_events::EventLoopExtPumpEvents::pump_app_events`] to pump that event
//!   loop non-blockingly once per frame (see [`LiveHarness::pump`]) — safe to call from inside a
//!   shared GLib main loop per the sibling `poc/pump_events_spike` finding this phase's task
//!   background cites, as long as nothing on that thread blocks synchronously for long;
//! - a bare [`renderer::Renderer::handle_draw_commands`] to apply each arriving batch — the exact
//!   seam `window::window_wrapper::WinitWindowWrapper`'s own pre-window-creation `RouteCore` path
//!   already uses internally for real sessions, and the one `DemoHarness` already uses for
//!   fabricated content;
//! - [`bridge::send_ui`] + [`bridge::SerialCommand::Keyboard`] to forward keyboard input, and
//!   closing nvim's stdin ([`bridge::NeovimRuntime::hang_up_neovim`]) +
//!   [`crate::bridge::NeovimRuntime::shutdown_timeout`] for shutdown. **This harness never sends
//!   nvim `:qa!`** (neovibe, 2026-09-27, a recorded exception to the fork's surface-only scope):
//!   the baseline's shutdown sent [`bridge::ParallelCommand::Quit`] with `confirm_quit` forced
//!   off, which is `:qa!` -- unsaved buffers discarded AND their swap files deleted, and, arriving
//!   while nvim showed a `:confirm qall` dialog, run nested inside it. On EOF nvim exits keeping
//!   the swap files of modified buffers instead; one that does not (a dialog is up) is the host's
//!   to end by pid, since only the host knows it. [`bridge::NEVER_FORCE_QUIT`] makes the one
//!   `Quit` nvim itself can still trigger here (`<D-q>`, from `lua/init.lua`) ask first.
//!
//! One thing this module does that the baseline's own smoke test deliberately sidestepped: it
//! reproduces `window_wrapper.rs`'s private `flush_startup_messages_if_ready` (see the free
//! function of the same name below) instead of disabling `startup_message_capture` outright, so a
//! real embedding host's actual nvim config (start-screen plugins included) works without extra
//! flags. See that function's own doc for exactly why this is a small, self-contained duplication
//! rather than a change to `window_wrapper.rs` (which stays completely untouched, per this phase's
//! scope discipline — as does everything else in `bridge`/`window::application`). A host whose
//! own config externalises the cmdline, and which therefore loses a screen row to the capture's
//! restore step, can turn the capture off through
//! [`LiveHarnessOptions::startup_message_capture`] — that field's doc has the measurement and the
//! cost.
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::rc::Rc;
use std::rc::Weak;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use skia_safe::Canvas;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoop;
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::window::WindowId;

use crate::bridge::NeovimHandler;
use crate::bridge::NeovimRuntime;
use crate::bridge::OpenMode;
use crate::bridge::ParallelCommand;
use crate::bridge::SerialCommand;
use crate::bridge::SessionTarget;
use crate::bridge::SessionTransition;
use crate::bridge::send_ui;
use crate::bridge::unregister_route_handler;
use crate::clipboard::Clipboard;
use crate::clipboard::ClipboardHandle;
use crate::cmd_line::CmdLineSettings;
use crate::renderer::DrawCommandResult;
use crate::renderer::Renderer;
use crate::renderer::RendererSettings;
use crate::renderer::StartupMessageFlush;
use crate::renderer::cursor_renderer::CursorSettings;
use crate::renderer::progress_bar::ProgressBarSettings;
use crate::renderer::rendered_window::BASE_GRID_ID;
use crate::running_tracker::RunningTracker;
use crate::settings::Config;
use crate::settings::Settings;
use crate::settings::clamped_grid_size;
use crate::units::GridRect;
use crate::units::GridScale;
use crate::units::GridSize;
use crate::units::PixelPos;
use crate::units::PixelRect;
use crate::window::EventPayload;
use crate::window::EventTarget;
use crate::window::RouteId;
use crate::window::UserEvent;
use crate::window::WindowSettings;
use crate::window::create_event_loop;

/// [`LiveHarness::render_frame`]'s internal pump never blocks: it only ever drains whatever is
/// already queued. A host driving this once per paint (e.g. a `GtkGLArea` inside a shared GLib
/// main loop) needs exactly that — nothing on that thread may block synchronously for long.
const NON_BLOCKING: Duration = Duration::ZERO;

/// How long [`LiveHarness::shutdown`] waits for a real `UserEvent::NeovimExited` after closing
/// nvim's stdin, before giving up and tearing down the tokio runtime anyway. See that method's own
/// doc for what "giving up" means in practice.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// The longest a session on a server may take to be set up (connected, handshaken, configured and
/// attached), [`LiveHarnessOptions::server`]'s or any later one's. `with_options` runs on the
/// host's UI thread and holds it that long at most, so an nvim that is busy or waiting for a key
/// fails the launch instead.
pub const ATTACH_SETUP_WITHIN: Duration = Duration::from_secs(4);

/// Configuration for [`LiveHarness::with_options`]. [`LiveHarness::new`] is shorthand for
/// `LiveHarness::with_options(LiveHarnessOptions { os_scale_factor, ..Default::default() })`.
pub struct LiveHarnessOptions {
    /// Forwarded unchanged to [`Renderer::new`] — the host's own display scale factor (`1.0` if
    /// unknown/not applicable), exactly like [`crate::demo_harness::DemoHarness::new`]'s own
    /// parameter of the same name.
    pub os_scale_factor: f64,
    /// Initial `nvim_ui_attach` grid size. `None` defers to Neovide's own default
    /// (`settings::DEFAULT_GRID_SIZE`, 100x50 at the time of writing). Purely a launch-time
    /// value — call [`LiveHarness::resize_grid`] any time afterward to change it. (Earlier,
    /// this doc said no such method existed and whatever was chosen here was the grid size for
    /// the harness's entire lifetime; that was true until the P2 "frozen scroll" bug — a host
    /// resize never reaching nvim's own idea of the grid — made it clear a live resize path was
    /// needed. See `resize_grid`'s own doc for the mechanism and why a host should still pick a
    /// sensible starting value here rather than relying on the default-then-immediately-resize
    /// pattern for every construction.)
    pub grid_size: Option<GridSize<u32>>,
    /// Working directory for the spawned `nvim --embed` child. `None` inherits this process's own
    /// cwd — the same meaning `None` has for [`bridge::NeovimRuntime::launch`]'s own `cwd`
    /// parameter.
    pub cwd: Option<std::path::PathBuf>,
    /// Extra arguments passed straight through to the `nvim` binary itself (after nvim's own
    /// `--`), e.g. `vec!["--clean".to_string()]` for a deterministic session with no user
    /// plugins/config loaded — the same passthrough `examples/embedded_nvim_smoke.rs` used.
    /// Empty by default: a real embedding host gets the person's actual nvim config, startup
    /// messages and all (see this module's own doc on why that is safe to do here).
    pub extra_nvim_args: Vec<String>,
    /// Extra `(name, value)` environment variables set on the spawned `nvim --embed` child
    /// process **only** — never on the host process that constructs this harness. Applied on top
    /// of the environment the child inherits, so a name that already exists in the host's own
    /// environment is replaced (a host prepending to `PATH` must compose the whole value itself).
    ///
    /// This exists because an embedding host may need the embedded nvim to believe something
    /// about its environment that must not be true of the host: neovibe's `shell` sets `TMUX`,
    /// `TMUX_PANE` and a `PATH` carrying a fake `tmux` shim, so `vim-tmux-navigator` running
    /// inside the embedded nvim forwards a `Ctrl-h`/`Ctrl-l` that hit nvim's own window boundary
    /// out to the host as a pane-switch request — while the host process itself, and every other
    /// subprocess it spawns, keep a completely untouched environment.
    ///
    /// Empty by default. Forwarded to [`crate::cmd_line::CmdLineSettings::child_env`]; see that
    /// field's doc for why this is a per-child channel rather than `std::env::set_var`.
    pub child_env: Vec<(String, String)>,
    /// Whether to run Neovide's startup-message capture — the same thing
    /// [`crate::cmd_line::CmdLineSettings::startup_message_capture`] (`--startup-message-capture`
    /// / `--no-startup-message-capture`) controls for the real binary. **`true` by default, so a
    /// host that does not mention this field gets exactly the behaviour this harness has always
    /// had.**
    ///
    /// What the capture does, in order (`bridge::launch` and
    /// `bridge::ui_commands::restore_builtin_message_ui`): read `cmdheight` *before* the
    /// `nvim_ui_attach` that triggers loading the user's config, attach with `ext_messages` on so
    /// that anything printed before the first grid render arrives as a `msg_show` this side can
    /// hold rather than as a screenful behind a hit-enter prompt, then — on the first flush —
    /// turn `ext_messages`/`ext_cmdline` back off, write that pre-attach `cmdheight` back, and
    /// replay the held messages. See <https://github.com/neovide/neovide/issues/3499>.
    ///
    /// Why an embedding host may want it **off**: that last step hands the built-in cmdline row
    /// back unconditionally, and for a config that externalises the cmdline itself (noice.nvim
    /// and friends, through `vim.ui_attach`) nothing ever paints there again. The pre-attach
    /// `cmdheight` is the stock `1` — nvim has not read the user's config at that point — so the
    /// restore writes `1` over the `0` such a config chose, and the bottom row of the host's pane
    /// is dead for the rest of the session. Measured at the nvim protocol level on a 36-row grid:
    /// with the capture on, nvim lays out 34 window rows + 1 global statusline and never uses the
    /// 36th; with it off, 35 window rows + 1 statusline fill the grid exactly.
    ///
    /// What opting out costs, measured rather than assumed (`nvim --embed` attached with the
    /// exact options `bridge` uses, against a config that `error()`s while loading):
    /// `ext_messages` is **not** attached at all — it is set only inside the same
    /// `if capture_startup_messages` that reads the pre-attach `cmdheight` — so nvim keeps its
    /// own message UI, and a startup error is painted onto the built-in message grid
    /// (`msg_set_pos`, which this codebase already renders) instead of being captured and
    /// replayed. Such an error is therefore still shown; what is lost is that it can land in a
    /// scrolled message area the user has to dismiss, which is the ergonomic the capture exists
    /// to avoid. A host whose config externalises messages never sees that prompt anyway, because
    /// its own handler takes the message first.
    pub startup_message_capture: bool,
    /// The oldest nvim this harness accepts, as `(major, minor, patch)`. `None` keeps Neovide's
    /// own requirement (0.12). A host that supports an older nvim sets its floor here; such an
    /// nvim gets everything that does not need 0.12, and the startup-message capture stays off
    /// below 0.12. Forwarded to [`crate::cmd_line::CmdLineSettings::minimum_nvim_version`].
    pub minimum_nvim_version: Option<(u64, u64, u64)>,
    /// An nvim that is already running to attach to, by its `--listen` address, instead of
    /// starting one (attach mode). `None` by default: the harness starts its own `nvim --embed`,
    /// whatever `NEOVIDE_SERVER` the host process has.
    ///
    /// In attach mode the harness starts no process, so `cwd`, `extra_nvim_args` and `child_env`
    /// are ignored. The server's socket must be held by this process's euid, which the kernel
    /// reports for the connected socket and which is checked before any request is sent; a TCP
    /// address has no owner to check and is refused. The session's setup must finish within
    /// [`ATTACH_SETUP_WITHIN`] or the launch fails, and the connection it made is closed. A
    /// shutdown or a hang-up closes this client's side of the socket: nvim drops the UI and keeps
    /// running, and the shutdown returns once the channel has ended.
    ///
    /// The nvim is not this harness's to change for good or to end: the session's first request
    /// records what Neovide is about to put in (`_G.__neovide_attach`, whose `cleanup(chan)` takes
    /// it out again; the host calls it before it hangs up), `ginit.vim` is not run, no quit key is
    /// mapped, and a quit nvim asks of Neovide closes this UI's channel. A `:connect` or `:restart`
    /// typed in the nvim is not followed: the session ends and [`LiveHarness::take_event`] says
    /// why ([`LiveEvent::SessionLeft`]). The same rules hold for a server a followed `:connect`
    /// of the harness's own nvim reached ([`Followed::Connect`]).
    pub server: Option<String>,
    /// Whether a session on a server puts Neovide's own clipboard provider into nvim's
    /// `g:clipboard` (Neovide's default, `true`). A host that provides the clipboard itself, or
    /// that attaches to an nvim whose own provider must stay, sets `false`. It holds for every
    /// session the harness makes, not only the first.
    pub remote_clipboard: bool,
}

impl Default for LiveHarnessOptions {
    fn default() -> Self {
        Self {
            os_scale_factor: 1.0,
            grid_size: None,
            cwd: None,
            extra_nvim_args: Vec::new(),
            child_env: Vec::new(),
            startup_message_capture: true,
            minimum_nvim_version: None,
            server: None,
            remote_clipboard: true,
        }
    }
}

/// What [`session_settings`] needs from [`LiveHarnessOptions`].
struct SessionOptions {
    server: Option<String>,
    extra_nvim_args: Vec<String>,
    child_env: Vec<(String, String)>,
    startup_message_capture: bool,
    minimum_nvim_version: Option<(u64, u64, u64)>,
    remote_clipboard: bool,
}

/// This process's effective uid, the owner a server's socket must have.
fn own_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The `CmdLineSettings` of one harness's sessions. Attach mode starts no process, so the nvim
/// arguments and the child environment are dropped. Every session the harness makes on a server
/// (the attach, and any a transition reaches) is held to this process's own uid and to
/// [`ATTACH_SETUP_WITHIN`], and `remote_clipboard` holds for each of them.
fn session_settings(options: &SessionOptions) -> CmdLineSettings {
    let attach = options.server.is_some();
    // Mirrors the two established patterns already in this codebase rather than inventing a
    // third: `CmdLineSettings::default()` (== `Self::parse_from(iter::empty::<String>())`, used
    // identically by `DemoHarness::new`) when there is nothing to pass through, or the same
    // `argv0, "--", ...` passthrough shape `examples/embedded_nvim_smoke.rs` used when there is.
    // Deliberately does *not* pass `--no-startup-message-capture`: a host that wants it off says
    // so through `LiveHarnessOptions::startup_message_capture` (assigned below).
    let mut cmdline_settings = if attach || options.extra_nvim_args.is_empty() {
        CmdLineSettings::default()
    } else {
        let mut argv = vec!["neovide".to_string(), "--".to_string()];
        argv.extend(options.extra_nvim_args.iter().cloned());
        CmdLineSettings::parse_from(argv)
    };
    // The settings below have no argv spelling (`#[arg(skip)]`), or one this harness does not
    // synthesise, so they are assigned here. This `Settings` instance belongs to this one
    // `LiveHarness`, so nothing here can reach another harness, the host process, or any other
    // subprocess the host spawns. `server` is assigned even when `None`, so a `NEOVIDE_SERVER` in
    // the host's environment never turns a harness into an attach.
    cmdline_settings.server = options.server.clone();
    cmdline_settings.child_env = if attach { Vec::new() } else { options.child_env.clone() };
    cmdline_settings.startup_message_capture = options.startup_message_capture;
    cmdline_settings.minimum_nvim_version = options.minimum_nvim_version;
    cmdline_settings.remote_clipboard = options.remote_clipboard;
    cmdline_settings.server_owner = own_uid();
    cmdline_settings.server_setup_within = Some(ATTACH_SETUP_WITHIN);
    cmdline_settings.attach_mode = attach;
    cmdline_settings
}

/// Why an attached session ended on nvim's own initiative ([`LiveHarnessOptions::server`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Left {
    /// `:connect {addr}` typed in the nvim: it moved this UI to another server and closed this
    /// UI's channel. An attached session does not follow; the nvim keeps running (unless
    /// `:connect!` and no other UI).
    Connect,
    /// `:restart` typed in the nvim: it quit as `:qa` does and started a new server, which listens
    /// at `addr` when nvim named one, with no UI attached. An attached session does not follow.
    Restart { addr: Option<String> },
}

/// Something a harness reports that is not a frame, read with [`LiveHarness::take_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveEvent {
    /// The attached session ended because of a `:connect` or a `:restart`, reported once, after
    /// [`LiveHarness::has_neovim_exited`] turned true.
    SessionLeft(Left),
}

/// A `:restart` or `:connect` the harness followed, read once with [`LiveHarness::take_followed`]
/// after the new session is set up. Only a session of the harness's own nvim is followed (one it
/// started, or one a followed `:restart` started); an attached one reports [`LiveEvent::SessionLeft`]
/// instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Followed {
    /// The nvim quit and started a new server, which the session now shows; it is the harness's own
    /// nvim from then on.
    Restart,
    /// The nvim moved this UI to another server, which the session now shows in attach mode, as an
    /// nvim the harness did not start ([`LiveHarnessOptions::server`]'s rules). `left` is the
    /// address of the nvim it left, which runs on with no UI unless `:connect!` stopped it.
    Connect { left: Option<String> },
}

/// The `:connect` or `:restart` a session's nvim announced. nvim announces a restart before it tries
/// to quit, and an unsaved buffer can refuse that quit, so an announcement only counts once the
/// session has ended; a restart nvim was seen to refuse is dropped, as Neovide's own window does.
/// The newest announcement replaces an older one.
#[derive(Default)]
struct SessionLeaving {
    pending: Option<(u64, SessionTransition)>,
}

impl SessionLeaving {
    fn announced(&mut self, request_id: u64, transition: SessionTransition) {
        self.pending = Some((request_id, transition));
    }

    fn aborted(&mut self, request_id: u64) {
        if matches!(&self.pending, Some((id, SessionTransition::Restart(_))) if *id == request_id) {
            self.pending = None;
        }
    }

    /// The transition the session's end carries out, once. An end this side made by hanging up
    /// carries none: a restart an unsaved buffer refused may still be pending (its abort not seen
    /// yet), and a host that left on its own has nothing of nvim's to follow.
    fn ended(&mut self, hung_up_here: bool) -> Option<SessionTransition> {
        let transition = self.pending.take().map(|(_, transition)| transition);
        if hung_up_here { None } else { transition }
    }
}

/// How long the way back of a failed `:connect` may take, after `spent` on the attempt: the rest of
/// the one bound a follow holds the thread for, or none.
fn way_back_within(spent: Duration) -> Option<Duration> {
    let left = ATTACH_SETUP_WITHIN.saturating_sub(spent);
    (!left.is_zero()).then_some(left)
}

/// What an attached session reports for the transition it ended on.
fn left_of(transition: &SessionTransition) -> Left {
    match transition {
        SessionTransition::Restart(details) => Left::Restart {
            addr: Some(details.listen_addr.clone()).filter(|addr| !addr.is_empty()),
        },
        SessionTransition::Connect { .. } => Left::Connect,
    }
}

/// What a followed transition is reported as.
fn followed_of(transition: &SessionTransition) -> Followed {
    match transition {
        SessionTransition::Restart(_) => Followed::Restart,
        SessionTransition::Connect { previous_address, .. } => {
            Followed::Connect { left: previous_address.clone() }
        }
    }
}

/// What a session's end leads to.
#[derive(Debug, PartialEq)]
enum SessionEnd {
    /// The harness's own nvim moved this UI: the harness follows it, from its own pump.
    Follow(SessionTransition),
    /// The session is over; an attached one says why when nvim moved it.
    Exited(Option<Left>),
}

/// An nvim of the harness's own is followed where it moved this UI; one it is attached to is not
/// (the server it would reach is not one the host chose), and its end reports the move.
fn session_end(attach_mode: bool, transition: Option<SessionTransition>) -> SessionEnd {
    match transition {
        Some(transition) if !attach_mode => SessionEnd::Follow(transition),
        transition => SessionEnd::Exited(transition.as_ref().map(left_of)),
    }
}

/// One harness's per-route state: the whole "turn an arriving `EventPayload` into renderer state"
/// seam, fed by [`RouteDispatcher`], reproduced from what `WinitWindowWrapper`/`Application` do for a
/// real window today (see this module's doc for exactly what is, and isn't, reproduced).
struct RouteEventHandler {
    renderer: Renderer,
    neovim_handler: NeovimHandler,
    /// Set once a [`DrawCommandResult::should_show`] is observed — the same signal real Neovide
    /// uses to decide it's safe to first reveal its window
    /// (`WinitWindowWrapper::handle_draw_commands`'s `UIState::Initing -> FirstFrame`
    /// transition). Monotonic: once true, stays true, mirroring `RouteCore::should_show_observed`.
    is_ready: bool,
    /// Count of `DrawCommandBatch` events applied so far — a cheap "did anything new happen"
    /// signal for a host that wants one without an async round-trip into nvim.
    redraw_batches_seen: u64,
    neovim_exited: bool,
    /// A batch changed the font (`guifont`, `linespace`, ...): the next frame re-records every line,
    /// as Neovide's own window does after `DrawCommandResult::font_changed`.
    font_changed_pending: bool,
    /// The session is attached to a server ([`LiveHarnessOptions::server`], or one a followed
    /// `:connect` reached), whose transitions end it and are reported rather than followed.
    attach_mode: bool,
    leaving: SessionLeaving,
    /// A transition of the harness's own nvim whose old session has ended, waiting for the owning
    /// harness to follow it ([`LiveHarness::follow_if_due`]); never followed from another harness's
    /// pump.
    due: Option<SessionTransition>,
    /// The transition followed last, until [`LiveHarness::take_followed`] reads it.
    followed: Option<Followed>,
    /// The session's hang-up, to tell an end the host chose from one nvim chose.
    hang_up: Option<crate::bridge::session::HangUp>,
    events: VecDeque<LiveEvent>,
}

impl RouteEventHandler {
    /// Applies one event already known to be for this route (see [`RouteDispatcher`]).
    fn handle(&mut self, payload: UserEvent) {
        match payload {
            UserEvent::DrawCommandBatch(batch) => {
                let mut result = self.renderer.handle_draw_commands(batch);
                flush_startup_messages_if_ready(&mut result, &self.neovim_handler);
                self.is_ready |= result.should_show;
                self.font_changed_pending |= result.font_changed;
                self.redraw_batches_seen += 1;
            }
            UserEvent::NeovimExited => {
                let hung_up_here = self.hang_up.as_ref().is_some_and(|h| h.hung_up());
                match session_end(self.attach_mode, self.leaving.ended(hung_up_here)) {
                    SessionEnd::Follow(transition) => self.due = Some(transition),
                    SessionEnd::Exited(left) => {
                        self.neovim_exited = true;
                        if let Some(left) = left {
                            self.events.push_back(LiveEvent::SessionLeft(left));
                        }
                    }
                }
            }
            UserEvent::NeovimTransition { request_id, transition } => {
                self.leaving.announced(request_id, transition);
            }
            UserEvent::NeovimRestartAborted { request_id } => self.leaving.aborted(request_id),
            UserEvent::NeovimLaunchError { message } => {
                // Confirmed (by reading every emitter of this variant) to not currently be
                // reachable via this harness's own construction path: the only place in the
                // codebase that ever sends it is `WinitWindowWrapper::request_window_creation`'s
                // deferred-launch retry logic, which `LiveHarness` never calls — it calls
                // `NeovimRuntime::launch` directly and surfaces that call's own real launch
                // failures (missing/too-old nvim, tokio runtime build failure, ...) synchronously
                // as an `Err` from `LiveHarness::new`/`with_options` instead. Logged (not silently
                // dropped) in case that ever changes rather than exposed as public API for a path
                // that provably never fires today.
                log::warn!("[LiveHarness] unexpected UserEvent::NeovimLaunchError: {message}");
            }
            _ => {}
        }
    }
}

/// The routes registered on a [`SharedEventLoop`], by the `RouteId` their nvim's events carry.
/// Weak, so a harness that is dropped without deregistering cannot be kept alive by the loop.
type RouteTable = RefCell<HashMap<RouteId, Weak<RefCell<RouteEventHandler>>>>;

/// The one headless winit `EventLoop` every [`LiveHarness`] on this thread shares (neovibe).
/// winit allows a single `EventLoop` per process (`EventLoopError::RecreationAttempt` on a second
/// `build`), so a harness that built its own made a second editor, or a fresh one after the first
/// nvim quit, impossible. The loop is built by the first harness and then lives as long as the
/// thread; each harness only adds and removes its route. Every nvim's events already name their
/// route (`EventPayload::for_route`), which is what lets one loop serve them all.
struct SharedEventLoop {
    event_loop: RefCell<EventLoop<EventPayload>>,
    routes: RouteTable,
}

thread_local! {
    /// Never cleared: the loop cannot be rebuilt once dropped, so it stays for the thread's life.
    static SHARED_EVENT_LOOP: RefCell<Option<Rc<SharedEventLoop>>> = const { RefCell::new(None) };
}

impl SharedEventLoop {
    /// This thread's loop, built on first use. winit builds an `EventLoop` only on the main thread
    /// (on Linux unless told otherwise), so in practice that is the thread every harness lives on.
    fn get() -> Rc<SharedEventLoop> {
        SHARED_EVENT_LOOP.with(|cell| {
            cell.borrow_mut()
                .get_or_insert_with(|| {
                    Rc::new(SharedEventLoop {
                        event_loop: RefCell::new(create_event_loop()),
                        routes: RefCell::new(HashMap::new()),
                    })
                })
                .clone()
        })
    }

    /// Drains what is queued, waiting at most `timeout` for more, and hands each event to the
    /// harness whose route it names -- whichever harness asked for the pump. A host with several
    /// harnesses therefore sees every one of them advance on any one's pump, and reads each one's
    /// own counters to learn which changed.
    fn pump(&self, timeout: Duration) {
        let mut dispatcher = RouteDispatcher { routes: &self.routes };
        self.event_loop.borrow_mut().pump_app_events(Some(timeout), &mut dispatcher);
    }

    fn register(&self, route_id: RouteId, state: &Rc<RefCell<RouteEventHandler>>) {
        self.routes.borrow_mut().insert(route_id, Rc::downgrade(state));
    }

    fn deregister(&self, route_id: RouteId) { self.routes.borrow_mut().remove(&route_id); }
}

/// The [`ApplicationHandler`] the shared loop is pumped with: routes each `EventPayload` to the
/// harness registered for its target. A route nobody holds any more (a harness already shut
/// down, whose nvim still had something in flight) is dropped.
struct RouteDispatcher<'a> {
    routes: &'a RouteTable,
}

impl RouteDispatcher<'_> {
    fn route(&self, route_id: RouteId) -> Option<Rc<RefCell<RouteEventHandler>>> {
        self.routes.borrow().get(&route_id).and_then(Weak::upgrade)
    }
}

impl ApplicationHandler<EventPayload> for RouteDispatcher<'_> {
    // Never called: no winit `Window` is ever created on this loop -- an external host owns its
    // own GL surface instead, exactly like `DemoHarness`'s caller does. Required only to satisfy
    // the trait.
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}
    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _event: WindowEvent,
    ) {
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: EventPayload) {
        let EventPayload { payload, target } = event;
        match target {
            EventTarget::Route(route_id) => {
                if let Some(state) = self.route(route_id) {
                    state.borrow_mut().handle(payload);
                }
            }
            EventTarget::All => {
                let states: Vec<_> =
                    self.routes.borrow().values().filter_map(Weak::upgrade).collect();
                for state in states {
                    state.borrow_mut().handle(payload.clone());
                }
            }
            // There are no windows here, and no harness is "the focused one" to winit.
            EventTarget::Window(_) | EventTarget::Focused => {}
        }
    }
}

/// Reproduces `window::window_wrapper`'s private `flush_startup_messages_if_ready` free function
/// (see the top of `src/window/window_wrapper.rs`) rather than silently sidestepping it via
/// `--no-startup-message-capture` the way `examples/embedded_nvim_smoke.rs` did. That baseline
/// report's own judgment call #3 flagged this as a decision the next phase (this one) should make
/// deliberately: a real embedding host presumably wants a person's actual config, including
/// plugins that print startup messages, and without this those messages/the cmdline stay
/// externalized (`ext_messages`) forever with nothing on our side to un-externalize them.
///
/// Every type this touches — [`DrawCommandResult`], [`StartupMessageFlush`], [`ParallelCommand`],
/// [`send_ui`] — is already `pub`, so this is a small, self-contained duplication of already-
/// public-surface logic, not a change to `window_wrapper.rs` itself, which stays untouched.
///
/// Note that this function still runs when a host sets
/// [`LiveHarnessOptions::startup_message_capture`] to `false`, and that is correct rather than an
/// oversight: `editor::Editor::set_ui_ready` arms the flush on the first real grid event whether
/// or not the capture was ever enabled, so `DrawCommand::UIReady` — the same command that carries
/// `should_show`, which is how a host learns it is safe to reveal its surface — always arrives
/// paired with a `StartupMessageFlush::RestoreMessageUi`. With the capture off that flush is a
/// no-op round trip (nothing was externalized to restore, no messages were held to replay, and
/// `restore_builtin_message_ui` writes `cmdheight` back to the value it just read), which is
/// exactly what the real binary does under `--no-startup-message-capture`. Suppressing it here
/// would suppress `should_show` with it.
fn flush_startup_messages_if_ready(result: &mut DrawCommandResult, neovim_handler: &NeovimHandler) {
    let Some(flush) = result.startup_message_flush.take() else {
        return;
    };
    let messages = std::mem::take(&mut result.startup_messages);
    let command = match flush {
        StartupMessageFlush::Replay if messages.is_empty() => None,
        StartupMessageFlush::Replay => Some(ParallelCommand::ReplayStartupMessages { messages }),
        StartupMessageFlush::RestoreMessageUi => {
            Some(ParallelCommand::FlushStartupMessages { messages })
        }
    };
    if let Some(command) = command {
        send_ui(command, neovim_handler);
    }
}

/// Drives a real `nvim --embed` connection into a bare [`Renderer`], for an external host (e.g. a
/// GTK4 `GtkGLArea`) to embed frame-by-frame — the P2 counterpart of
/// [`crate::demo_harness::DemoHarness`]'s fabricated content. See this module's own doc for the
/// full picture of what real plumbing this reuses and what it deliberately does not reproduce
/// (full keyboard/IME translation, `nvim_ui_resize`, window/geometry lifecycle — all later
/// neovibe phases' jobs, not this one's).
///
/// Construct with [`LiveHarness::new`] (or [`LiveHarness::with_options`] for more control), then
/// each frame call [`LiveHarness::render_frame`] (which pumps internally — see its own doc) and
/// forward any input via [`LiveHarness::send_text_input`]. Call [`LiveHarness::resize_grid`]
/// whenever the host's own visible viewport size changes cell-count — see that method's own doc
/// for why this exists and what breaks without it. Call [`LiveHarness::shutdown`]
/// explicitly when the host is done with it (e.g. on window close) and read its return value;
/// dropping without calling it first falls back to the same sequence from `Drop`, but see
/// `shutdown`'s own doc for why that fallback is the less defensible choice.
pub struct LiveHarness {
    shared: Rc<SharedEventLoop>,
    route_id: RouteId,
    state: Rc<RefCell<RouteEventHandler>>,
    neovim_handler: NeovimHandler,
    runtime: NeovimRuntime,
    // `Some` until `shutdown` drops it (while the event loop is still alive — see `shutdown`'s own
    // comment on why that ordering matters for Wayland).
    clipboard: Option<Arc<Mutex<Clipboard>>>,
    shut_down: bool,
    /// The last focus state [`set_focused`](Self::set_focused) passed on, so a host that reports
    /// focus on every event does not re-fire nvim's `FocusGained`/`FocusLost` autocmds each time.
    /// `None` until the first call, so the host's first report always goes through.
    last_focus: Option<bool>,
    /// The `g:neovide_scale_factor` the renderer was last synced to (neovibe). `None` until the
    /// first frame, so whatever `init.lua` set before `ui_attach` is applied on that frame rather
    /// than never. See [`apply_scale_factor_setting`](Self::apply_scale_factor_setting).
    last_user_scale_factor: Option<f32>,
    /// Diagnostics (neovibe): how many times
    /// [`apply_scale_factor_setting`](Self::apply_scale_factor_setting) has actually resynced the
    /// renderer, i.e. how many times [`scale_factor_changed`] returned `true`. Exposed via
    /// [`scale_factor_resyncs`](Self::scale_factor_resyncs) so a test (or a host) can tell "the
    /// change gate fired N times" apart from "the renderer resyncs on every frame regardless" --
    /// the latter is exactly the P11-class idle-cost regression removing the gate in
    /// [`render_frame`](Self::render_frame) would reintroduce.
    scale_factor_resyncs: u64,
    /// Set by [`set_os_scale_factor`](Self::set_os_scale_factor) when it actually changes the
    /// renderer's OS scale, and taken (reset to `false`) by the next
    /// [`render_frame`](Self::render_frame) call, which folds it into that frame's forced-redraw
    /// decision (neovibe, v1 P2). Mirrors [`last_user_scale_factor`]'s role for the *user*-scale
    /// side of the same product (`os_scale_factor * user_scale_factor`,
    /// `Renderer::update_scale_factor`) -- kept as a separate flag rather than reusing
    /// `last_user_scale_factor`'s comparison because the two vary independently and a host may
    /// call `set_os_scale_factor` on a frame where nvim's own `g:neovide_scale_factor` did not
    /// move at all.
    os_scale_redraw_pending: bool,
    /// Diagnostics (neovibe, v1 P2): how many times
    /// [`set_os_scale_factor`](Self::set_os_scale_factor) has actually changed the renderer's OS
    /// scale since construction. Exposed via
    /// [`os_scale_factor_resyncs`](Self::os_scale_factor_resyncs) for the same reason
    /// [`scale_factor_resyncs`] is: a test (or a host) can hold this to "does not move across N
    /// idle frames" to prove the change gate, not just the absence of a crash, is still there.
    os_scale_factor_resyncs: u64,
    /// The same `Settings` nvim's `setting_changed` notifications update, kept so a host can read
    /// a `g:neovide_*` value it acts on itself ([`fullscreen_setting`](Self::fullscreen_setting)).
    settings: Arc<Settings>,
}

/// Whether the renderer needs re-syncing to `g:neovide_scale_factor` (neovibe). Split out of
/// [`LiveHarness::apply_scale_factor_setting`] for the same reason [`focus_changed`] is: the
/// harness itself needs a live nvim to construct, and this is the one decision worth a test.
/// Exact comparison is deliberate -- the value comes from nvim verbatim, so an unchanged
/// variable compares equal bit for bit, and any assignment at all is worth one resync.
fn scale_factor_changed(last: Option<f32>, current: f32) -> bool { last != Some(current) }

/// Whether a focus report is a change worth sending on. Split out of
/// [`LiveHarness::set_focused`] because the harness itself needs a live nvim to construct.
fn focus_changed(last: Option<bool>, now: bool) -> bool { last != Some(now) }

impl LiveHarness {
    /// `LiveHarness::with_options(LiveHarnessOptions { os_scale_factor, ..Default::default() })`
    /// — the common case: a real ambient nvim config, Neovide's own default grid size, this
    /// process's own cwd. See [`LiveHarnessOptions`] for what to override and why.
    pub fn new(os_scale_factor: f64) -> Result<Self> {
        Self::with_options(LiveHarnessOptions { os_scale_factor, ..Default::default() })
    }

    /// Joins this thread's shared headless `winit::event_loop::EventLoop<EventPayload>` (built on
    /// first use via [`crate::window::create_event_loop`] — the exact function the real `neovide`
    /// binary calls — no window ever created on it; see [`SharedEventLoop`]) under a fresh
    /// `RouteId`, a real [`ClipboardHandle`] wired through it, and a real
    /// `nvim --embed` connection via [`bridge::NeovimRuntime::launch`] with `OpenMode::None`
    /// ("launch a blank embedded instance" — the same semantically-minimal choice the baseline
    /// report confirmed), then a bare [`Renderer`] to receive that session's redraw traffic.
    ///
    /// Registers the same `SettingGroup`s [`crate::demo_harness::DemoHarness::new`] and the
    /// baseline's own smoke test register (`Renderer::new`/`NeovimRuntime::launch` both panic via
    /// `Settings::get` on an unregistered/unset type otherwise). `WindowSettings::confirm_quit` is
    /// left at its `true` default (neovibe, 2026-09-27). The baseline forced it to `false` so that
    /// its shutdown's `Quit` ran `:qa!` rather than a `:confirm qa` nothing here answers; the
    /// shutdown sends no `Quit` any more (see [`LiveHarness::shutdown`]), and
    /// [`bridge::NEVER_FORCE_QUIT`], set here, makes any other `Quit` confirm.
    ///
    /// With [`LiveHarnessOptions::server`] set it starts no nvim and attaches to that one instead
    /// (attach mode; that field's doc has what changes).
    pub fn with_options(options: LiveHarnessOptions) -> Result<Self> {
        let LiveHarnessOptions {
            os_scale_factor,
            grid_size,
            cwd,
            extra_nvim_args,
            child_env,
            startup_message_capture,
            minimum_nvim_version,
            server,
            remote_clipboard,
        } = options;
        // Attach mode starts no process, so it has no working directory to give one.
        let cwd = if server.is_some() { None } else { cwd };
        let attach_to = server.clone();

        let shared = SharedEventLoop::get();
        let proxy = shared.event_loop.borrow().create_proxy();

        let settings = Arc::new(Settings::new());
        settings.register::<WindowSettings>();
        settings.register::<RendererSettings>();
        settings.register::<CursorSettings>();
        settings.register::<ProgressBarSettings>();

        settings.set(&WindowSettings { confirm_quit: true, ..Default::default() });
        crate::bridge::NEVER_FORCE_QUIT.store(true, std::sync::atomic::Ordering::Relaxed);

        let cmdline_settings = session_settings(&SessionOptions {
            server,
            extra_nvim_args,
            child_env,
            startup_message_capture,
            minimum_nvim_version,
            remote_clipboard,
        });
        settings.set(&cmdline_settings);

        // Needs the `EventLoop` for the Wayland/X11 display handle even though no window exists —
        // confirmed by the baseline report and `Clipboard::new`'s own signature.
        let clipboard = Clipboard::new(&shared.event_loop.borrow());
        let clipboard_handle = ClipboardHandle::new(&clipboard);

        let mut runtime = NeovimRuntime::new(clipboard_handle)
            .context("failed to build the tokio runtime backing NeovimRuntime")?;

        let route_id = RouteId::next();
        let config = Config::default();
        let running_tracker = RunningTracker::new();

        let neovim_handler = runtime
            .launch(
                route_id,
                proxy,
                grid_size,
                running_tracker,
                settings.clone(),
                &config,
                cwd.as_deref(),
                OpenMode::None,
            )
            .with_context(|| match &attach_to {
                Some(address) => format!("could not attach to the nvim at {address}"),
                None => "NeovimRuntime::launch failed — is `nvim` on $PATH and at least `minimum_nvim_version` (else 0.12)?".to_owned(),
            })?;

        let mut renderer = Renderer::new(os_scale_factor, config, settings.clone());
        renderer.clear_only_content_region = true;

        let state = Rc::new(RefCell::new(RouteEventHandler {
            renderer,
            neovim_handler: neovim_handler.clone(),
            is_ready: false,
            redraw_batches_seen: 0,
            neovim_exited: false,
            font_changed_pending: false,
            attach_mode: attach_to.is_some(),
            leaving: SessionLeaving::default(),
            due: None,
            followed: None,
            hang_up: runtime.hang_up_handle(),
            events: VecDeque::new(),
        }));
        shared.register(route_id, &state);

        Ok(LiveHarness {
            shared,
            route_id,
            state,
            neovim_handler,
            runtime,
            clipboard: Some(clipboard),
            shut_down: false,
            last_focus: None,
            last_user_scale_factor: None,
            scale_factor_resyncs: 0,
            os_scale_redraw_pending: false,
            os_scale_factor_resyncs: 0,
            settings,
        })
    }

    /// Drains whatever `EventPayload`s (redraw batches, `NeovimExited`, ...) are already queued on
    /// the headless event loop, blocking for at most `timeout` waiting for more if none are
    /// immediately available. [`render_frame`](Self::render_frame) already drains the loop
    /// with a zero timeout (never blocks) every time it's called — call this directly yourself
    /// only if the host wants to drain events on a different cadence than it repaints (e.g. an
    /// idle callback that runs more often than paints, for lower input-round-trip latency).
    /// Pumping redundantly is harmless.
    ///
    /// It also follows a `:restart` or `:connect` of this harness's own nvim whose old session has
    /// ended ([`follow_if_due`](Self::follow_if_due)), which may hold the thread for the new
    /// session's setup.
    pub fn pump(&mut self, timeout: Duration) {
        self.shared.pump(timeout);
        self.follow_if_due();
    }

    /// Follows the `:restart` or `:connect` this harness's own nvim made, once its old session has
    /// ended: the session is replaced by one on the server nvim named, as Neovide's own window
    /// does, and [`take_followed`](Self::take_followed) says so. Any harness's pump may apply the
    /// end, since the event loop is shared; only this call, on the harness that owns the session,
    /// sets the new one up, so a host with several harnesses calls it for each after a pump.
    ///
    /// The setup blocks this thread for at most [`ATTACH_SETUP_WITHIN`], the way back of a failed
    /// `:connect` included. A followed `:restart` is the harness's own nvim from then on; a followed
    /// `:connect` reaches a server the harness did not start and is set up in attach mode
    /// ([`LiveHarnessOptions::server`]'s rules: the owner check, the record first, no `ginit.vim`,
    /// `remote_clipboard`, quit as a detach). A
    /// `:connect` whose server does not answer goes back to the nvim it left when that one still
    /// listens, as Neovide's own window does, and reports nothing followed. Any other failure ends
    /// the session as an exit would, with one line on stderr. `true` when a transition was
    /// followed.
    pub fn follow_if_due(&mut self) -> bool {
        let due = self.state.borrow_mut().due.take();
        let Some(transition) = due else {
            return false;
        };
        if self.shut_down {
            self.state.borrow_mut().neovim_exited = true;
            return false;
        }
        let to_server = matches!(transition, SessionTransition::Connect { .. });
        let started = Instant::now();
        let error = match self.replace_session(&transition, to_server, ATTACH_SETUP_WITHIN) {
            Ok(()) => {
                let mut state = self.state.borrow_mut();
                state.renderer.clear();
                state.attach_mode = to_server;
                state.hang_up = self.runtime.hang_up_handle();
                state.followed = Some(followed_of(&transition));
                return true;
            }
            Err(error) => error,
        };
        if let Some(((address, previous), left)) =
            transition.connect_retry_addresses().zip(way_back_within(started.elapsed()))
        {
            let back =
                SessionTransition::Connect { address: previous.to_owned(), previous_address: None };
            if self.replace_session(&back, false, left).is_ok() {
                self.state.borrow_mut().hang_up = self.runtime.hang_up_handle();
                eprintln!(
                    "[LiveHarness] `:connect {address}` failed ({error:#}); the session is back on the nvim at {previous}"
                );
                return false;
            }
        }
        eprintln!(
            "[LiveHarness] could not follow nvim to {} ({error:#}); the session ends",
            transition.address()
        );
        self.state.borrow_mut().neovim_exited = true;
        false
    }

    /// The `:restart` or `:connect` [`follow_if_due`](Self::follow_if_due) followed last, once.
    pub fn take_followed(&self) -> Option<Followed> { self.state.borrow_mut().followed.take() }

    /// Replaces the ended session with one on `transition`'s server, in attach mode or not, its setup
    /// bounded by `within`; the harness's settings say which mode from then on, for the setup and
    /// for a later quit, and a later session's bound is [`ATTACH_SETUP_WITHIN`] again.
    fn replace_session(
        &mut self,
        transition: &SessionTransition,
        attach_mode: bool,
        within: Duration,
    ) -> Result<()> {
        let mut cmdline_settings = self.settings.get::<CmdLineSettings>();
        cmdline_settings.attach_mode = attach_mode;
        cmdline_settings.server_setup_within = Some(within);
        self.settings.set(&cmdline_settings);
        let grid_size = self.state.borrow().renderer.get_grid_size();
        let proxy = self.shared.event_loop.borrow().create_proxy();
        let replaced = self.runtime.replace_session(
            self.route_id,
            proxy,
            self.neovim_handler.clone(),
            grid_size,
            self.settings.clone(),
            SessionTarget::Transition(transition),
            None,
        );
        cmdline_settings.server_setup_within = Some(ATTACH_SETUP_WITHIN);
        self.settings.set(&cmdline_settings);
        replaced
    }

    /// neovibe: the headless event loop's own fd (winit's calloop epoll fd), readable whenever an
    /// `EventPayload` -- a redraw batch, a setting change, nvim's exit -- is waiting. A host that
    /// registers it with its own main loop can call [`pump`](Self::pump) the moment one arrives
    /// instead of on a timer (winit documents this use on `EventLoop`'s `AsFd`). The loop, and so
    /// this fd, is shared by every harness on the thread and outlives each of them: the same
    /// number comes back from every harness, and a pump through any one of them applies every
    /// harness's pending events. A host with several harnesses watches it once and, when it fires,
    /// checks each harness's [`redraw_batches_seen`](Self::redraw_batches_seen) and
    /// [`has_neovim_exited`](Self::has_neovim_exited).
    #[cfg(target_os = "linux")]
    pub fn event_loop_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.shared.event_loop.borrow().as_raw_fd()
    }

    /// Advances animation state and paints one frame into `canvas` — the exact per-frame sequence
    /// `WinitWindowWrapper` runs (`prepare_frame`, `animate_frame`, `prepare_lines`, `draw_frame`)
    /// folded into one call, matching [`crate::demo_harness::DemoHarness::render_frame`]'s own
    /// signature and doc exactly:
    /// - `content_region`, when given, is the pixel rect within `canvas` this harness owns;
    ///   drawing is clipped to it and the root grid is positioned to start at its top-left corner.
    ///   `None` means "own the whole canvas".
    /// - `dt` is the elapsed time in seconds since the previous call.
    ///
    /// Unlike `DemoHarness` (whose grid is a fixed compile-time constant), the fallback grid rect
    /// used when `content_region` is `None` is read from the real, live
    /// [`Renderer::get_grid_size`] — the actual `nvim_ui_attach` grid size in effect, once redraw
    /// traffic has established one.
    ///
    /// Drains the shared loop with a zero timeout first, so any redraw traffic that arrived since
    /// the last call is applied before this frame paints; a `:restart` or `:connect` is followed
    /// only by [`pump`](Self::pump) or [`follow_if_due`](Self::follow_if_due), never while
    /// painting. Returns `true` while ongoing
    /// position/scroll/cursor animation would like another `render_frame` call soon — advisory
    /// only, exactly like `DemoHarness::render_frame`'s own return value.
    pub fn render_frame(
        &mut self,
        canvas: &Canvas,
        content_region: Option<&PixelRect<f32>>,
        dt: f32,
    ) -> bool {
        // Only the queued events: a transition is followed from a pump the host makes, never from
        // inside a paint.
        self.shared.pump(NON_BLOCKING);
        // Non-short-circuit `|` (not `||`): both sides must run every frame regardless of the
        // other's result. `apply_scale_factor_setting`'s own resync counter (P11's idle-cost
        // signal) must keep incrementing on its own terms even on a frame an OS-scale change also
        // forces, and conversely `std::mem::take` must always run to actually clear the pending
        // flag -- short-circuiting either would silently stop counting or leave a stale `true`
        // pending forever once the other side is also `true` on the same frame (neovibe, v1 P2).
        let scale_factor_changed =
            self.apply_scale_factor_setting() | std::mem::take(&mut self.os_scale_redraw_pending);

        let mut state = self.state.borrow_mut();
        let font_changed = std::mem::take(&mut state.font_changed_pending);
        let renderer = &mut state.renderer;
        renderer.prepare_frame();

        let grid_scale = renderer.grid_renderer.grid_scale;
        let grid_rect = content_region.map(|region| *region / grid_scale).unwrap_or_else(|| {
            let grid_size = renderer.get_grid_size();
            GridRect::from_min_max((0.0, 0.0), (grid_size.width as f32, grid_size.height as f32))
        });

        let animating = renderer.animate_frame(&grid_rect, dt);
        // Standalone forces this same `prepare_lines(true)` on the frame `font_changed_last_frame`
        // is set (`window_wrapper.rs`'s `prepare_frame`), and a scale change needs the same force
        // here for the same reason: `prepare_lines(false)` only re-records a line whose picture is
        // already invalid (a fresh `RenderedLine`, moved content, a moved boxchar) — it treats a
        // still-`is_valid` line as nothing to do, and a scale change invalidates none of that, it
        // just changes the cell size the *next* recording would use. Without forcing this, a line
        // keeps its old-size glyph picture until nvim's own async resize round-trip marks it
        // invalid some other way — and if the zoom step leaves the integer grid size unchanged (a
        // plausible, even common, `Ctrl+=` step), no resize is ever sent, and the stale glyphs
        // never get redrawn at all. An OS-scale change (`set_os_scale_factor`, neovibe v1 P2)
        // leaves the integer grid unchanged by construction too -- the logical widget size did not
        // move, only the cell size did -- so it needs exactly the same forced redraw, and
        // `os_scale_redraw_pending` folds into this same flag for that reason, and a font change
        // (the standalone case itself) too.
        renderer.prepare_lines(scale_factor_changed || font_changed);
        // With no region the harness owns the grid's own rectangle from the canvas origin.
        let pixel_region = content_region.copied().unwrap_or(grid_rect * grid_scale);
        renderer.draw_frame(canvas, &pixel_region, dt);
        animating
    }

    /// Forwards `text` toward the real nvim connection as one `nvim.input(...)` call — the exact
    /// mechanism `WinitWindowWrapper`'s keyboard handling uses
    /// ([`bridge::send_ui`] + [`bridge::SerialCommand::Keyboard`]), confirmed end-to-end by the
    /// baseline report and `examples/embedded_nvim_smoke.rs`. Plain UTF-8 text, including nvim's
    /// own `<key>` notation (e.g. `"ihello world<Esc>"` enters insert mode, types text, then
    /// returns to normal mode) — full GTK-keyevent-to-Neovim-keycode translation is a later
    /// neovibe input-system phase's job, not this one's.
    pub fn send_text_input(&mut self, text: &str) {
        send_ui(SerialCommand::Keyboard(text.to_string()), &self.neovim_handler);
    }

    /// Forwards a mouse button press/release toward the real nvim connection as one
    /// `nvim.input_mouse(...)` call — the exact mechanism
    /// `window::mouse_manager::MouseManager::send_nvim_mouse_button` uses
    /// ([`bridge::send_ui`] + [`bridge::SerialCommand::MouseButton`]), just without that struct's
    /// own per-window hit-testing (see below).
    ///
    /// `button` is nvim's own button-text notation — `"left"`/`"right"`/`"middle"`/`"x1"`/`"x2"`
    /// (see `window::mouse_manager::mouse_button_to_button_text` for the mapping this mirrors);
    /// any other string is passed straight through to nvim, which will reject it. `pressed`
    /// selects `"press"` vs `"release"`. `grid_pos` is the (col, row) grid cell the event
    /// happened at, in nvim's own row/col convention — the host is expected to have already
    /// converted its own pixel coordinates via [`grid_scale`](Self::grid_scale) the same way it
    /// already does for [`resize_grid`](Self::resize_grid)'s own grid-size math, then clamped
    /// against [`get_grid_size`](Self::get_grid_size). `modifier_string` is nvim's own
    /// modifier-prefix notation (e.g. `"C-S-"`, or `""` for none) — a caller with no modifier
    /// tracker of its own can pass `""`, exactly like [`send_text_input`](Self::send_text_input)'s
    /// own callers may already do for plain keystrokes.
    ///
    /// Always targets the single base grid ([`BASE_GRID_ID`], nvim's always-present grid 1) —
    /// unlike the reference `MouseManager`, this harness does not track per-window pixel regions
    /// the way a real multi-split Neovide window does
    /// (`window::mouse_manager::MouseManager::get_window_details_under_mouse`), so this method has
    /// no way to route a click to whichever split/floating window it visually landed on. That
    /// matches every host of this harness built so far (a single undivided editor pane, per
    /// `poc/neovide_embed_live`'s own scope) — a later phase that adds split-aware layout tracking
    /// would need to extend this rather than call it as-is.
    pub fn send_mouse_button(
        &mut self,
        button: &str,
        pressed: bool,
        grid_pos: (u32, u32),
        modifier_string: &str,
    ) {
        send_ui(
            SerialCommand::MouseButton {
                button: button.to_string(),
                action: if pressed { "press".to_string() } else { "release".to_string() },
                grid_id: BASE_GRID_ID,
                position: grid_pos,
                modifier_string: modifier_string.to_string(),
            },
            &self.neovim_handler,
        );
    }

    /// Forwards a mouse-moved-while-a-button-is-held event, via [`bridge::SerialCommand::Drag`]
    /// — the same RPC `window::mouse_manager::MouseManager::handle_pointer_motion` sends once
    /// per grid-cell change while `drag_details` is `Some`. Unlike that reference (which tracks
    /// the drag's own previous grid cell internally and only calls `send_ui` when it actually
    /// changed), this method sends unconditionally on every call — callers should dedupe on
    /// `grid_pos` actually changing themselves first, exactly like
    /// [`resize_grid`](Self::resize_grid)'s own doc asks resize callers to dedupe on grid-cell
    /// size. See [`send_mouse_button`](Self::send_mouse_button) for what `button`/`grid_pos`/
    /// `modifier_string` mean and the single-base-grid caveat.
    pub fn send_mouse_drag(&mut self, button: &str, grid_pos: (u32, u32), modifier_string: &str) {
        send_ui(
            SerialCommand::Drag {
                button: button.to_string(),
                grid_id: BASE_GRID_ID,
                position: grid_pos,
                modifier_string: modifier_string.to_string(),
            },
            &self.neovim_handler,
        );
    }

    /// Forwards one wheel-scroll "line crossed" event, via [`bridge::SerialCommand::Scroll`] —
    /// the same RPC `window::mouse_manager::MouseManager::handle_line_scroll` sends, once per
    /// call. `direction` is nvim's own scroll-direction notation — `"up"`/`"down"`/`"left"`/
    /// `"right"`. A caller with a fractional/pixel-based scroll delta (a touchpad, or a high-
    /// resolution wheel) should accumulate it and call this once per whole grid-line crossed,
    /// exactly like `handle_line_scroll`/`handle_pixel_scroll` do (accumulate a running total,
    /// compare `floor()` before and after, call this once per integer step crossed) — this
    /// method itself does no accumulation. See [`send_mouse_button`](Self::send_mouse_button) for
    /// what `grid_pos`/`modifier_string` mean and the single-base-grid caveat.
    pub fn send_mouse_scroll(
        &mut self,
        direction: &str,
        grid_pos: (u32, u32),
        modifier_string: &str,
    ) {
        send_ui(
            SerialCommand::scroll(
                direction,
                BASE_GRID_ID,
                grid_pos,
                1,
                modifier_string.to_string(),
            ),
            &self.neovim_handler,
        );
    }

    /// The renderer's current font-derived grid scale (pixels per grid cell) — mirrors what
    /// [`render_frame`](Self::render_frame) already reads internally
    /// (`renderer.grid_renderer.grid_scale`) and what
    /// `WinitWindowWrapper::update_grid_size_from_window` reads for a real OS window. A host
    /// needs this to convert a pixel-sized viewport into the (cols, rows) to pass to
    /// [`resize_grid`](Self::resize_grid) — e.g. `pixel_size / harness.grid_scale()` (see
    /// `units::GridScale`'s `Div` impl) gives a `GridSize<f32>` to floor and clamp.
    pub fn grid_scale(&self) -> GridScale { self.state.borrow().renderer.grid_renderer.grid_scale }

    /// The top-left corner of the cursor's current *destination* cell, in the same pixel space the
    /// `content_region` handed to [`render_frame`](Self::render_frame) is expressed in — i.e. the
    /// canvas's own device-pixel space, already including the `content_region.min` offset, so a
    /// host can use it directly against its own surface geometry without re-adding that origin.
    ///
    /// Reads [`Renderer::get_cursor_destination`] (`CursorRenderer::destination`), which
    /// [`render_frame`](Self::render_frame) itself refreshes every frame via
    /// `Renderer::animate_frame` → `CursorRenderer::update_cursor_destination`. That value is
    /// computed as `(cursor_grid_position + window.grid_current_position) * grid_scale`, and
    /// `grid_current_position` is in turn derived from the `grid_rect` (`content_region /
    /// grid_scale`) `render_frame` passes down — which is exactly why the returned position is
    /// already content-region-relative rather than grid-origin-relative.
    ///
    /// Note this is the *destination* (where the cursor is settling), not the smoothed, mid-flight
    /// animated position — deliberately, since the one consumer this exists for is an embedding
    /// host telling the platform input method where to place its candidate window
    /// (`gtk_im_context_set_cursor_location`), which wants the settled cell, not a position that
    /// moves under the popup for the length of a cursor animation. Pair it with
    /// [`grid_scale`](Self::grid_scale) to get the cell's size.
    ///
    /// Added for neovibe's P4 (IME candidate-window placement); a thin read-only geometry getter,
    /// deliberately within the fork's own surface/geometry divergence budget.
    pub fn cursor_pixel_position(&self) -> PixelPos<f32> {
        self.state.borrow().renderer.get_cursor_destination()
    }

    /// The live grid size currently in effect, as last established by redraw traffic — the same
    /// value [`render_frame`](Self::render_frame) falls back to when its own `content_region`
    /// argument is `None`.
    pub fn get_grid_size(&self) -> GridSize<u32> { self.state.borrow().renderer.get_grid_size() }

    /// Asks nvim to resize its own UI grid to `grid_size` (clamped via
    /// [`crate::settings::clamped_grid_size`], the same clamp
    /// `WinitWindowWrapper::update_window_size_from_grid`/`update_grid_size_from_window` apply to
    /// their own grid sizes) — callable any time after construction, unlike
    /// [`LiveHarnessOptions::grid_size`], which only ever set nvim's size once at
    /// `nvim_ui_attach` time.
    ///
    /// This is the fix for the neovibe P2 "frozen scroll" bug: before this method existed,
    /// nothing in this module ever revised nvim's own idea of the grid size after launch, so a
    /// host's `content_region` could permanently diverge from what nvim thought the window's
    /// row/col count was — including across every subsequent host-side resize, since neither
    /// `render_frame` nor anything else in this file ever called into nvim's grid on a resize.
    /// Per Neovim's own UI protocol, a cursor motion whose target line stays within nvim's
    /// (stale, host-visible-size-agnostic) row count is legitimately not a scroll at all, so
    /// Neovim correctly never emits `grid_scroll`/`win_viewport` redraw traffic for it — while
    /// cursor-position and gutter redraws (driven independently of whether a scroll occurred)
    /// keep updating on every cursor move regardless. That combination is exactly the reported
    /// symptom: the line-number gutter tracks the cursor correctly while the buffer text itself
    /// stays visually frozen on whatever screenful was showing when the fixed grid size was
    /// established. Calling this method whenever the host's real viewport's cell-count changes —
    /// including once right after construction, since [`LiveHarnessOptions::grid_size`]'s launch
    /// value may not match the host's actual initial content region either — keeps nvim's own
    /// grid state honest, which is what lets it decide correctly (and start emitting real
    /// `grid_scroll` traffic) once a motion actually needs to move the viewport.
    ///
    /// Uses the exact same RPC `WinitWindowWrapper::update_grid_size_from_window` uses
    /// (`ParallelCommand::Resize` → `nvim.ui_try_resize`), just without that struct's own
    /// per-route `last_synced_grid_size` bookkeeping: this method sends the RPC unconditionally
    /// on every call, so a caller that resizes on every pixel-level event (e.g. a live window
    /// drag) should dedupe on the resulting *grid-cell* size itself first — comparing against
    /// [`get_grid_size`](Self::get_grid_size) or a value cached from a previous call — to avoid
    /// spamming nvim with redundant resize RPCs mid-drag, exactly like
    /// `poc/neovide_embed_live`'s own resize handler does.
    pub fn resize_grid(&mut self, grid_size: GridSize<u32>) {
        let grid_size = clamped_grid_size(&grid_size);
        send_ui(
            ParallelCommand::Resize {
                width: grid_size.width.into(),
                height: grid_size.height.into(),
            },
            &self.neovim_handler,
        );
    }

    /// Tells Neovide that the host's keyboard focus moved onto (`true`) or off (`false`) this
    /// surface. It is the embedded equivalent of the winit `WindowEvent::Focused` a real Neovide
    /// window gets, and it reaches both halves that a real window's focus change reaches:
    ///
    /// - the renderer, whose cursor renderer draws a `Block` cursor as a hollow outline while
    ///   unfocused (`cursor_renderer::CursorRenderer::draw`, `unfocused_outline_width`), or no
    ///   cursor at all, of any shape, when that width is `<= 0`. This is the reason it exists
    ///   (neovibe): the host shows which pane has the keys through the cursor itself rather than
    ///   by drawing a frame around the pane; neovibe sets the width to 0 by default.
    /// - nvim, over `nvim_ui_set_focus` (`ParallelCommand::FocusGained`/`FocusLost`, exactly as
    ///   `WinitWindowWrapper::handle_focus_gained`/`handle_focus_lost` send them), which fires
    ///   nvim's own `FocusGained`/`FocusLost` autocmds.
    ///
    /// Without a call the renderer keeps its constructed default (focused) and nvim hears
    /// nothing, which is how every embedding behaved before this existed. Repeated reports of the
    /// same state are dropped here, so a host may call this on every focus event it sees. The
    /// cursor change shows on the next frame; the host still owns deciding when to draw one.
    pub fn set_focused(&mut self, focused: bool) {
        if !focus_changed(self.last_focus, focused) {
            return;
        }
        self.last_focus = Some(focused);
        self.state.borrow_mut().renderer.handle_event(&WindowEvent::Focused(focused));
        let command =
            if focused { ParallelCommand::FocusGained } else { ParallelCommand::FocusLost };
        send_ui(command, &self.neovim_handler);
    }

    /// `g:neovide_fullscreen` as this session's settings last received it (neovibe). This harness
    /// has no window, so nothing here acts on it: the host owns the real window and reads this to
    /// follow the variable. It changes when nvim assigns the variable (a `:let`, a mapping, an
    /// `init.lua` line) and Neovide's watcher reports it, and it starts at a value `init.lua` set
    /// before `ui_attach` if there was one. Cheap: one clone of a small settings struct.
    pub fn fullscreen_setting(&self) -> bool { self.settings.get::<WindowSettings>().fullscreen }

    /// Sets `g:neovide_fullscreen` in nvim (neovibe). For a host whose window changed fullscreen
    /// state for a reason nvim did not see -- its own key, the compositor -- so the variable keeps
    /// matching the window. Asynchronous: [`fullscreen_setting`](Self::fullscreen_setting) follows
    /// once nvim's watcher reports the assignment back, like any other `:let`.
    pub fn set_fullscreen_setting(&self, fullscreen: bool) {
        send_ui(
            ParallelCommand::SetGlobalVariable {
                name: "neovide_fullscreen".to_string(),
                value: fullscreen.into(),
            },
            &self.neovim_handler,
        );
    }

    /// `g:neovide_scale_factor` as this session's settings last received it (neovibe) -- Neovide's
    /// own zoom. Unlike [`fullscreen_setting`](Self::fullscreen_setting) this one is not merely
    /// reported: [`render_frame`](Self::render_frame) applies it to the renderer itself (see
    /// [`apply_scale_factor_setting`](Self::apply_scale_factor_setting)). A host reads it to scale
    /// anything of its own alongside the editor.
    pub fn scale_factor_setting(&self) -> f32 { self.settings.get::<WindowSettings>().scale_factor }

    /// Sets `g:neovide_scale_factor` in nvim (neovibe), for a host that zooms from a key nvim never
    /// sees. Asynchronous, like [`set_fullscreen_setting`](Self::set_fullscreen_setting): the
    /// renderer follows once nvim's watcher reports the assignment back, so a `:let` typed by hand
    /// and this call take exactly the same path.
    pub fn set_scale_factor_setting(&self, scale_factor: f32) {
        send_ui(
            ParallelCommand::SetGlobalVariable {
                name: "neovide_scale_factor".to_string(),
                value: (scale_factor as f64).into(),
            },
            &self.neovim_handler,
        );
    }

    /// Re-syncs the renderer to `g:neovide_scale_factor` when it changed (neovibe). Returns
    /// whether it did, so [`render_frame`](Self::render_frame) can force the redraw a scale change
    /// needs (see that call site's own comment for why).
    ///
    /// Standalone Neovide does this from `window_wrapper.rs` -- once at window creation
    /// (`sync_scale_factor`) and live from its settings-change handling
    /// (`handle_user_scale_factor_change`). An embedding never goes through that file, so before
    /// this the variable was stored and never applied: **assigning it inside an embedded session
    /// changed nothing on screen at all.** Calling it here, per frame, is cheap -- one clone of a
    /// small settings struct and a float comparison -- and the host's own per-tick grid re-derive
    /// (which reads [`grid_scale`](Self::grid_scale) live) picks the new cell size up on the next
    /// tick and resizes nvim's grid to match, so nothing else needs to know a zoom happened.
    ///
    /// `os_scale_factor` is left exactly as the host set it; `sync_scale_factor` multiplies the two,
    /// so HiDPI is preserved.
    fn apply_scale_factor_setting(&mut self) -> bool {
        let current = self.scale_factor_setting();
        if !scale_factor_changed(self.last_user_scale_factor, current) {
            return false;
        }
        self.last_user_scale_factor = Some(current);
        self.state.borrow_mut().renderer.sync_scale_factor();
        self.scale_factor_resyncs += 1;
        true
    }

    /// Diagnostics (neovibe): how many times [`apply_scale_factor_setting`] has actually resynced
    /// the renderer since construction -- not how many frames have been rendered, and not how many
    /// times `g:neovide_scale_factor` has been read. A test can hold this to "does not move across
    /// N idle frames" to prove the change gate, not just its absence of a crash, is still there.
    pub fn scale_factor_resyncs(&self) -> u64 { self.scale_factor_resyncs }

    /// The OS/display scale the renderer rasterizes at (neovibe, v1 P2) -- as last set by
    /// [`set_os_scale_factor`](Self::set_os_scale_factor), or the value passed to
    /// [`with_options`](Self::with_options)/[`new`](Self::new) if it never has been. Distinct from
    /// [`scale_factor_setting`](Self::scale_factor_setting), which is nvim's own
    /// `g:neovide_scale_factor` (the *user* zoom); the renderer's actual cell size is their
    /// product (`renderer::Renderer`'s private `update_scale_factor`).
    pub fn os_scale_factor(&self) -> f64 { self.state.borrow().renderer.os_scale_factor }

    /// Re-rasterizes at a new OS/display scale (neovibe, v1 P2): the counterpart to
    /// [`apply_scale_factor_setting`](Self::apply_scale_factor_setting) for the *other* half of
    /// the scale-factor product. Standalone Neovide reaches the equivalent renderer call
    /// (`Renderer::handle_os_scale_factor_change`) from `window_wrapper.rs`'s
    /// `handle_scale_factor_update`, itself driven by winit's own `ScaleFactorChanged` event -- a
    /// path an embedding never runs, because there is no winit-owned `Window` here for that event
    /// to arrive on. Before this method existed, `os_scale_factor` was read exactly once, at
    /// construction (`with_options` -> `Renderer::new`), and had **no way to change afterward**:
    /// `state` is private, so a host that later observed a different OS scale (a window dragged
    /// onto another monitor, GTK's `notify::scale-factor`) had no call to make the renderer follow
    /// it. This is exactly that call. As with `apply_scale_factor_setting`, the host owns
    /// re-deriving nvim's own grid size afterward -- this only moves the renderer's idea of the
    /// cell size, and deliberately leaves the *integer* grid exactly as it was (see
    /// [`render_frame`](Self::render_frame)'s own comment on why that same-size case still needs
    /// a forced redraw).
    ///
    /// Returns `true` only when the value actually changed and was applied (compared by bits,
    /// exactly like [`scale_factor_changed`]): a non-finite or non-positive value (`NaN`, `0.0`,
    /// or a negative) is rejected outright with no effect at all, and reassigning the value
    /// already in force is a no-op -- both by construction, so a host's own
    /// `notify::scale-factor` handler can call this unconditionally on every signal with no
    /// idle-cost concern of its own (P11). A `true` return leaves a pending flag set for the
    /// *next* [`render_frame`](Self::render_frame) call rather than forcing the redraw here --
    /// see that call site's own comment for why the two must land on the same frame the
    /// framebuffer itself changes, never before it.
    pub fn set_os_scale_factor(&mut self, os_scale_factor: f64) -> bool {
        if !os_scale_factor.is_finite() || os_scale_factor <= 0.0 {
            return false;
        }
        let mut state = self.state.borrow_mut();
        if os_scale_factor.to_bits() == state.renderer.os_scale_factor.to_bits() {
            return false;
        }
        state.renderer.handle_os_scale_factor_change(os_scale_factor);
        drop(state);
        self.os_scale_redraw_pending = true;
        self.os_scale_factor_resyncs += 1;
        true
    }

    /// Diagnostics (neovibe, v1 P2): how many times
    /// [`set_os_scale_factor`](Self::set_os_scale_factor) has actually changed the renderer's OS
    /// scale since construction -- the same shape as [`scale_factor_resyncs`] for the user-scale
    /// side, and for the same reason: a test (or a host) can hold this to "does not move across N
    /// idle frames" to prove the change gate, not just the absence of a crash, is still there.
    pub fn os_scale_factor_resyncs(&self) -> u64 { self.os_scale_factor_resyncs }

    /// A clone of the underlying [`NeovimHandler`] — the same escape hatch real Neovide's own
    /// `window::window_wrapper::RouteWindow` exposes as a `pub` field, for anything beyond plain
    /// text input this harness's own API doesn't cover (arbitrary `nvim_command`/buffer
    /// introspection/etc., via `handler.clone_current_neovim()`). Cheap to clone (`Arc`-backed).
    pub fn neovim_handler(&self) -> NeovimHandler { self.neovim_handler.clone() }

    /// Whether nvim's UI has produced enough real content that real Neovide would consider it
    /// safe to first reveal its window ([`DrawCommandResult::should_show`] — the same flag
    /// `WinitWindowWrapper::handle_draw_commands` uses for its own `UIState::Initing ->
    /// FirstFrame` transition). Monotonic: never goes back to `false`.
    pub fn is_ready(&self) -> bool { self.state.borrow().is_ready }

    /// Count of `DrawCommandBatch` events applied so far — increases whenever new redraw traffic
    /// has been applied to the renderer since construction. A cheap "did anything new happen"
    /// signal; a host that just repaints unconditionally every frame doesn't need this.
    pub fn redraw_batches_seen(&self) -> u64 { self.state.borrow().redraw_batches_seen }

    /// Whether a real `UserEvent::NeovimExited` has been observed — nvim's child process/IO
    /// stream finished (`bridge::mod::run`'s own doc). Also `true` after
    /// [`shutdown`](Self::shutdown) observed it.
    pub fn has_neovim_exited(&self) -> bool { self.state.borrow().neovim_exited }

    /// The next [`LiveEvent`] this harness has to report, oldest first, or `None`. Events arrive
    /// with the pumps ([`render_frame`](Self::render_frame), [`pump`](Self::pump)); each is
    /// returned once.
    pub fn take_event(&self) -> Option<LiveEvent> { self.state.borrow_mut().events.pop_front() }

    /// Closes nvim's stdin (neovibe, 2026-09-27): nvim exits on EOF, keeping the swap files of its
    /// modified buffers. Never `:qa!`. An nvim that does not exit on EOF -- a `:confirm` dialog is
    /// up, or it is busy in an external command -- is the host's to end: this harness does not know
    /// its pid (a `nvim` launcher may stand between). Idempotent; what arrives for nvim afterwards
    /// fails with `BrokenPipe`.
    pub fn hang_up(&mut self) { self.runtime.hang_up_neovim(); }

    /// A clone of this session's hang-up, which a host's worker thread may keep and call: it
    /// closes the connection as [`hang_up`](Self::hang_up) does, and the harness then sees the
    /// session end on its next pump. For an attached nvim that is how the UI leaves without the
    /// harness's thread: the server sees EOF on this client's channel and keeps running. `None`
    /// only before a session was launched, which a constructed harness never is.
    pub fn hang_up_handle(&self) -> Option<crate::bridge::session::HangUp> {
        self.runtime.hang_up_handle()
    }

    /// Shuts down the real nvim connection: closes nvim's stdin ([`hang_up`](Self::hang_up); never
    /// `:qa!`, neovibe 2026-09-27 -- until then this sent `ParallelCommand::Quit` with
    /// `confirm_quit` forced off, which discarded unsaved buffers and deleted their swap files),
    /// waits up to 5s for the resulting `UserEvent::NeovimExited`, drops the clipboard while the
    /// event loop is still alive (mirroring `window::application::Application::teardown`'s own
    /// comment about releasing Wayland handles safely — see
    /// <https://github.com/neovide/neovide/issues/3311>), then tears down the tokio runtime
    /// backing the connection (`NeovimRuntime::shutdown_timeout`) regardless of whether that wait
    /// succeeded.
    ///
    /// For an attached nvim ([`LiveHarnessOptions::server`]) the end it waits for is the channel's
    /// EOF: nvim drops this UI when it reads the closed side and keeps running.
    ///
    /// Returns `true` if `NeovimExited` was actually observed before the 5s wait elapsed; `false`
    /// otherwise. **Callers should check this**: nothing here kills a child that did not exit on
    /// EOF (dropping a `tokio::process::Child` does not kill the OS process), and its pid is not
    /// known here; a host that holds it ends it.
    ///
    /// Idempotent: a second call returns `true` immediately.
    pub fn shutdown(&mut self) -> bool {
        if self.shut_down {
            return true;
        }
        self.shut_down = true;

        // A transition not yet followed is not followed now: its old session has ended already.
        {
            let mut state = self.state.borrow_mut();
            if state.due.take().is_some() {
                state.neovim_exited = true;
            }
        }
        self.hang_up();

        let deadline = Instant::now() + SHUTDOWN_WAIT;
        while !self.has_neovim_exited() && Instant::now() < deadline {
            self.shared.pump(Duration::from_millis(20));
        }
        let exited = self.has_neovim_exited();

        // The loop is shared and stays; only this route leaves it, and the bridge's process-wide
        // handler table forgets this nvim so nothing route-agnostic is sent to a closed connection.
        self.shared.deregister(self.route_id);
        unregister_route_handler(self.route_id);
        self.clipboard.take();
        self.runtime.shutdown_timeout(Duration::from_millis(500));

        exited
    }
}

impl Drop for LiveHarness {
    /// Defensive fallback only, mirroring `NeovimRuntime`'s own `Drop` impl's stance — harmless/
    /// redundant on the already-shut-down happy path, best-effort otherwise. See
    /// [`shutdown`](LiveHarness::shutdown)'s own doc for why calling it explicitly and checking
    /// its return value is the more defensible choice for anything beyond a quick throwaway
    /// script.
    fn drop(&mut self) {
        if !self.shut_down {
            self.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_first_focus_report_always_goes_through_and_repeats_are_dropped() {
        assert!(super::focus_changed(None, true));
        assert!(super::focus_changed(None, false));
        assert!(!super::focus_changed(Some(true), true));
        assert!(!super::focus_changed(Some(false), false));
        assert!(super::focus_changed(Some(true), false));
        assert!(super::focus_changed(Some(false), true));
    }

    /// The first frame always applies whatever the variable holds -- which is how an `init.lua`
    /// that set `g:neovide_scale_factor` before `ui_attach` takes effect at all -- and an
    /// unchanged variable costs no resync after that.
    #[test]
    fn the_scale_factor_is_applied_on_the_first_frame_and_then_only_on_change() {
        assert!(super::scale_factor_changed(None, 1.0));
        assert!(super::scale_factor_changed(None, 1.2));
        assert!(!super::scale_factor_changed(Some(1.0), 1.0));
        assert!(super::scale_factor_changed(Some(1.0), 1.1));
        assert!(super::scale_factor_changed(Some(1.1), 1.0));
    }

    use super::*;

    /// The one thing about this field that is worth a compiler-checked guard: its default must
    /// stay `true`, so adding it changed nothing for any existing host. A host that wants the
    /// capture off has to say so, and the blast radius of getting this backwards is every
    /// `LiveHarness` user silently losing startup-error capture.
    #[test]
    fn startup_message_capture_defaults_to_on() {
        assert!(LiveHarnessOptions::default().startup_message_capture);
    }

    /// `CmdLineSettings::default()` is where `with_options` starts from before assigning the
    /// field, so the two defaults agreeing is what makes "`true` leaves everything exactly as it
    /// was" true rather than merely intended.
    /// With no server the harness starts its own nvim, whatever `NEOVIDE_SERVER` the host process
    /// has; the clipboard default is Neovide's own.
    #[test]
    fn the_default_options_start_an_nvim_of_the_harness_own() {
        let options = LiveHarnessOptions::default();
        assert_eq!(options.server, None);
        assert!(options.remote_clipboard);

        let settings = session_settings(&SessionOptions {
            server: None,
            extra_nvim_args: vec!["--clean".to_owned()],
            child_env: vec![("A".to_owned(), "1".to_owned())],
            startup_message_capture: true,
            minimum_nvim_version: Some((0, 11, 0)),
            remote_clipboard: true,
        });
        assert_eq!(settings.server, None);
        assert_eq!(settings.neovim_args, vec!["--clean".to_owned()]);
        assert_eq!(settings.child_env, vec![("A".to_owned(), "1".to_owned())]);
        assert_eq!(settings.minimum_nvim_version, Some((0, 11, 0)));
        // Any server a harness's session reaches later (nvim hands one over on `:restart` and
        // `:connect`) is held to the same owner and bound as an attach.
        assert_eq!(settings.server_owner, own_uid());
        assert_eq!(settings.server_setup_within, Some(ATTACH_SETUP_WITHIN));
        assert!(!settings.attach_mode, "an nvim of the harness's own is not in attach mode");
    }

    /// Attach mode reaches the server it was given and nothing else: the arguments and the
    /// environment for an nvim of the harness's own are dropped, the server's socket must be held
    /// by this process's euid, the setup is bounded, and the clipboard setting holds for every
    /// session the harness makes.
    #[test]
    fn attach_mode_reaches_only_the_given_server() {
        let settings = session_settings(&SessionOptions {
            server: Some("/run/user/1000/nvim.sock".to_owned()),
            extra_nvim_args: vec!["--clean".to_owned()],
            child_env: vec![("A".to_owned(), "1".to_owned())],
            startup_message_capture: false,
            minimum_nvim_version: Some((0, 12, 0)),
            remote_clipboard: false,
        });
        assert_eq!(settings.server.as_deref(), Some("/run/user/1000/nvim.sock"));
        assert!(settings.neovim_args.is_empty(), "nvim arguments are ignored in attach mode");
        assert!(settings.child_env.is_empty(), "the child environment is ignored in attach mode");
        assert_eq!(settings.server_owner, own_uid());
        assert_eq!(settings.server_setup_within, Some(ATTACH_SETUP_WITHIN));
        assert_eq!(ATTACH_SETUP_WITHIN, Duration::from_secs(4));
        assert!(!settings.remote_clipboard);
        assert!(!settings.startup_message_capture);
        assert_eq!(settings.minimum_nvim_version, Some((0, 12, 0)));
        assert!(settings.attach_mode, "a given server is attached to in attach mode");
    }

    fn restart(addr: &str) -> SessionTransition {
        SessionTransition::Restart(crate::bridge::RestartDetails {
            listen_addr: addr.to_owned(),
            channel_config: None,
        })
    }

    fn connect(addr: &str) -> SessionTransition {
        SessionTransition::Connect { address: addr.to_owned(), previous_address: None }
    }

    /// nvim announces `:restart` before it tries to quit, and an unsaved buffer can refuse that
    /// quit; `:connect` closes the channel right after its event. So a transition counts only when
    /// the session has ended, a refused restart is dropped, and nothing counts for an end no
    /// transition announced.
    #[test]
    fn a_transition_counts_at_the_sessions_end_and_is_dropped_on_an_abort() {
        let mut leaving = SessionLeaving::default();
        let ended = |leaving: &mut SessionLeaving| leaving.ended(false).map(|t| left_of(&t));
        assert_eq!(ended(&mut leaving), None, "an end with nothing announced");

        leaving.announced(1, restart("/run/a.sock"));
        leaving.aborted(1);
        assert_eq!(ended(&mut leaving), None, "a refused restart counted");

        leaving.announced(2, restart("/run/a.sock"));
        leaving.aborted(1);
        assert_eq!(
            ended(&mut leaving),
            Some(Left::Restart { addr: Some("/run/a.sock".to_owned()) }),
            "an abort of an earlier restart dropped a later one"
        );
        assert_eq!(ended(&mut leaving), None, "an end counted twice");

        leaving.announced(3, restart(""));
        assert_eq!(
            ended(&mut leaving),
            Some(Left::Restart { addr: None }),
            "an empty address is no address"
        );

        leaving.announced(4, restart("/run/a.sock"));
        leaving.announced(5, connect("/run/b.sock"));
        leaving.aborted(5);
        assert_eq!(ended(&mut leaving), Some(Left::Connect), "a connect is not a restart to abort");
    }

    /// The host's own hang-up ends the session whatever nvim announced: a restart an unsaved buffer
    /// refused can still be pending when no abort was seen yet, and it must not count as a restart
    /// that happened.
    #[test]
    fn an_end_this_side_hung_up_counts_no_transition() {
        let mut leaving = SessionLeaving::default();
        leaving.announced(1, restart("/run/a.sock"));
        assert_eq!(leaving.ended(true), None, "a pending restart counted after the host hung up");
        assert_eq!(leaving.ended(false), None, "the dropped restart came back");

        leaving.announced(2, connect("/run/b.sock"));
        assert_eq!(leaving.ended(true), None, "a pending connect counted after the host hung up");
    }

    /// An nvim the harness started (or followed to) is followed where it moved this UI; an attached
    /// one is not, and its end says why; an end with nothing announced is an exit either way.
    #[test]
    fn an_owned_session_follows_and_an_attached_one_reports() {
        assert_eq!(
            session_end(false, Some(restart("/run/a.sock"))),
            SessionEnd::Follow(restart("/run/a.sock"))
        );
        assert_eq!(
            session_end(false, Some(connect("/run/b.sock"))),
            SessionEnd::Follow(connect("/run/b.sock"))
        );
        assert_eq!(session_end(false, None), SessionEnd::Exited(None));
        assert_eq!(
            session_end(true, Some(connect("/run/b.sock"))),
            SessionEnd::Exited(Some(Left::Connect)),
            "an attached session followed a connect"
        );
        assert_eq!(
            session_end(true, Some(restart("/run/a.sock"))),
            SessionEnd::Exited(Some(Left::Restart { addr: Some("/run/a.sock".to_owned()) })),
            "an attached session followed a restart"
        );
        assert_eq!(session_end(true, None), SessionEnd::Exited(None));
    }

    /// A follow holds the thread for one bound in all: the way back of a failed `:connect` gets what
    /// the attempt left of it, and none once it is spent.
    #[test]
    fn the_way_back_shares_the_follows_one_bound() {
        assert_eq!(way_back_within(Duration::ZERO), Some(ATTACH_SETUP_WITHIN));
        assert_eq!(way_back_within(Duration::from_secs(3)), Some(Duration::from_secs(1)));
        assert_eq!(way_back_within(ATTACH_SETUP_WITHIN), None);
        assert_eq!(way_back_within(Duration::from_secs(9)), None);
    }

    /// A followed `:connect` names the server it left (the old session's address), for a host that
    /// says where that nvim still runs; a followed `:restart` left nothing running.
    #[test]
    fn a_followed_connect_names_the_server_it_left() {
        assert_eq!(followed_of(&restart("/run/a.sock")), Followed::Restart);
        let from = SessionTransition::Connect {
            address: "/run/b.sock".to_owned(),
            previous_address: Some("/run/own.sock".to_owned()),
        };
        assert_eq!(
            followed_of(&from),
            Followed::Connect { left: Some("/run/own.sock".to_owned()) }
        );
        assert_eq!(followed_of(&connect("/run/b.sock")), Followed::Connect { left: None });
    }

    #[test]
    fn the_default_matches_cmdline_settings_own_default() {
        assert_eq!(
            LiveHarnessOptions::default().startup_message_capture,
            CmdLineSettings::default().startup_message_capture
        );
    }
}
