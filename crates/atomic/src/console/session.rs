// SPDX-License-Identifier: Apache-2.0

//! The console's sessions: what lets the operator's browser, and nothing else
//! on this machine, read the console's API and change anything through it.
//!
//! This is not a sign-in. The person types nothing: atomic prints a link to
//! its own terminal, `http://127.0.0.1:<port>/open/<token>`, whose token is
//! new, random and good once. Opening it exchanges the token for a session
//! cookie (`HttpOnly`, `SameSite=Strict`) and redirects to the console. The
//! token is printed only when atomic's standard error is a terminal, so it
//! is never in a log file; it is never put in the environment, the project
//! or anything else on disk, and this process keeps only its SHA-256.
//!
//! A second `atomic` that finds this process holding the execution lock and
//! serving the console gives its own terminal a link to this console the
//! same way: it makes a token, writes only the token's SHA-256, with this
//! process's token for this taking of the lock, as a file in the project's
//! private state (`console-links/`), which every atom's commands are denied,
//! and prints the link. This process accepts that token once: it removes
//! the file as it exchanges it, and refuses one written for another taking
//! of the lock. Reading the file gives nothing to open the console with,
//! and writing one takes write access to the private state, which holds the
//! store itself.
//!
//! Every request to the API must carry a session; one that changes
//! anything must also come from the console's own origin (`Origin`, and
//! `Sec-Fetch-Site: same-origin` when the browser sends it) and carry the
//! session's CSRF token in `X-Atomic-Csrf`. No response carries a CORS
//! header, so no other site's page can read one.

use atomic_core::state::{LockHolder, ProjectState};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The request header a write carries its session's CSRF token in.
pub const CSRF_HEADER: &str = "x-atomic-csrf";

/// A token's SHA-256: what this process keeps of a link or a session.
type Digest32 = [u8; 32];

fn digest(token: &str) -> Digest32 {
    Sha256::digest(token.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `a == b`, taking as long whatever their first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// A new random token: 32 bytes, as 64 hex digits.
fn fresh() -> anyhow::Result<String> {
    Ok(atomic_core::credential::fresh_secret()?)
}

/// The directory in the project's private state where other processes leave
/// links to the console of the lock's holder.
pub fn links_dir(state: &ProjectState) -> PathBuf {
    state.private_dir().join("console-links")
}

/// Where another process left links to this console: `dir`, for the taking
/// of the lock whose token is `holder`.
#[derive(Debug)]
struct Grants {
    dir: PathBuf,
    holder: String,
}

impl Grants {
    /// Take the link whose token's SHA-256 is `digest`, if a process left
    /// one here for this taking of the lock: only a regular file, holding
    /// this holder's token, that this call removes. Anything else, a file
    /// that cannot be read or removed included, takes nothing.
    fn take(&self, digest: &Digest32) -> bool {
        let file = self.dir.join(hex(digest));
        // A regular file only, not a link to one, nor anything whose kind
        // cannot be read.
        let regular = match std::fs::symlink_metadata(&file) {
            Ok(meta) => meta.is_file(),
            Err(_) => false,
        };
        if !regular {
            return false;
        }
        let said = match std::fs::read_to_string(&file) {
            Ok(said) => said,
            Err(_) => return false,
        };
        // Removed before it is believed: of two requests with the same link,
        // only the one whose removal succeeds opens a session.
        if std::fs::remove_file(&file).is_err() {
            return false;
        }
        same(said.as_bytes(), self.holder.as_bytes())
    }
}

/// The console's sessions, and the links not yet opened.
#[derive(Debug)]
pub struct Sessions {
    /// The session cookie's name: one per port, so two consoles on this
    /// machine do not replace each other's.
    cookie: String,
    /// The SHA-256 of each link this process printed and no browser opened.
    links: Mutex<HashSet<Digest32>>,
    /// Each open session's cookie, by its SHA-256, with its CSRF token.
    open: Mutex<HashMap<Digest32, String>>,
    /// Where other processes leave links to this console, when it is the
    /// recorded console of the lock's holder.
    grants: Option<Grants>,
}

/// What opening a link gave: the cookie to set.
#[derive(Debug)]
pub struct Opened {
    pub set_cookie: String,
}

impl Sessions {
    /// No session yet, for a console on `port`.
    pub fn new(port: u16) -> Self {
        Self {
            cookie: format!("atomic-console-{port}"),
            links: Mutex::new(HashSet::new()),
            open: Mutex::new(HashMap::new()),
            grants: None,
        }
    }

    /// Accept links other processes leave in `state`'s private state for
    /// `holder`, the taking of the lock this process holds. Any a previous
    /// holder left there go first.
    pub fn admit_links(&mut self, state: &ProjectState, holder: &LockHolder) {
        let dir = links_dir(state);
        clear_links(state);
        self.grants = Some(Grants {
            dir,
            holder: holder.token.clone(),
        });
    }

    /// A new link's token, which this process accepts once.
    pub fn link(&self) -> anyhow::Result<String> {
        let token = fresh()?;
        self.links
            .lock()
            .map_err(|_| anyhow::anyhow!("the console's links are unusable"))?
            .insert(digest(&token));
        Ok(token)
    }

    /// Open a session with the link token `token`: one this process printed,
    /// or one another process left for it, not yet opened. Anything else,
    /// a token opened before or never made included, opens none.
    pub fn open(&self, token: &str) -> Option<Opened> {
        let link = digest(token);
        let printed = self.links.lock().ok()?.remove(&link);
        let left = match &self.grants {
            Some(grants) => !printed && grants.take(&link),
            None => false,
        };
        if !printed && !left {
            return None;
        }
        let (session, csrf) = (fresh().ok()?, fresh().ok()?);
        self.open.lock().ok()?.insert(digest(&session), csrf);
        Some(Opened {
            set_cookie: format!(
                "{}={session}; HttpOnly; SameSite=Strict; Path=/",
                self.cookie
            ),
        })
    }

    /// The SHA-256 of the session cookie `headers` carry: exactly one
    /// cookie of this console's. Two, or an unreadable `Cookie` header, give
    /// none.
    fn presented(&self, headers: &axum::http::HeaderMap) -> Option<Digest32> {
        let mut found = None;
        for value in headers.get_all(axum::http::header::COOKIE) {
            let value = value.to_str().ok()?;
            for pair in value.split(';') {
                let Some((name, session)) = pair.trim().split_once('=') else {
                    continue;
                };
                if name == self.cookie {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(session);
                }
            }
        }
        Some(digest(found?))
    }

    /// The CSRF token of the open session `headers` carry, if they carry
    /// one (see [`Self::presented`]).
    pub fn csrf(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let session = self.presented(headers)?;
        self.open.lock().ok()?.get(&session).cloned()
    }

    /// End the open session `headers` carry. Returns the cookie that clears
    /// it in the browser.
    pub fn close(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let session = self.presented(headers)?;
        self.open.lock().ok()?.remove(&session)?;
        Some(format!(
            "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
            self.cookie
        ))
    }

    /// Whether `given`, from a request, is the CSRF token `csrf`.
    pub fn csrf_matches(given: Option<&str>, csrf: &str) -> bool {
        given.is_some_and(|given| same(given.as_bytes(), csrf.as_bytes()))
    }
}

/// Remove the links other processes left for a holder of `state`'s lock.
/// Best effort: a link left behind names a token no later holder has.
pub fn clear_links(state: &ProjectState) {
    let _ = std::fs::remove_dir_all(links_dir(state));
}

/// Leave a link to the console of `holder`, the process holding `state`'s
/// execution lock, in its private state; return the link's token, for this
/// process to print. Only the token's SHA-256 is written, with `holder`'s
/// token for this taking of the lock.
pub fn leave_link(state: &ProjectState, holder: &LockHolder) -> std::io::Result<String> {
    let token = fresh().map_err(std::io::Error::other)?;
    let dir = links_dir(state);
    make_private_dir(&dir)?;
    let file = dir.join(hex(&digest(&token)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&file).and_then(|mut f| {
        use std::io::Write;
        f.write_all(holder.token.as_bytes())
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&file);
        return Err(e);
    }
    Ok(token)
}

/// `dir`, a directory of its owner's alone, made if it is not there; one
/// that is there must be a directory, not a link.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::symlink_metadata(dir)?.is_dir() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "{} is not a directory",
                    dir.display()
                )))
            }
        }
        Err(e) => Err(e),
    }
}

/// Whether a link may be printed: only to a terminal, never to a file or a
/// pipe whose contents another program might read later.
pub fn may_print_link() -> bool {
    std::io::stderr().is_terminal()
}

/// Print, on atomic's own terminal, the link `url` + `open/<token>` that
/// opens the console once; `who` starts the line.
pub fn print_link(who: &str, url: &str, token: &str) {
    // Written as it is, not through redaction, which would take the token
    // for a secret: everything in it is atomic's own, a loopback URL and
    // hex digits.
    eprintln!("{who}: open the console with {url}open/{token} (it opens once, in one browser)");
}

/// Say, where no link may be printed, how to get one.
pub fn say_no_link(who: &str) {
    atomic_core::log_line!(
        "{who}: the console's link is printed on a terminal only; run `atomic` in this project \
         from a terminal for one"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_printed_link_opens_one_session_once() {
        let sessions = Sessions::new(7357);
        let token = sessions.link().expect("a link");
        let opened = sessions.open(&token).expect("the link opens");
        assert!(
            opened
                .set_cookie
                .ends_with("; HttpOnly; SameSite=Strict; Path=/"),
            "{}",
            opened.set_cookie
        );
        assert!(opened.set_cookie.starts_with("atomic-console-7357="));
        assert!(sessions.open(&token).is_none(), "a link opens once");
        assert!(sessions.open(&fresh().expect("a token")).is_none());
    }
}
