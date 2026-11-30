// SPDX-License-Identifier: Apache-2.0

//! This process's standard error, set aside in a private file while Codex's
//! terminal client draws on the terminal.
//!
//! Descriptor 2 is pointed at a pipe for as long as a [`ErrorsAside`] lives.
//! A thread of its own reads the pipe, cuts what it reads into lines, and
//! redacts each through [`crate::redact::lines_to`], whoever wrote it:
//! atomic's own log lines, which are redacted already, and anything else in
//! the process, such as a panic hook that is not atomic's. Another thread
//! writes the redacted lines to the file, so a slow file never holds up the
//! pipe: a line that finds that thread too far behind is left out, and
//! counted. Dropping it points descriptor 2 back where it was and says the
//! last lines again there; so does this process's exit, should Codex's
//! client end it while it is open.

#![allow(unsafe_code)]

use anyhow::{Context, bail};
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

/// How many of the last lines set aside are said again when it ends.
const SAID_AGAIN: usize = 20;

/// How much of the end of the file is read to say its last lines again.
const TAIL_BYTES: u64 = 64 * 1024;

/// How long the end waits for the lines still in the pipe. A program this
/// process started may hold the pipe open after that; what it writes then
/// is still written to the file, but not said again.
const DRAIN: Duration = Duration::from_secs(2);

/// Longest line kept. A longer one is left out whole, never cut, so no part
/// of a secret it holds is written apart from the rest; a fixed line says so.
const LONGEST_LINE: usize = 64 * 1024;

/// How many redacted lines may wait for the file before one is left out.
const WAITING_LINES: usize = 1024;

/// What is written in place of a line too long to keep.
const TOO_LONG: &str = "atomic: a line longer than 64 KiB was left out\n";

/// What is written in place of a line whose redaction failed.
const UNREDACTED: &str = "atomic: a line that could not be redacted was left out\n";

/// Descriptor 2 as it was while a [`ErrorsAside`] lives, for the exit
/// handler; -1 otherwise.
static SAVED: AtomicI32 = AtomicI32::new(-1);

/// The file lines go to while a [`ErrorsAside`] lives, for the exit handler.
static LOG: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Set once the writer has written every line the reader read.
static DRAINED: AtomicBool = AtomicBool::new(false);

/// Lines written to the file so far, and lines left out for a file too slow.
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// Standard error set aside; see the module's documentation.
pub(super) struct ErrorsAside {
    /// Descriptor 2 as it was, closed on exec.
    saved: Option<OwnedFd>,
    log: PathBuf,
}

impl ErrorsAside {
    /// Point descriptor 2 at a pipe whose lines go to `log`, made private
    /// and emptied, never through a link. Nothing is changed if `log`
    /// cannot be opened so, or the pipe cannot be made.
    pub(super) fn start(log: &Path) -> anyhow::Result<Self> {
        let file = open_private(log)?;
        let (read, write) = pipe().context("make a pipe")?;
        let saved = dup_cloexec(2).context("keep standard error")?;
        let (lines, waiting) = std::sync::mpsc::sync_channel::<Vec<u8>>(WAITING_LINES);
        DRAINED.store(false, Ordering::SeqCst);
        WRITTEN.store(0, Ordering::SeqCst);
        LEFT_OUT.store(0, Ordering::SeqCst);
        std::thread::Builder::new()
            .name("atomic-stderr-file".into())
            .spawn(move || write_file(file, waiting))
            .context("start the thread that writes standard error's lines")?;
        std::thread::Builder::new()
            .name("atomic-stderr-aside".into())
            .spawn(move || read_lines(std::fs::File::from(read), lines))
            .context("start the thread that reads standard error")?;
        *LOG.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(log.to_owned());
        SAVED.store(saved.as_raw_fd(), Ordering::SeqCst);
        at_exit();
        // `scripts/controls/codex-client-stderr-aside.row` switches this off.
        dup2(write.as_raw_fd(), 2).context("point standard error at the pipe")?;
        // Descriptor 2 is now the pipe's only write end in this process.
        drop(write);
        Ok(Self {
            saved: Some(saved),
            log: log.to_owned(),
        })
    }
}

impl Drop for ErrorsAside {
    fn drop(&mut self) {
        let Some(saved) = self.saved.take() else {
            return;
        };
        SAVED.store(-1, Ordering::SeqCst);
        // Back where it was; this closes the pipe's write end on descriptor 2.
        if let Err(e) = dup2(saved.as_raw_fd(), 2) {
            // Nothing can be said on standard error, which is still the
            // pipe: the reader writes this to the file.
            crate::log_line!("atomic: cannot put standard error back: {e}");
            return;
        }
        drop(saved);
        say_again(&self.log);
    }
}

/// Wait, a while at most, for the lines still in the pipe to reach `log`,
/// then say how many there were and the last of them on standard error.
fn say_again(log: &Path) {
    let until = std::time::Instant::now() + DRAIN;
    while !DRAINED.load(Ordering::SeqCst) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let written = WRITTEN.load(Ordering::SeqCst);
    let left_out = LEFT_OUT.load(Ordering::SeqCst);
    if written == 0 && left_out == 0 {
        return;
    }
    let mut line = crate::redact::Line::new()
        .plain("atomic: while Codex's terminal client was open, this process wrote ")
        .shown(&written.to_string())
        .plain(" line(s) to its standard error, kept in ")
        .shown(&log.display().to_string());
    if left_out > 0 {
        line = line
            .plain(" (and left out ")
            .shown(&left_out.to_string())
            .plain(" that the file could not take in time)");
    }
    line.plain(if written as usize > SAID_AGAIN {
        "; the last of them:"
    } else {
        ":"
    })
    .log();
    let Some(text) = tail(log) else {
        return;
    };
    let all: Vec<&str> = text.lines().collect();
    for line in &all[all.len().saturating_sub(SAID_AGAIN)..] {
        // Redacted as it was written, and redacted and made safe for a
        // terminal again as any log line is, so what the file holds reaches
        // the terminal only through redaction, whoever wrote the file.
        crate::log_line!("  {line}");
    }
}

/// The last whole lines of `log`, read from its last [`TAIL_BYTES`] at most.
fn tail(log: &Path) -> Option<String> {
    let mut file = std::fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    let from = len.saturating_sub(TAIL_BYTES);
    file.seek(std::io::SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // A line cut where the read began is left out.
    let text = match (from > 0, text.find('\n')) {
        (true, Some(at)) => text[at + 1..].to_owned(),
        (true, None) => String::new(),
        (false, _) => text.into_owned(),
    };
    Some(text)
}

/// Register, once, what puts standard error back and says its last lines
/// when this process exits while it is set aside, as Codex's client may end
/// it with `std::process::exit` on an error at its start.
fn at_exit() {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    extern "C" fn put_back() {
        let saved = SAVED.swap(-1, Ordering::SeqCst);
        if saved < 0 {
            return;
        }
        if dup2(saved, 2).is_err() {
            return;
        }
        let log = LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(log) = log {
            say_again(&log);
        }
    }
    REGISTERED.call_once(|| {
        // SAFETY: `put_back` is an `extern "C"` function with no arguments,
        // as atexit takes; it only reads statics and writes to descriptor 2.
        unsafe {
            libc::atexit(put_back);
        }
    });
}

/// The file at `path`, opened for writing, emptied and made `0600`; one
/// that is a link is refused (`O_NOFOLLOW`; std opens it close-on-exec).
fn open_private(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        // `scripts/controls/codex-client-stderr-log-emptied.row` switches this off.
        .truncate(true)
        .mode(0o600)
        // `scripts/controls/codex-client-stderr-log-nofollow.row` switches this off.
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // One made earlier keeps the mode it was made with.
    // `scripts/controls/codex-client-stderr-log-private.row` switches this off.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("make {} private", path.display()))?;
    Ok(file)
}

/// Read `pipe` to its end, cutting it into lines, redacting each and handing
/// it to the writer. It never waits on the writer, and never on its own
/// pipe: a panic of its own writes nothing to standard error, and a line
/// whose redaction panics is left out, with a fixed line in its place.
fn read_lines(mut pipe: std::fs::File, lines: std::sync::mpsc::SyncSender<Vec<u8>>) {
    crate::redact::write_no_panics_on_this_thread();
    let sink = || {
        crate::redact::lines_to(Box::new(Handed {
            lines: lines.clone(),
        }))
    };
    let mut redacting = sink();
    let mut line: Vec<u8> = Vec::new();
    let mut too_long = false;
    let mut buf = vec![0u8; 8192];
    let redact = |redacting: &mut crate::redact::Lines, bytes: &[u8]| {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // `scripts/controls/codex-client-stderr-redacted.row` switches this off.
            let _ = redacting.write_all(bytes);
        }));
        if done.is_err() {
            *redacting = sink();
            let _ = lines.try_send(UNREDACTED.as_bytes().to_vec());
        }
    };
    loop {
        let n = match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &byte in &buf[..n] {
            if too_long {
                if byte == b'\n' {
                    too_long = false;
                }
                continue;
            }
            line.push(byte);
            if byte == b'\n' {
                redact(&mut redacting, &line);
                line.clear();
            } else if line.len() > LONGEST_LINE {
                line.clear();
                too_long = true;
                let _ = lines.try_send(TOO_LONG.as_bytes().to_vec());
            }
        }
    }
    if !line.is_empty() {
        redact(&mut redacting, &line);
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = redacting.flush();
    }));
}

/// Where redacted lines go: handed to the writer, or left out and counted
/// when it is [`WAITING_LINES`] behind.
struct Handed {
    lines: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl Write for Handed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.lines.try_send(bytes.to_vec()).is_err() {
            LEFT_OUT.fetch_add(1, Ordering::SeqCst);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Write each line handed over to `file`, counting them, until the reader
/// is done; then say it has drained.
fn write_file(mut file: std::fs::File, waiting: std::sync::mpsc::Receiver<Vec<u8>>) {
    for line in waiting {
        if file.write_all(&line).is_ok() {
            let ends = line.iter().filter(|b| **b == b'\n').count();
            WRITTEN.fetch_add(ends as u64, Ordering::SeqCst);
        }
    }
    let _ = file.flush();
    DRAINED.store(true, Ordering::SeqCst);
}

/// A pipe, both ends closed on exec: (read, write).
fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [RawFd; 2] = [-1, -1];
    // SAFETY: pipe writes two descriptors it opened into the array given.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both were just opened by pipe, and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&read, &write] {
        // SAFETY: fcntl on a descriptor this function owns.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((read, write))
}

/// A copy of `fd`, closed on exec.
fn dup_cloexec(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: fcntl duplicates a descriptor; the copy is owned by what this
    // returns.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just opened by fcntl, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// Point `to` at what `from` is; retried when a signal interrupts it.
fn dup2(from: RawFd, to: RawFd) -> anyhow::Result<()> {
    loop {
        // SAFETY: dup2 on descriptors this process holds; `to` is
        // descriptor 2, whose old description it closes.
        if unsafe { libc::dup2(from, to) } >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            bail!(e);
        }
    }
}
