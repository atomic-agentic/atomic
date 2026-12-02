// SPDX-License-Identifier: Apache-2.0

//! Async stdio transport for a renderer command prepared by its caller.
//! The caller chooses the executable, sandbox, environment and working directory.

use crate::renderer_child::{BOOTSTRAP_LIMIT, CHANNEL_MESSAGE_LIMIT};
use atomic_exec::process::STDERR_LIMIT;
use serde::Serialize;
use std::io::{self, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

const STDERR_DRAIN_LIMIT: Duration = Duration::from_millis(250);

/// Reported separately from the platform-specific exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Termination {
    /// The child exited on its own.
    Exited,
    /// The parent cancelled the session before the child exited.
    Cancelled,
    /// The session deadline expired before the child exited.
    TimedOut,
}

/// The child's exit status and the diagnostics retained by the supervisor.
#[derive(Debug)]
pub struct RendererExit {
    /// The platform-specific process exit status.
    pub status: ExitStatus,
    /// The event that ended the session.
    pub termination: Termination,
    /// The retained prefix of the child's stderr, redacted and made terminal-safe.
    pub stderr: String,
    /// Whether the stderr cap or drain deadline may have omitted diagnostics.
    pub stderr_truncated: bool,
}

/// The lifetime owner for the process. Dropping it asks the supervisor to kill and reap it.
/// Keep the Tokio runtime alive until the process has been reaped when shutting down.
pub struct RendererProcess {
    stop: CancellationToken,
    cancel_on_drop: DropGuard,
    supervisor: JoinHandle<io::Result<RendererExit>>,
}

impl RendererProcess {
    /// Requests cancellation and leaves the process owned by the supervisor until reaped.
    pub fn cancel(&self) {
        self.stop.cancel();
    }

    /// Waits for process cleanup and the retained diagnostics.
    pub async fn wait(self) -> io::Result<RendererExit> {
        let result = self.supervisor.await;
        self.cancel_on_drop.disarm();
        result.map_err(io::Error::other)?
    }

    /// Waits up to `grace` for natural exit, then cancels and finishes reaping.
    pub async fn wait_with_grace(self, grace: Duration) -> io::Result<RendererExit> {
        let stop = self.stop.clone();
        let mut supervisor = self.supervisor;
        let result = match tokio::time::timeout(grace, &mut supervisor).await {
            Ok(done) => done,
            Err(_) => {
                stop.cancel();
                supervisor.await
            }
        };
        self.cancel_on_drop.disarm();
        result.map_err(io::Error::other)?
    }
}

/// The single writer for the channel. Dropping it closes the child's stdin.
pub struct RendererWriter {
    stdin: ChildStdin,
    stop: CancellationToken,
}

impl RendererWriter {
    /// Sends one bounded reply. Cancelling a write closes the session because
    /// bytes of the frame may already have reached the child.
    pub async fn send(&mut self, reply: &impl Serialize) -> io::Result<()> {
        let bytes = encode_frame(reply, CHANNEL_MESSAGE_LIMIT)?;
        self.write(&bytes).await
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let guard = self.stop.clone().drop_guard();
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(session_stopped()),
            result = async {
                self.stdin.write_all(bytes).await?;
                self.stdin.flush().await
            } => result,
        }?;
        guard.disarm();
        Ok(())
    }
}

/// The single reader for the channel. It can run concurrently with the writer.
pub struct RendererReader {
    stdout: BufReader<ChildStdout>,
    partial: Vec<u8>,
    stop: CancellationToken,
}

impl RendererReader {
    /// Reads one UTF-8 frame, or returns None at EOF. An interrupted receive
    /// retains its partial frame so a later call can resume it. The caller
    /// decodes the envelope so it can distinguish malformed or duplicate fields.
    pub async fn receive(&mut self) -> io::Result<Option<String>> {
        let result = tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(session_stopped()),
            frame = read_frame(&mut self.stdout, &mut self.partial, CHANNEL_MESSAGE_LIMIT) => frame,
        };
        if result.is_err() {
            self.stop.cancel();
        }
        result
    }
}

/// The process lifetime owner and independent async endpoints for a renderer session.
pub struct RendererTransport {
    /// Owns cancellation and reaping for the child process.
    pub process: RendererProcess,
    /// Sends frames to the child's stdin.
    pub writer: RendererWriter,
    /// Receives frames from the child's stdout.
    pub reader: RendererReader,
}

/// Starts a caller-prepared command and sends its bounded bootstrap over private pipes.
///
/// This accepts an already confined command when launching untrusted code.
/// The transport configures stdio and reaping. Command preparation and OS
/// confinement belong to the caller. The deadline covers startup and all
/// pipe I/O even while a host handler is suspended.
pub async fn spawn_prepared(
    mut command: Command,
    bootstrap: &impl Serialize,
    time_limit: Duration,
) -> io::Result<RendererTransport> {
    let bootstrap = encode_frame(bootstrap, BOOTSTRAP_LIMIT)?;
    let deadline = Instant::now().checked_add(time_limit).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "renderer deadline is too large",
        )
    })?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().expect("piped renderer stdin");
    let stdout = child.stdout.take().expect("piped renderer stdout");
    let stderr = child.stderr.take().expect("piped renderer stderr");
    let stop = CancellationToken::new();
    let process = RendererProcess {
        supervisor: tokio::spawn(supervise(child, stderr, stop.clone(), deadline)),
        stop: stop.clone(),
        cancel_on_drop: stop.clone().drop_guard(),
    };
    let mut writer = RendererWriter {
        stdin,
        stop: stop.clone(),
    };
    if let Err(error) = writer.write(&bootstrap).await {
        process.cancel();
        let detail = match process.wait().await {
            Ok(exit) => exit.stderr,
            Err(cleanup) => format!("renderer cleanup failed: {cleanup}"),
        };
        return Err(io::Error::new(
            error.kind(),
            format!("cannot write renderer bootstrap: {error}\n{detail}"),
        ));
    }
    Ok(RendererTransport {
        process,
        writer,
        reader: RendererReader {
            stdout: BufReader::new(stdout),
            partial: Vec::new(),
            stop,
        },
    })
}

fn session_stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "renderer session is stopped")
}

async fn supervise(
    mut child: Child,
    stderr: impl AsyncRead + Send + Unpin + 'static,
    stop: CancellationToken,
    deadline: Instant,
) -> io::Result<RendererExit> {
    let retained = Arc::new(Mutex::new(Diagnostics::default()));
    let mut drain = tokio::spawn(drain_stderr(stderr, Arc::clone(&retained)));
    let (status, termination) = tokio::select! {
        biased;
        status = child.wait() => (status, Termination::Exited),
        () = tokio::time::sleep_until(deadline) => {
            stop.cancel();
            (kill_and_reap(&mut child).await, Termination::TimedOut)
        }
        () = stop.cancelled() => (kill_and_reap(&mut child).await, Termination::Cancelled),
    };

    // A wrapper's descendant may keep stderr open after the direct process exits.
    // Never wait indefinitely for it, and preserve the bytes already drained.
    let drained = tokio::time::timeout(STDERR_DRAIN_LIMIT, &mut drain).await;
    if drained.is_err() {
        drain.abort();
    }
    let retained = retained.lock().expect("renderer diagnostics");
    let stderr = String::from_utf8_lossy(&retained.bytes);
    Ok(RendererExit {
        status: status?,
        termination,
        stderr: crate::terminal::block(&crate::redact::text(&stderr)),
        stderr_truncated: retained.truncated || !matches!(drained, Ok(Ok(()))),
    })
}

async fn kill_and_reap(child: &mut Child) -> io::Result<ExitStatus> {
    child.kill().await?;
    child.wait().await
}

#[derive(Default)]
struct Diagnostics {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn drain_stderr(mut stderr: impl AsyncRead + Unpin, retained: Arc<Mutex<Diagnostics>>) {
    let mut buffer = [0; 4096];
    while let Ok(size) = stderr.read(&mut buffer).await {
        if size == 0 {
            return;
        }
        let mut retained = retained.lock().expect("renderer diagnostics");
        let keep = size.min(STDERR_LIMIT - retained.bytes.len());
        retained.bytes.extend_from_slice(&buffer[..keep]);
        retained.truncated |= keep < size;
    }
}

/// A JSON serialization sink that reserves space only for bytes below the frame limit.
struct FrameBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer output frame exceeds its byte limit",
            ));
        }
        if bytes.iter().any(|byte| matches!(*byte, b'\n' | b'\r')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer output contains a line delimiter",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_frame(message: &impl Serialize, limit: usize) -> io::Result<Vec<u8>> {
    let mut frame = FrameBuffer {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut frame, message)?;
    frame.bytes.push(b'\n');
    Ok(frame.bytes)
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    partial: &mut Vec<u8>,
    limit: usize,
) -> io::Result<Option<String>> {
    // The limit is the JSON payload size. Allow one extra byte for its LF.
    reader
        .take((limit + 1 - partial.len()) as u64)
        .read_until(b'\n', partial)
        .await?;
    if partial.is_empty() {
        return Ok(None);
    }
    if partial.last() == Some(&b'\n') {
        partial.pop();
    }
    if partial.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer input frame exceeds its byte limit",
        ));
    }
    if partial.contains(&b'\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer input contains a carriage return",
        ));
    }
    let text = String::from_utf8(std::mem::take(partial))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use serde_json::Value;

    #[tokio::test]
    async fn bounds_json_frames_before_decoding_and_accepts_a_final_unterminated_frame() {
        let mut partial = Vec::new();
        let mut reader = BufReader::new("\"🧪\"\n0".as_bytes());
        assert_eq!(
            read_frame(&mut reader, &mut partial, 6)
                .await
                .expect("read a UTF-8 frame at the byte limit"),
            Some("\"🧪\"".into())
        );
        assert_eq!(
            read_frame(&mut reader, &mut partial, 6)
                .await
                .expect("read the final frame without a newline"),
            Some("0".into())
        );
        assert_eq!(
            read_frame(&mut reader, &mut partial, 6)
                .await
                .expect("read EOF after the final frame"),
            None
        );

        for input in ["\"🧪\"\n".as_bytes(), b"\"\xff\"\n", b"0\r\n"] {
            let mut reader = BufReader::new(input);
            assert_eq!(
                read_frame(&mut reader, &mut partial, 5)
                    .await
                    .expect_err("reject invalid renderer frames")
                    .kind(),
                io::ErrorKind::InvalidData,
            );
            partial.clear();
        }
        assert_eq!(
            encode_frame(&"🧪", 6)
                .expect("encode a frame at the byte limit")
                .as_slice(),
            "\"🧪\"\n".as_bytes()
        );
        assert_eq!(
            encode_frame(&"🧪", 5)
                .expect_err("reject a frame beyond the byte limit")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn drains_and_retains_only_bounded_stderr() {
        let retained = Arc::new(Mutex::new(Diagnostics::default()));
        let bytes = vec![b'x'; STDERR_LIMIT * 2];
        drain_stderr(bytes.as_slice(), Arc::clone(&retained)).await;
        let retained = retained.lock().expect("read retained stderr diagnostics");
        assert_eq!(retained.bytes.len(), STDERR_LIMIT);
        assert!(retained.truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn redacts_captured_diagnostics_from_the_prepared_command() {
        let secret = "renderer-fixture-credential";
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "read -r bootstrap && printf 'DB_PASSWORD=%s\nreported diagnostic\n' \"$1\" >&2",
            "renderer-fixture",
            secret,
        ]);
        let transport = spawn_prepared(command, &Value::Null, Duration::from_secs(3))
            .await
            .expect("start diagnostic fixture");
        let exit = transport.process.wait().await.expect("reap fixture child");
        assert!(exit.status.success());
        assert!(!exit.stderr.contains(secret));
        assert!(exit.stderr.contains("reported diagnostic"));
        assert!(!exit.stderr_truncated);
    }

    #[cfg(unix)]
    async fn waiting_child(time_limit: Duration) -> RendererTransport {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "read -r bootstrap && printf '0\n' && read -r reply"]);
        let mut transport = spawn_prepared(command, &Value::Null, time_limit)
            .await
            .expect("start fixture child");
        assert_eq!(
            transport
                .reader
                .receive()
                .await
                .expect("read the fixture child's ready frame")
                .as_deref(),
            Some("0")
        );
        transport
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deadline_reaps_a_child_blocked_on_its_pipe() {
        let transport = waiting_child(Duration::from_secs(1)).await;
        let exit = tokio::time::timeout(Duration::from_secs(3), transport.process.wait())
            .await
            .expect("watchdog completed")
            .expect("reaped");
        assert_eq!(exit.termination, Termination::TimedOut);
        assert!(!exit.status.success());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_lifetime_guard_reaps_a_child_without_waiting_for_the_deadline() {
        let transport = waiting_child(Duration::from_secs(60)).await;
        let RendererProcess {
            cancel_on_drop,
            supervisor,
            ..
        } = transport.process;
        drop(cancel_on_drop);
        let exit = tokio::time::timeout(Duration::from_secs(3), supervisor)
            .await
            .expect("cancellation completed")
            .expect("supervisor")
            .expect("reaped");
        assert_eq!(exit.termination, Termination::Cancelled);
        assert!(!exit.status.success());
    }
}
