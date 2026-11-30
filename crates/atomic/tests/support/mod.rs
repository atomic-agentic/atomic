// SPDX-License-Identifier: Apache-2.0

//! What the sandbox suites share.

use std::process::Command;

/// Fail, naming what is missing, unless Codex's sandbox can start here. On
/// Linux it runs commands under bubblewrap from `PATH`, which needs
/// unprivileged user namespaces and a fresh `/proc`; on macOS under
/// `/usr/bin/sandbox-exec`. A suite that cannot reach its backend fails; it
/// never skips.
pub fn require_sandbox() {
    if cfg!(target_os = "macos") {
        let probe = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1) (allow default)", "/usr/bin/true"])
            .output();
        match probe {
            Ok(out) if out.status.success() => return,
            Ok(out) => panic!(
                "the sandbox tests need macOS's Seatbelt, and sandbox-exec cannot start here: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => panic!("the sandbox tests need /usr/bin/sandbox-exec: {e}"),
        }
    }
    let probe = Command::new("bwrap")
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "true",
        ])
        .output();
    match probe {
        Err(e) => panic!(
            "the sandbox tests need Codex's Linux sandbox, which runs bubblewrap, and `bwrap` \
             cannot be run from PATH: {e}"
        ),
        Ok(out) if !out.status.success() => panic!(
            "the sandbox tests need Codex's Linux sandbox, and bubblewrap cannot start here: {}. \
             It needs unprivileged user namespaces and a fresh /proc: under scripts/dev.sh set \
             ATOMIC_DEV_SANDBOX=on",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Ok(_) => {}
    }
}

/// The descriptors [`plant`] leaves open in the process a command starts:
/// a pipe's read and write ends, a file, a socket, and the pipe's read end
/// again at a high number, none close-on-exec.
#[allow(dead_code)]
pub const PLANTED: [i32; 5] = [600, 601, 602, 603, 900];

/// Leave [`PLANTED`] open in the process `command` starts, as whatever
/// starts atomic may, a CI runner, a shell or an editor: a pipe, a file at
/// `file`, a socket. Returns this process's own ends, to keep until the
/// process has started.
#[allow(dead_code, unsafe_code)]
pub fn plant(command: &mut Command, file: &std::path::Path) -> Vec<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, OwnedFd};
    let (read, write) = std::io::pipe().expect("pipe");
    let file = std::fs::File::create(file).expect("file");
    let (socket, peer) = std::os::unix::net::UnixStream::pair().expect("socket");
    let sources = [
        read.as_raw_fd(),
        write.as_raw_fd(),
        file.as_raw_fd(),
        socket.as_raw_fd(),
        read.as_raw_fd(),
    ];
    // SAFETY: between fork and exec the closure makes only dup2 calls, which
    // are async-signal-safe, and allocates nothing. A descriptor dup2 makes
    // is not close-on-exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, move || {
            for (source, target) in sources.into_iter().zip(PLANTED) {
                if libc::dup2(source, target) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    vec![
        OwnedFd::from(read),
        OwnedFd::from(write),
        OwnedFd::from(file),
        OwnedFd::from(socket),
        OwnedFd::from(peer),
    ]
}

/// Developer tools' credential places among the denied places in the home
/// directory, each with whether it is a directory: tests plant them from
/// this list rather than from atomic's own, so one atomic leaves out is
/// read.
#[allow(dead_code)]
pub const TOOL_SECRET_PLACES: &[(&str, bool)] = &[
    (".config/github-copilot", true),
    (".gemini", true),
    (".config/hub", false),
    (".yarnrc.yml", false),
    (".config/pip/pip.conf", false),
    (".pip/pip.conf", false),
    ("Library/Application Support/pip/pip.conf", false),
    (".bundle/config", false),
    (".config/doctl", true),
    ("Library/Application Support/doctl", true),
    (".wrangler", true),
    (".config/.wrangler", true),
    ("Library/Preferences/.wrangler", true),
    (".ollama/id_ed25519", false),
    (".config/op", true),
    (".op", true),
];

/// git's configuration in the home directory, denied too, as
/// [`TOOL_SECRET_PLACES`] lists it.
#[allow(dead_code)]
pub const GIT_CONFIG_PLACES: &[(&str, bool)] = &[
    (".gitconfig", false),
    (".gitconfig.local", false),
    (".config/git/config", false),
];

/// Plant a canary naming each of `places` under `home`, in the file or, for
/// a directory, in a file inside it, and return the files.
#[allow(dead_code)]
pub fn plant_places(home: &std::path::Path, places: &[(&str, bool)]) -> Vec<std::path::PathBuf> {
    places
        .iter()
        .map(|(path, dir)| {
            let at = home.join(path);
            let file = if *dir { at.join("secret") } else { at };
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("directories");
            std::fs::write(&file, format!("canary-place {path}\n")).expect("canary");
            file
        })
        .collect()
}

/// The browsers' profile and cache directories among
/// [`atomic_core::codex::HOME_SECRETS`]: a browser keeps every site's
/// cookies, the console's session among them, and pages it cached, there.
#[allow(dead_code)]
pub const BROWSER_DIRS: &[&str] = &[
    ".mozilla",
    ".cache/mozilla",
    ".librewolf",
    ".cache/librewolf",
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/google-chrome-unstable",
    ".cache/google-chrome",
    ".cache/google-chrome-beta",
    ".cache/google-chrome-unstable",
    ".config/chromium",
    ".cache/chromium",
    ".config/BraveSoftware",
    ".cache/BraveSoftware",
    ".config/microsoft-edge",
    ".config/microsoft-edge-beta",
    ".config/microsoft-edge-dev",
    ".cache/microsoft-edge",
    ".cache/microsoft-edge-beta",
    ".cache/microsoft-edge-dev",
    ".config/vivaldi",
    ".cache/vivaldi",
    ".config/opera",
    ".cache/opera",
    ".var/app/org.mozilla.firefox",
    ".var/app/io.gitlab.librewolf-community",
    ".var/app/com.google.Chrome",
    ".var/app/org.chromium.Chromium",
    ".var/app/com.brave.Browser",
    ".var/app/com.microsoft.Edge",
    ".var/app/com.vivaldi.Vivaldi",
    ".var/app/com.opera.Opera",
    "snap/firefox",
    "snap/chromium",
    "snap/brave",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Vivaldi",
    "Library/Caches/Google/Chrome",
    "Library/Caches/Chromium",
    "Library/Caches/Firefox",
    "Library/Caches/BraveSoftware",
    "Library/Caches/Microsoft Edge",
    "Library/Caches/Vivaldi",
    "Library/Caches/com.apple.Safari",
    "Library/Cookies",
    "Library/Safari",
    "Library/Containers/com.apple.Safari",
    "AppData/Local/Google/Chrome/User Data",
    "AppData/Local/Chromium/User Data",
    "AppData/Local/BraveSoftware",
    "AppData/Local/Microsoft/Edge/User Data",
    "AppData/Local/Mozilla",
    "AppData/Roaming/Mozilla",
];

/// A socket listening in the directory where Codex keeps its app-servers'
/// sockets, `/tmp/codex-daemon-<uid>` in the canonical `/tmp`, made as
/// Codex makes it when it is not there: what a command must not reach, by
/// path or by connecting. Removed when dropped. Outside any sandbox it
/// answers, which [`DaemonSocket::new`] checks.
#[cfg(unix)]
#[allow(dead_code)]
pub struct DaemonSocket {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    _listener: std::os::unix::net::UnixListener,
}

#[cfg(unix)]
#[allow(dead_code)]
impl DaemonSocket {
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for DaemonSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A [`DaemonSocket`] named for `tag` and this process.
#[cfg(unix)]
#[allow(dead_code)]
pub fn codex_daemon_socket(tag: &str) -> DaemonSocket {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    // SAFETY: geteuid takes no arguments, touches no memory and cannot fail.
    #[allow(unsafe_code)]
    let euid = unsafe { libc::geteuid() };
    let dir = std::fs::canonicalize("/tmp")
        .expect("/tmp")
        .join(format!("codex-daemon-{euid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => panic!("make {}: {e}", dir.display()),
    }
    let meta = std::fs::symlink_metadata(&dir).expect("Codex's socket directory");
    assert!(
        meta.is_dir() && meta.uid() == euid && meta.permissions().mode() & 0o777 == 0o700,
        "{} is not this user's own 0700 directory, as Codex makes it",
        dir.display()
    );
    let path = dir.join(format!("atomic-{tag}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path)
        .unwrap_or_else(|e| panic!("bind {}: {e}", path.display()));
    // The positive control: outside the sandbox the socket answers.
    std::os::unix::net::UnixStream::connect(&path)
        .unwrap_or_else(|e| panic!("{} outside the sandbox: {e}", path.display()));
    DaemonSocket {
        dir,
        path,
        _listener: listener,
    }
}
