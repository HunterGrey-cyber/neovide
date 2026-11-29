//! Establishes RPC sessions with embedded or already running Neovim servers. The
//! transport comes from `NeovimInstance`. `NeovimSession::new` performs the
//! handshake and owns the RPC loop. After UI attachment, `bridge::run` watches
//! that loop and any child. For an embedded server, it transfers the child and
//! stderr reader to a supervisor that can outlive UI detachment after
//! `:connect`. The RPC setup adapts the Tokio creation code from nvim-rs.
//! https://github.com/KillTheMule/nvim-rs/blob/master/src/create/tokio.rs

#[cfg(debug_assertions)]
use core::fmt;
use std::collections::VecDeque;
use std::io::Error;
use std::io::ErrorKind;
use std::io::Result;
use std::pin::Pin;
#[cfg(target_os = "windows")]
use std::process::Child;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context as TaskContext;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use anyhow::Context;
use nvim_rs::Handler;
use nvim_rs::Value;
use nvim_rs::call_args;
use nvim_rs::error::CallError;
use nvim_rs::error::LoopError;
use nvim_rs::neovim::Neovim;
use nvim_rs::rpc::IntoVal;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::BufReader;
use tokio::io::split;
use tokio::net::TcpStream;
#[cfg(not(target_os = "windows"))]
use tokio::process::Child;
use tokio::process::Command;
use tokio::spawn;
use tokio::task::JoinHandle;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::compat::TokioAsyncWriteCompatExt;

pub type NeovimWriter = Box<dyn futures::AsyncWrite + Send + Unpin + 'static>;

/// Stderr lines retained for reporting a failed handshake. The reader logs
/// every line and keeps draining after an ordinary `:connect` leaves the
/// embedded child running.
const MAX_STDERR_LINES: usize = 128;

type BoxedReader = Box<dyn AsyncRead + Send + Unpin + 'static>;
type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin + 'static>;

fn is_windows_drive_path(address: &str) -> bool {
    let bytes = address.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// Classify an address as TCP using `socket_address_tcp_host_end` from Neovim.
/// A colon after the first character marks TCP. A drive path such as
/// `C:/nvim/socket` is local. An address beginning with `:` is local too.
fn is_tcp_address(address: &str) -> bool {
    if is_windows_drive_path(address) {
        return false;
    }
    address.rfind(':').is_some_and(|index| index > 0)
}

/// Turn a bare pipe name or one using forward slashes into a Windows pipe path.
/// Canonical `\\.\pipe\nvim.123` names and drive paths such as `C:/nvim/socket`
/// pass through unchanged.
#[cfg(any(target_os = "windows", test))]
fn normalize_windows_pipe_address(address: String) -> String {
    const PIPE_PREFIX: &str = r"\\.\pipe\";
    const FORWARD_SLASH_PIPE_PREFIX: &str = "//./pipe/";

    if address.starts_with(PIPE_PREFIX) || is_windows_drive_path(&address) {
        address
    } else if let Some(name) = address.strip_prefix(FORWARD_SLASH_PIPE_PREFIX) {
        format!("{PIPE_PREFIX}{name}")
    } else {
        format!("{PIPE_PREFIX}{address}")
    }
}

/// Closes nvim's stdin while every clone of the connection still holds its writer (neovibe).
///
/// An embedding ends nvim without ever sending it `:qa!`: closing its stdin makes nvim exit on EOF
/// keeping the swap files of modified buffers (`preserve_exit`), where `:qa!` deletes them. The
/// writer nvim-rs holds is shared by every clone of the `Neovim` handle, so dropping handles cannot
/// close it; this owns the real writer and hands nvim-rs a proxy, so [`HangUp::hang_up`] can drop
/// the real one -- closing the pipe -- whatever still holds the proxy. Writes after it fail with
/// `BrokenPipe`.
#[derive(Clone)]
pub struct HangUp(Arc<Mutex<Option<BoxedWriter>>>);

impl HangUp {
    fn new(writer: BoxedWriter) -> Self { Self(Arc::new(Mutex::new(Some(writer)))) }

    fn writer(&self) -> HangUpWriter { HangUpWriter(self.0.clone()) }

    /// Closes nvim's stdin. Idempotent. A pipe closes when it is dropped; a socket
    /// (`NEOVIDE_SERVER`) is shut for writing first, since its read half keeps it open and the
    /// server would otherwise never see this client leave.
    pub fn hang_up(&self) {
        let writer = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut writer) = writer else { return };
        // Shutting a socket's write side is immediate, but a split stream's write half may briefly
        // find the read half holding their shared lock: try again for a few milliseconds.
        let mut cx = TaskContext::from_waker(Waker::noop());
        for _ in 0..50 {
            if Pin::new(&mut writer).poll_shutdown(&mut cx).is_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether this side closed the connection ([`hang_up`](Self::hang_up)); an end nvim chose
    /// itself leaves it `false`.
    pub fn hung_up(&self) -> bool { self.0.lock().unwrap_or_else(|e| e.into_inner()).is_none() }
}

struct HangUpWriter(Arc<Mutex<Option<BoxedWriter>>>);

impl HangUpWriter {
    fn with<T>(
        &self,
        f: impl FnOnce(Pin<&mut BoxedWriter>) -> Poll<Result<T>>,
        hung_up: impl FnOnce() -> Poll<Result<T>>,
    ) -> Poll<Result<T>> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(writer) => f(Pin::new(writer)),
            None => hung_up(),
        }
    }
}

impl AsyncWrite for HangUpWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize>> {
        self.with(|w| w.poll_write(cx, buf), || Poll::Ready(Err(ErrorKind::BrokenPipe.into())))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<()>> {
        self.with(|w| w.poll_flush(cx), || Poll::Ready(Err(ErrorKind::BrokenPipe.into())))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Result<()>> {
        self.with(|w| w.poll_shutdown(cx), || Poll::Ready(Ok(())))
    }
}

/// A handshaken RPC connection, before or after `nvim_ui_attach`. `NeovimSession::new`
/// creates it. `bridge::run` consumes it after attachment. A server connection
/// has no child or stderr reader. An embedded connection holds both until
/// `supervise_process` transfers them to a separate task.
pub struct NeovimSession {
    pub neovim: Neovim<NeovimWriter>,
    /// Closes nvim's stdin (neovibe; [`HangUp`]).
    pub hang_up: HangUp,
    pub io_handle: JoinHandle<std::result::Result<(), Box<LoopError>>>,
    pub neovim_process: Option<Child>,
    pub stderr_task: Option<JoinHandle<Vec<String>>>,
    #[cfg(not(target_os = "windows"))]
    pub stdin_fd: Option<rustix::fd::OwnedFd>,
}

#[cfg(debug_assertions)]
impl fmt::Debug for NeovimSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeovimSession").field("io_handle", &self.io_handle).finish()
    }
}

/// Keep an embedded child and its stderr reader alive beyond the UI channel.
/// `bridge::run` can drop the returned join handle when RPC closes. While the
/// runtime lives, the task continues waiting to reap the child. Once the child
/// exits, the task gives the stderr reader 500 ms to finish, then aborts it if
/// it is still running.
fn spawn_process_supervisor(
    mut child: Child,
    stderr_task: Option<JoinHandle<Vec<String>>>,
) -> JoinHandle<Result<ExitStatus>> {
    tokio::spawn(async move {
        // On Windows, this is std::process::Child. Polling avoids tying up a
        // blocking thread while an embedded server continues after :connect.
        // The supervisor remains alive to reap it when it eventually exits.
        #[cfg(target_os = "windows")]
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        #[cfg(not(target_os = "windows"))]
        let status = child.wait().await;

        if let Some(mut stderr_task) = stderr_task
            && tokio::time::timeout(Duration::from_millis(500), &mut stderr_task).await.is_err()
        {
            stderr_task.abort();
        }

        status
    })
}

impl NeovimSession {
    /// Transfer an embedded child and stderr reader to their supervisor.
    /// Returns `None` for a connection to an existing server, which Neovide
    /// does not own. Dropping the join handle detaches the task, not the child.
    pub fn supervise_process(&mut self) -> Option<JoinHandle<Result<ExitStatus>>> {
        let child = self.neovim_process.take()?;
        let stderr_task = self.stderr_task.take();
        Some(spawn_process_supervisor(child, stderr_task))
    }

    pub async fn new(
        instance: NeovimInstance,
        handler: impl Handler<Writer = NeovimWriter>,
        channel_config: Option<&[(Value, Value)]>,
    ) -> anyhow::Result<Self> {
        Self::new_with_owner(instance, handler, channel_config, None).await
    }

    /// [`NeovimSession::new`], with a server's socket required to be held by `owner` (a uid)
    /// before anything is sent on it; `None` checks nothing. An embedding sets it to its own
    /// euid (`CmdLineSettings::server_owner`).
    pub async fn new_with_owner(
        instance: NeovimInstance,
        handler: impl Handler<Writer = NeovimWriter>,
        channel_config: Option<&[(Value, Value)]>,
        owner: Option<u32>,
    ) -> anyhow::Result<Self> {
        // This needs to be done before the process is spawned, since the file descriptors are
        // inherited on unix-like systems
        #[cfg(not(target_os = "windows"))]
        let stdin_fd = instance.forward_stdin();
        let (reader, writer, stderr_reader, neovim_process) = instance.connect(owner).await?;
        let hang_up = HangUp::new(writer);
        let writer = hang_up.writer();
        // Drain stderr from the embedded child until the pipe closes. Only the
        // last few lines are retained for a failed handshake. The supervisor
        // owns the task later.
        let stderr_task = stderr_reader.map(|reader| {
            tokio::spawn(async move {
                let mut lines = VecDeque::with_capacity(MAX_STDERR_LINES);
                let mut reader = BufReader::new(reader).lines();
                while let Some(line) = reader.next_line().await.unwrap_or_default() {
                    log::error!("{line}");
                    if lines.len() == MAX_STDERR_LINES {
                        lines.pop_front();
                    }
                    lines.push_back(line);
                }
                lines.into_iter().collect::<Vec<_>>()
            })
        });
        let handshake_message = "HandshakeMessage";

        let handshake_res = Neovim::<NeovimWriter>::handshake(
            reader.compat(),
            Box::new(writer.compat_write()),
            handler,
            handshake_message,
        )
        .await;
        match handshake_res {
            Err(err) => {
                // Close nvim's stdin before ending the child and waiting for its stderr: the child
                // may be a launcher whose nvim holds stderr open and ends only on EOF on its stdin,
                // which `HangUp`, holding the writer, would otherwise never give it.
                hang_up.hang_up();
                if let Some(mut child) = neovim_process {
                    #[cfg(target_os = "windows")]
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                    }
                }
                if let Some(stderr_task) = stderr_task {
                    let stderr = "stderr output:\n".to_owned() + &stderr_task.await?.join("\n");
                    Err(err).context(stderr)
                } else {
                    Err(err.into())
                }
            }
            Ok((neovim, io)) => {
                let io_handle = spawn(io);

                if let Some(channel_config) = channel_config {
                    let restored = neovim
                        .call("nvim_chan_set", call_args![0, Value::Map(channel_config.to_vec())])
                        .await
                        .and_then(|response| response.map_err(Box::<CallError>::from));

                    if let Err(error) = restored {
                        io_handle.abort();
                        return Err(error).context("Could not restore Neovim channel properties");
                    }
                }

                Ok(Self {
                    neovim,
                    hang_up,
                    io_handle,
                    neovim_process,
                    stderr_task,
                    #[cfg(not(target_os = "windows"))]
                    stdin_fd,
                })
            }
        }
    }
}

/// The transport requested for a new Neovim RPC session. Startup may spawn an
/// embedded child. `--server` and session transitions use `Server` to attach to
/// an already listening instance.
#[derive(Debug)]
pub enum NeovimInstance {
    /// A new embedded instance to be spawned by the given command.
    Embedded(Command),

    /// An address expected to name a listening instance. This variant never
    /// spawns a child. `is_tcp_address` selects TCP or a local endpoint. Local
    /// endpoints are Unix sockets on Unix and named pipes on Windows.
    Server { address: String },
}

impl NeovimInstance {
    async fn connect(
        self,
        owner: Option<u32>,
    ) -> Result<(BoxedReader, BoxedWriter, Option<BoxedReader>, Option<Child>)> {
        match self {
            NeovimInstance::Embedded(cmd) => Self::spawn_process(cmd).await,
            NeovimInstance::Server { address } => Self::connect_to_server(address, owner)
                .await
                .map(|(reader, writer)| (reader, writer, None, None)),
        }
    }

    async fn spawn_process(
        #[cfg(not(target_os = "windows"))] mut cmd: Command,
        #[cfg(target_os = "windows")] cmd: Command,
    ) -> Result<(BoxedReader, BoxedWriter, Option<BoxedReader>, Option<Child>)> {
        log::debug!("Starting neovim with: {cmd:?}");

        // On Windows, the stdio pipes we get for a spawned child are overlapped
        // handles. if we pass those handles through tokio's process wrapper, it
        // turns them into Blocking<ArcFile>, which can eventually call
        // std::sys::pal::windows::handle::Handle::synchronous_read.
        //
        // Rust intentionally aborts on that path when an overlapped operation is
        // still pending instead of completing synchronously.
        //
        // See https://github.com/rust-lang/rust/issues/81357
        //
        // We avoid that path by using std::process::Command directly on
        // Windows, taking the raw pipe handles, and wrapping them in
        // NamedPipeServer, which supports overlapped pipe I/O.
        #[cfg(target_os = "windows")]
        let mut cmd = cmd.into_std();

        let mut child = {
            // Held across the spawn only, never across an await.
            let _guard = crate::embed::spawn_guard();
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?
        };
        let reader_inner = child.stdout.take().ok_or_else(|| Error::other("Can't open stdout"))?;
        let writer_inner = child.stdin.take().ok_or_else(|| Error::other("Can't open stdin"))?;
        let stderr_reader_inner =
            child.stderr.take().ok_or_else(|| Error::other("Can't open stderr"))?;

        let reader: BoxedReader;
        let writer: BoxedWriter;
        let stderr_reader: BoxedReader;

        #[cfg(not(target_os = "windows"))]
        {
            reader = Box::new(reader_inner);
            writer = Box::new(writer_inner);
            stderr_reader = Box::new(stderr_reader_inner);
        }

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::io::IntoRawHandle;

            use tokio::net::windows::named_pipe::NamedPipeServer;
            reader = Box::new(unsafe {
                NamedPipeServer::from_raw_handle(reader_inner.into_raw_handle())
            }?);
            writer = Box::new(unsafe {
                NamedPipeServer::from_raw_handle(writer_inner.into_raw_handle())
            }?);
            stderr_reader = Box::new(unsafe {
                NamedPipeServer::from_raw_handle(stderr_reader_inner.into_raw_handle())
            }?);
        }

        Ok((reader, writer, Some(stderr_reader), Some(child)))
    }

    /// Connects to a listening server. With `owner` set, the socket must be held by that uid,
    /// which the kernel reports for the connected socket (`SO_PEERCRED`), and it is checked
    /// before anything is written: a path that was checked earlier cannot have been swapped for
    /// another user's socket in between. A TCP address, or a named pipe, has no owner to read and
    /// is refused without connecting.
    async fn connect_to_server(
        address: String,
        owner: Option<u32>,
    ) -> Result<(BoxedReader, BoxedWriter)> {
        if is_tcp_address(&address) {
            if owner.is_some() {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    format!("refusing {address}: a TCP address has no owner to check"),
                ));
            }
            Ok(Self::split(TcpStream::connect(address).await?))
        } else {
            #[cfg(unix)]
            {
                let stream = tokio::net::UnixStream::connect(&address).await?;
                if let Some(owner) = owner {
                    let holder = stream.peer_cred()?.uid();
                    if holder != owner {
                        return Err(Error::new(
                            ErrorKind::PermissionDenied,
                            format!(
                                "refusing {address}: its socket is held by uid {holder}, not by uid {owner}"
                            ),
                        ));
                    }
                }
                Ok(Self::split(stream))
            }

            #[cfg(windows)]
            {
                if owner.is_some() {
                    return Err(Error::new(
                        ErrorKind::PermissionDenied,
                        format!("refusing {address}: a named pipe's owner is not checked here"),
                    ));
                }
                let address = normalize_windows_pipe_address(address);
                Ok(Self::split(
                    tokio::net::windows::named_pipe::ClientOptions::new().open(address)?,
                ))
            }

            #[cfg(not(any(unix, windows)))]
            Err(Error::new(
                std::io::ErrorKind::Unsupported,
                "Unix Domain Sockets and Named Pipes are not supported on this platform",
            ))
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn forward_stdin(&self) -> Option<rustix::fd::OwnedFd> {
        use std::os::fd::AsFd;

        use rustix::fs::FileType;
        use rustix::fs::fstat;

        // stdin should be forwarded only in embedded mode when stdio is piped or redirected
        match self {
            Self::Embedded(..) => {
                let stdin = std::io::stdin();
                let should_forward = fstat(stdin.as_fd())
                    .map(|stat| match FileType::from_raw_mode(stat.st_mode) {
                        FileType::RegularFile => true,
                        #[cfg(not(target_os = "wasi"))]
                        FileType::Fifo | FileType::Socket => true,
                        _ => false,
                    })
                    .unwrap_or(false);

                // We have to use rustix here, since the Rust standard library currently sets O_CLOEXEC
                // on all file handles. And there's no way to pass file handles to subprocesses.
                // See [Tracking Issue for std::os::fd::CommandExt::fd](https://github.com/rust-lang/rust/issues/144989)
                should_forward.then(|| rustix::io::dup(stdin).ok()).flatten()
            }
            Self::Server { .. } => None,
        }
    }

    fn split(
        stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    ) -> (BoxedReader, BoxedWriter) {
        let (reader, writer) = split(stream);
        (Box::new(reader), Box::new(writer))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::io::Cursor;
    #[cfg(windows)]
    use std::pin::Pin;
    #[cfg(not(target_os = "windows"))]
    use std::process::Stdio;
    #[cfg(windows)]
    use std::sync::Arc;
    #[cfg(windows)]
    use std::sync::Mutex;
    #[cfg(windows)]
    use std::task::Context;
    #[cfg(windows)]
    use std::task::Poll;
    use std::time::Duration;

    use nvim_rs::Handler;
    use nvim_rs::Neovim;
    use nvim_rs::UiAttachOptions;
    use rmpv::Value;
    #[cfg(not(target_os = "windows"))]
    use tokio::io::AsyncBufReadExt;
    #[cfg(windows)]
    use tokio::io::AsyncRead;
    #[cfg(not(target_os = "windows"))]
    use tokio::io::BufReader;
    #[cfg(windows)]
    use tokio::io::ReadBuf;
    use tokio::process::Command;
    #[cfg(not(target_os = "windows"))]
    use tokio::sync::oneshot;
    #[cfg(windows)]
    use tokio_util::compat::TokioAsyncReadCompatExt;
    #[cfg(windows)]
    use tokio_util::compat::TokioAsyncWriteCompatExt;

    #[cfg(windows)]
    use super::BoxedReader;
    use super::HangUp;
    use super::NeovimInstance;
    #[cfg(not(target_os = "windows"))]
    use super::NeovimSession;
    use super::NeovimWriter;
    use super::is_tcp_address;
    use super::normalize_windows_pipe_address;
    #[cfg(not(target_os = "windows"))]
    use super::spawn_process_supervisor;

    #[test]
    fn hung_up_is_true_only_after_this_side_hangs_up() {
        let hang_up = HangUp::new(Box::new(tokio::io::sink()));
        let clone = hang_up.clone();
        assert!(!hang_up.hung_up(), "an open connection reads as hung up");
        clone.hang_up();
        assert!(hang_up.hung_up(), "a clone's hang-up is not seen by the handle it came from");
        hang_up.hang_up();
        assert!(hang_up.hung_up(), "a second hang-up reopened the connection");
    }

    #[cfg(windows)]
    struct CaptureReader {
        inner: BoxedReader,
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    #[cfg(windows)]
    impl AsyncRead for CaptureReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let result = Pin::new(&mut self.inner).poll_read(cx, buf);
            if matches!(result, Poll::Ready(Ok(()))) {
                self.bytes.lock().unwrap().extend_from_slice(&buf.filled()[before..]);
            }
            result
        }
    }

    #[cfg(windows)]
    #[derive(Clone)]
    struct ProbeHandler(tokio::sync::mpsc::UnboundedSender<String>);

    #[cfg(windows)]
    impl Handler for ProbeHandler {
        type Writer = NeovimWriter;

        async fn handle_notify(&self, name: String, args: Vec<Value>, _nvim: Neovim<NeovimWriter>) {
            if name == "redraw" {
                for item in args {
                    if let Value::Array(parts) = item
                        && let Some(name) = parts.first().and_then(Value::as_str)
                        && matches!(name, "connect" | "error_exit")
                    {
                        let _ = self.0.send(name.to_owned());
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    fn has_connect(value: &Value) -> bool {
        match value {
            Value::Array(items) => {
                (items.first().and_then(Value::as_str) == Some("connect")
                    && items
                        .get(1)
                        .and_then(Value::as_array)
                        .and_then(|args| args.first())
                        .and_then(Value::as_str)
                        == Some("hey"))
                    || items.iter().any(has_connect)
            }
            _ => false,
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn embedded_connect_reaches_handler_after_stdio_eof() {
        let mut command = Command::new("nvim");
        command.args(["--clean", "--embed"]);
        let (reader, writer, _stderr, child) =
            NeovimInstance::spawn_process(command).await.unwrap();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let reader = CaptureReader { inner: reader, bytes: bytes.clone() };
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let (nvim, io) = Neovim::<NeovimWriter>::handshake(
            reader.compat(),
            Box::new(writer.compat_write()),
            ProbeHandler(sender),
            "HandshakeMessage",
        )
        .await
        .unwrap();
        let mut io_handle = tokio::spawn(io);
        let mut options = UiAttachOptions::new();
        options.set_linegrid_external(true);
        nvim.ui_attach(80, 24, &options).await.unwrap();
        // The command may close its own RPC channel before replying to input.
        let _ = nvim.input(":connect hey<CR>").await;
        let io_result = tokio::time::timeout(Duration::from_secs(3), &mut io_handle).await;
        if io_result.is_err() {
            io_handle.abort();
        }
        let captured = bytes.lock().unwrap().clone();
        let mut cursor = Cursor::new(captured.as_slice());
        let mut raw_connect = false;
        while let Ok(value) = rmpv::decode::read_value(&mut cursor) {
            raw_connect |= has_connect(&value);
        }
        let mut delivered = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            delivered.push(event);
        }
        let mut child = child.unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert!(io_result.is_ok(), "stdio RPC did not close after :connect");
        assert!(raw_connect);
        assert!(delivered.iter().any(|event| event == "connect"));
        assert!(delivered.iter().any(|event| event == "error_exit"));
    }

    #[cfg(not(target_os = "windows"))]
    #[derive(Clone)]
    struct TestUiHandler;

    #[cfg(not(target_os = "windows"))]
    impl Handler for TestUiHandler {
        type Writer = NeovimWriter;

        async fn handle_notify(
            &self,
            _event_name: String,
            _arguments: Vec<Value>,
            _neovim: Neovim<NeovimWriter>,
        ) {
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn failed_restart_clears_exitreason_on_surviving_server() {
        let bin = std::env::var("NEOVIM_BIN").unwrap_or_else(|_| "nvim".to_owned());
        let mut command = Command::new(bin);
        command.args(["--clean", "--embed"]);
        let mut session =
            NeovimSession::new(NeovimInstance::Embedded(command), TestUiHandler, None)
                .await
                .unwrap();
        let mut options = UiAttachOptions::new();
        options.set_linegrid_external(true);
        session.neovim.ui_attach(80, 24, &options).await.unwrap();
        session.neovim.command("set modified").await.unwrap();

        let error = session.neovim.command("restart").await.unwrap_err();
        assert!(error.to_string().contains("E37"));
        let reason = session.neovim.exec_lua("return vim.v.exitreason", vec![]).await.unwrap();
        assert!(reason.is_nil() || reason.as_str() == Some(""));

        let supervisor = session.supervise_process().unwrap();
        let _ = session.neovim.command("qa!").await;
        tokio::time::timeout(Duration::from_secs(5), supervisor).await.unwrap().unwrap().unwrap();
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn unavailable_destination_returns_connection_error() {
        let address = std::env::temp_dir()
            .join(format!("neovide-no-server-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let result = NeovimInstance::Server { address }.connect(None).await;
        assert!(result.is_err());
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn detached_supervisor_keeps_embedded_process_and_stderr_reader_alive() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 0.1; printf 'server still alive\\n' >&2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (sender, receiver) = oneshot::channel();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let _ = sender.send(line.clone());
            vec![line]
        });

        // Dropping the join handle models run() after the old UI channel
        // closes.
        drop(spawn_process_supervisor(child, Some(stderr_task)));

        let line = tokio::time::timeout(Duration::from_secs(2), receiver).await.unwrap().unwrap();
        assert_eq!(line, "server still alive");
    }

    /// A listening socket of this process's own in a fresh directory, and the bytes its one
    /// accepted connection received before the client closed it.
    #[cfg(unix)]
    async fn listener(case: &str) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::AsyncReadExt;
        let dir = std::env::temp_dir().join(format!("neovide-owner-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let received = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let _ =
                tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes)).await;
            bytes
        });
        (path.to_string_lossy().into_owned(), received)
    }

    /// The owner is read from the connected socket before anything is written on it: a socket held
    /// by another uid is closed with nothing sent. The other uid is a stand-in, this process's
    /// euid plus one, since a test cannot hold a socket as another user.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_held_by_another_uid_is_refused_before_any_request() {
        let (address, received) = listener("other").await;
        let other = rustix::process::geteuid().as_raw() + 1;
        let result = NeovimInstance::connect_to_server(address, Some(other)).await;
        let error = result.err().expect("a socket of another uid must be refused");
        let text = error.to_string();
        assert!(
            text.contains(&format!("uid {other}")),
            "the refusal names the uid it wanted: {text}"
        );
        assert!(
            text.contains(&format!("uid {}", rustix::process::geteuid().as_raw())),
            "the refusal names the uid that holds the socket: {text}"
        );
        let bytes = tokio::time::timeout(Duration::from_secs(5), received).await.unwrap().unwrap();
        assert!(bytes.is_empty(), "nothing may be sent to a socket of another uid: {bytes:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_held_by_this_uid_is_reached() {
        use tokio::io::AsyncWriteExt;
        let (address, received) = listener("own").await;
        let own = rustix::process::geteuid().as_raw();
        let (_reader, mut writer) = NeovimInstance::connect_to_server(address, Some(own))
            .await
            .expect("a socket of this uid is reached");
        writer.write_all(b"ping").await.unwrap();
        writer.shutdown().await.unwrap();
        let bytes = tokio::time::timeout(Duration::from_secs(5), received).await.unwrap().unwrap();
        assert_eq!(bytes, b"ping");
    }

    /// A TCP peer has no uid the kernel can report, so a required owner refuses it without
    /// connecting at all.
    #[tokio::test]
    async fn a_tcp_server_is_refused_while_an_owner_is_required() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let result = NeovimInstance::connect_to_server(address, Some(0)).await;
        assert!(result.is_err(), "a TCP address cannot be checked and is refused");
        let accepted = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(accepted.is_err(), "the refused address was connected to");
    }

    #[test]
    fn matches_neovim_address_selection() {
        assert!(is_tcp_address("127.0.0.1:6666"));
        assert!(is_tcp_address("[::1]:6666"));
        assert!(!is_tcp_address(":socket"));
        assert!(!is_tcp_address("C:/nvim/socket"));
        assert!(!is_tcp_address("/tmp/nvim.sock"));
    }

    #[test]
    fn preserves_canonical_windows_pipe_address() {
        let address = r"\\.\pipe\nvim.123".to_string();
        assert_eq!(normalize_windows_pipe_address(address.clone()), address);
    }

    #[test]
    fn normalizes_neovim_forward_slash_pipe_address() {
        assert_eq!(
            normalize_windows_pipe_address("//./pipe/nvim.123".to_string()),
            r"\\.\pipe\nvim.123"
        );
    }

    #[test]
    fn prefixes_bare_windows_pipe_name() {
        assert_eq!(normalize_windows_pipe_address("nvim.123".to_string()), r"\\.\pipe\nvim.123");
    }

    #[test]
    fn preserves_windows_drive_path() {
        let address = "C:/nvim/socket".to_string();
        assert_eq!(normalize_windows_pipe_address(address.clone()), address);
    }
}
