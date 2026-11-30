// SPDX-License-Identifier: Apache-2.0

//! A private worker lifetime channel that survives launchers which close
//! nonstandard descriptors and rebuild the environment. The worker writes its
//! normal diagnostics to stderr. Only its supervisor sends bytes the other way.

use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

pub(super) struct Supervisor(UnixStream);

impl Supervisor {
    /// Send the actual launching process's PID before spawn. Hold the write
    /// half through the memory watch; the other handle reads stderr normally.
    pub(super) fn prepare(command: &mut Command) -> io::Result<(Self, UnixStream)> {
        let (mut supervisor, worker) = UnixStream::pair()?;
        supervisor.write_all(&std::process::id().to_be_bytes())?;
        command.stderr(Stdio::from(OwnedFd::from(worker)));
        let reader = supervisor.try_clone()?;
        Ok((Self(supervisor), reader))
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Wake the worker even if a thread still owns the diagnostic reader.
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

/// Take a private close-on-exec duplicate of the worker's stderr socket and
/// read the PID the supervisor sent before spawn. Refuse a pipe, a terminal,
/// or an incomplete handshake immediately, before executing a worker request.
#[allow(unsafe_code)]
pub fn worker_supervisor() -> io::Result<(UnixStream, libc::pid_t)> {
    // SAFETY: fcntl takes a descriptor number and an integer lower bound.
    // It returns a new owned close-on-exec descriptor, or -1 on error.
    let fd = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful duplicate above transfers its sole ownership here.
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    let mut bytes = [0; 4];
    let mut left = &mut bytes[..];
    while !left.is_empty() {
        // SAFETY: recv writes into this live slice. MSG_DONTWAIT changes
        // only this read; ordinary diagnostic writes remain blocking.
        let n = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                left.as_mut_ptr().cast(),
                left.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worker supervisor closed during startup",
            ));
        }
        left = &mut left[n as usize..];
    }
    let pid = libc::pid_t::try_from(u32::from_be_bytes(bytes))
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("invalid worker supervisor PID"))?;
    Ok((socket, pid))
}
