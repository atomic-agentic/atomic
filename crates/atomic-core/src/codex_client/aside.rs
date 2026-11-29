// SPDX-License-Identifier: Apache-2.0

//! This process's standard error, set aside in a private file while Codex's
//! terminal client draws on the terminal.
//!
//! Descriptor 2 is pointed at a pipe for as long as a [`StderrAside`] lives.
//! A thread of its own reads the pipe and writes each line to the file
//! through [`crate::redact::lines_to`], so every line is redacted, whoever
//! wrote it: atomic's own log lines, which are redacted already, and anything
//! else in the process, such as a panic hook that is not atomic's. Dropping
//! it points descriptor 2 back where it was and says the last lines again
//! there.

#![allow(unsafe_code)]

use anyhow::{Context, bail};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How many of the last lines set aside are said again when it ends.
const SAID_AGAIN: usize = 20;

/// How long the end waits for the lines still in the pipe. A program this
/// process started may hold the pipe open after that; what it writes then
/// is still written to the file, but not said again.
const DRAIN: Duration = Duration::from_secs(2);

/// Longest run of bytes with no line end that is held back before it is
/// written as a line of its own.
const LONGEST_LINE: usize = 64 * 1024;

/// Standard error set aside; see the module's documentation.
pub(super) struct StderrAside {
    /// Descriptor 2 as it was, closed on exec.
    saved: Option<OwnedFd>,
    log: PathBuf,
    /// Lines written to the file so far.
    lines: Arc<AtomicU64>,
    /// Told when the reader has read the pipe to its end.
    drained: std::sync::mpsc::Receiver<()>,
}

impl StderrAside {
    /// Point descriptor 2 at a pipe whose lines go to `log`, made private
    /// and emptied, never through a link. Nothing is changed if `log`
    /// cannot be opened so, or the pipe cannot be made.
    pub(super) fn start(log: &Path) -> anyhow::Result<Self> {
        let file = open_private(log)?;
        let (read, write) = pipe().context("make a pipe")?;
        let saved = dup_cloexec(2).context("keep standard error")?;
        let lines = Arc::new(AtomicU64::new(0));
        let (done, drained) = std::sync::mpsc::channel();
        let counted = Counted {
            file,
            lines: Arc::clone(&lines),
        };
        std::thread::Builder::new()
            .name("atomic-stderr-aside".into())
            .spawn(move || {
                read_lines(std::fs::File::from(read), counted);
                let _ = done.send(());
            })
            .context("start the thread that writes standard error aside")?;
        // `scripts/controls/codex-client-stderr-aside.row` switches this off.
        dup2(write.as_raw_fd(), 2).context("point standard error at the pipe")?;
        // Descriptor 2 is now the pipe's only write end in this process.
        drop(write);
        Ok(Self {
            saved: Some(saved),
            log: log.to_owned(),
            lines,
            drained,
        })
    }
}

impl Drop for StderrAside {
    fn drop(&mut self) {
        let Some(saved) = self.saved.take() else {
            return;
        };
        // Back where it was; this closes the pipe's write end on descriptor 2.
        if let Err(e) = dup2(saved.as_raw_fd(), 2) {
            // Nothing can be said on standard error, which is still the
            // pipe: the reader writes this to the file.
            crate::log_line!("atomic: cannot put standard error back: {e}");
            return;
        }
        drop(saved);
        let _ = self.drained.recv_timeout(DRAIN);
        let written = self.lines.load(Ordering::SeqCst);
        if written == 0 {
            return;
        }
        crate::redact::Line::new()
            .plain("atomic: while Codex's terminal client was open, this process wrote ")
            .shown(&written.to_string())
            .plain(" line(s) to its standard error, kept in ")
            .shown(&self.log.display().to_string())
            .plain(if written as usize > SAID_AGAIN {
                "; the last of them:"
            } else {
                ":"
            })
            .log();
        let Ok(text) = std::fs::read_to_string(&self.log) else {
            return;
        };
        let all: Vec<&str> = text.lines().collect();
        for line in &all[all.len().saturating_sub(SAID_AGAIN)..] {
            // Redacted as it was written; made safe for a terminal again,
            // which changes nothing that was.
            eprintln!("  {}", crate::terminal::block(line));
        }
    }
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

/// Read `pipe` to its end, writing each line to `out` redacted. A line that
/// cannot be written is lost, never waited on: the pipe is read to its end
/// whatever happens to the file, so that no writer of standard error ever
/// waits on a full pipe.
fn read_lines(mut pipe: std::fs::File, out: Counted) {
    // `scripts/controls/codex-client-stderr-redacted.row` switches this off.
    let mut lines = crate::redact::lines_to(Box::new(out));
    let mut buf = vec![0u8; 8192];
    let mut since_end = 0usize;
    loop {
        let n = match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let chunk = &buf[..n];
        let _ = lines.write_all(chunk);
        since_end = match chunk.iter().rposition(|b| *b == b'\n') {
            Some(at) => chunk.len() - at - 1,
            None => since_end + chunk.len(),
        };
        if since_end > LONGEST_LINE {
            let _ = lines.flush();
            since_end = 0;
        }
    }
    let _ = lines.flush();
}

/// The file the lines go to, counting them; a write that fails is dropped,
/// so that the reader goes on reading.
struct Counted {
    file: std::fs::File,
    lines: Arc<AtomicU64>,
}

impl Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.file.write_all(bytes).is_ok() {
            let ends = bytes.iter().filter(|b| **b == b'\n').count();
            self.lines.fetch_add(ends as u64, Ordering::SeqCst);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.file.flush();
        Ok(())
    }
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
