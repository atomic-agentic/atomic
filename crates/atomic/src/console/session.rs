// SPDX-License-Identifier: Apache-2.0

//! The console's sessions: what a browser must hold to read the console's
//! API and change anything through it, which a program that reaches the
//! console's port does not get by reaching it.
//!
//! This is not a sign-in. The person types nothing: atomic prints a link to
//! its own terminal, `http://127.0.0.1:<port>/open/<token>`, whose token is
//! new, random, good once and for [`LINK_LIFETIME`] after it is made. Opening
//! it exchanges the token for a session cookie (`HttpOnly`,
//! `SameSite=Strict`), which lapses after [`SESSION_IDLE`] without a request,
//! and redirects to the console. The token is printed only when atomic's
//! standard error is a terminal, never to a pipe or a file; a terminal can
//! still be recorded (`script`, tmux's `pipe-pane`, a container's log under
//! `docker run -t`), which is why a link opens once and lapses. atomic never
//! puts it in the environment, the project or anything else on disk, and
//! this process keeps only its SHA-256.
//!
//! The cookie alone is no session: a browser sends it to every port of
//! `127.0.0.1`, so another server there that the operator opens receives it.
//! The link redirects to `/#k=<page key>`, a fragment no browser sends to a
//! server; the page keeps the key in the tab's session storage, which only
//! the console's own origin can read, and every API request must carry it in
//! [`KEY_HEADER`] beside the cookie. A browser records the address, key and
//! all, in its history, so the page exchanges that key at once for a new one
//! ([`Sessions::rotate`]), and the recorded one opens nothing.
//!
//! What this does not keep out, said in the CLI reference: a browser can keep
//! its cookies and session storage on disk, which on Linux atoms' commands are
//! denied only for the browsers atomic lists; and on macOS an exec atom's
//! commands run unconfined, so they can write a link file.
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
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// The request header a write carries its session's CSRF token in.
pub const CSRF_HEADER: &str = "x-atomic-csrf";

/// The request header every API request carries its session's page key in.
/// The key reaches the browser only in the fragment of the address the link
/// redirects to, which no browser sends to any server; the console's page
/// keeps it in the tab's session storage, which only pages of the console's
/// own origin (its port included) can read, so a server on another port of
/// `127.0.0.1` that the browser sends the cookie to has no key to send with
/// it.
pub const KEY_HEADER: &str = "x-atomic-key";

/// How long a link opens the console after it is made.
pub const LINK_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// How long a session lasts without a request.
pub const SESSION_IDLE: Duration = Duration::from_secs(12 * 60 * 60);

/// The variables a test build reads in place of [`LINK_LIFETIME`] and
/// [`SESSION_IDLE`], in seconds. Only a build with crash-test failpoints
/// compiled in, which a release never has, reads them.
const TEST_LINK_SECS: &str = "ATOMIC_TEST_CONSOLE_LINK_SECS";
const TEST_IDLE_SECS: &str = "ATOMIC_TEST_CONSOLE_IDLE_SECS";

/// How long links and idle sessions last.
#[derive(Clone, Copy, Debug)]
pub struct Lifetimes {
    pub link: Duration,
    pub idle: Duration,
}

impl Lifetimes {
    /// [`LINK_LIFETIME`] and [`SESSION_IDLE`], or in a test build the
    /// seconds its variables give.
    pub fn configured() -> Self {
        let mut lifetimes = Self {
            link: LINK_LIFETIME,
            idle: SESSION_IDLE,
        };
        if atomic_core::failpoint::armed() {
            let secs = |name| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .map(Duration::from_secs)
            };
            if let Some(link) = secs(TEST_LINK_SECS) {
                lifetimes.link = link;
            }
            if let Some(idle) = secs(TEST_IDLE_SECS) {
                lifetimes.idle = idle;
            }
        }
        lifetimes
    }
}

/// Whether what happened at `at` is no older than `lifetime`.
fn fresh(at: Instant, lifetime: Duration) -> bool {
    at.elapsed() <= lifetime
}

/// The time now, in milliseconds since the Unix epoch, as a link file says
/// when it was made.
fn now_millis() -> Option<u128> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis())
}

/// Whether `made`, a link file's time of making, is a time no later than
/// now and no older than `lifetime`. One that cannot be read is not.
fn made_within(made: &str, lifetime: Duration) -> bool {
    let (Ok(made), Some(now)) = (made.parse::<u128>(), now_millis()) else {
        return false;
    };
    now >= made && now - made <= lifetime.as_millis()
}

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
fn fresh_token() -> anyhow::Result<String> {
    Ok(atomic_core::credential::fresh_secret()?)
}

/// The directory in the project's private state where other processes leave
/// links to the console of the lock's holder.
pub fn links_dir(state: &ProjectState) -> PathBuf {
    state.private_dir().join("console-links")
}

/// Where another process left links to this console: `dir`, for the taking
/// of the lock whose token is `holder`, each good for `lifetime` after it is
/// made.
#[derive(Debug)]
struct Grants {
    dir: PathBuf,
    holder: String,
    lifetime: Duration,
}

impl Grants {
    /// Take the link whose token's SHA-256 is `digest`, if a process left
    /// one here for this taking of the lock: only a regular file, holding
    /// this holder's token and a time of making within the link's lifetime,
    /// that this call removes. Anything else, a file that cannot be read or
    /// removed included, takes nothing.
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
        let mut lines = said.lines();
        let (Some(holder), Some(made), None) = (lines.next(), lines.next(), lines.next()) else {
            return false;
        };
        let ours = same(holder.as_bytes(), self.holder.as_bytes());
        let in_time = made_within(made, self.lifetime);
        ours && in_time
    }
}

/// An open session: its CSRF token, and when it was last used.
#[derive(Debug)]
struct Open {
    csrf: String,
    key: String,
    /// Whether the page key the link's address carried, which a browser
    /// records, has been exchanged for one that never was in an address.
    rotated: bool,
    last: Instant,
}

/// The console's sessions, and the links not yet opened.
#[derive(Debug)]
pub struct Sessions {
    /// The session cookie's name: one per port, so two consoles on this
    /// machine do not replace each other's.
    cookie: String,
    /// How long links and idle sessions last.
    lifetimes: Lifetimes,
    /// The SHA-256 of each link this process printed and no browser opened,
    /// with when it was made.
    links: Mutex<HashMap<Digest32, Instant>>,
    /// Each open session's cookie, by its SHA-256.
    open: Mutex<HashMap<Digest32, Open>>,
    /// Where other processes leave links to this console, when it is the
    /// recorded console of the lock's holder.
    grants: Option<Grants>,
}

/// What opening a link gave: the cookie to set.
#[derive(Debug)]
pub struct Opened {
    pub set_cookie: String,
    /// The session's page key, for the fragment of the address the link
    /// redirects to.
    pub key: String,
}

impl Sessions {
    /// No session yet, for a console on `port`, with links and sessions
    /// lasting as [`Lifetimes::configured`] says.
    pub fn new(port: u16) -> Self {
        Self::lasting(port, Lifetimes::configured())
    }

    fn lasting(port: u16, lifetimes: Lifetimes) -> Self {
        Self {
            cookie: format!("atomic-console-{port}"),
            lifetimes,
            links: Mutex::new(HashMap::new()),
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
            lifetime: self.lifetimes.link,
        });
    }

    /// A new link's token, which this process accepts once, within the
    /// link's lifetime. Links that have lapsed go.
    pub fn link(&self) -> anyhow::Result<String> {
        let token = fresh_token()?;
        let lifetime = self.lifetimes.link;
        let mut links = self
            .links
            .lock()
            .map_err(|_| anyhow::anyhow!("the console's links are unusable"))?;
        links.retain(|_, made| fresh(*made, lifetime));
        links.insert(digest(&token), Instant::now());
        Ok(token)
    }

    /// Open a session with the link token `token`: one this process printed,
    /// or one another process left for it, not yet opened. Anything else,
    /// a token opened before or never made included, opens none.
    pub fn open(&self, token: &str) -> Option<Opened> {
        let link = digest(token);
        let made = self.links.lock().ok()?.remove(&link);
        let printed = match made {
            Some(made) => fresh(made, self.lifetimes.link),
            None => false,
        };
        let left = match &self.grants {
            Some(grants) => !printed && grants.take(&link),
            None => false,
        };
        if !printed && !left {
            return None;
        }
        let (session, csrf, key) = (
            fresh_token().ok()?,
            fresh_token().ok()?,
            fresh_token().ok()?,
        );
        let last = Instant::now();
        let page_key = key.clone();
        self.open.lock().ok()?.insert(
            digest(&session),
            Open {
                csrf,
                key,
                rotated: false,
                last,
            },
        );
        Some(Opened {
            set_cookie: format!(
                "{}={session}; HttpOnly; SameSite=Strict; Path=/",
                self.cookie
            ),
            key: page_key,
        })
    }

    /// The SHA-256 of the session cookie `headers` carry: exactly one
    /// cookie of this console's. Two give none. The header is read as bytes,
    /// so another site's cookie of any characters does not stand in the way.
    fn presented(&self, headers: &axum::http::HeaderMap) -> Option<Digest32> {
        let mut found: Option<&[u8]> = None;
        for value in headers.get_all(axum::http::header::COOKIE) {
            for pair in value.as_bytes().split(|b| *b == b';') {
                let pair = pair.trim_ascii();
                let Some(at) = pair.iter().position(|b| *b == b'=') else {
                    continue;
                };
                if &pair[..at] == self.cookie.as_bytes() {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(&pair[at + 1..]);
                }
            }
        }
        Some(Sha256::digest(found?).into())
    }

    /// The open session in `open` that `headers` carry: its cookie (see
    /// [`Self::presented`]) and, in [`KEY_HEADER`], its page key, used
    /// within its idle limit, which this use starts again. Sessions that
    /// have lapsed go. Called with the sessions' lock held, so what is
    /// checked is what the caller then reads or changes.
    fn checked<'a>(
        &self,
        open: &'a mut HashMap<Digest32, Open>,
        headers: &axum::http::HeaderMap,
    ) -> Option<&'a mut Open> {
        let session = self.presented(headers);
        let given = keyed(headers);
        let idle = self.lifetimes.idle;
        open.retain(|_, s| fresh(s.last, idle));
        let found = match session {
            Some(session) => open.get_mut(&session)?,
            None => return None, // the page key alone is no session
        };
        // The cookie alone is no session: a server on another port of this
        // host receives it too. Its page key, which only the console's own
        // pages hold, must come with it.
        if !same(given?, found.key.as_bytes()) {
            return None;
        }
        found.last = Instant::now();
        Some(found)
    }

    /// The CSRF token of the open session `headers` carry (see
    /// [`Self::checked`]), whether or not its page key has been exchanged
    /// yet (see [`Self::rotated`]).
    pub fn csrf(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let mut open = self.open.lock().ok()?;
        Some(self.checked(&mut open, headers)?.csrf.clone())
    }

    /// Whether the open session `headers` carry has exchanged the page key
    /// the link's address carried for a new one. Until it has, the API
    /// answers it only the session itself and that exchange.
    pub fn rotated(&self, headers: &axum::http::HeaderMap) -> bool {
        let Ok(mut open) = self.open.lock() else {
            return false;
        };
        self.checked(&mut open, headers).is_some_and(|s| s.rotated)
    }

    /// Give the open session `headers` carry, with its page key, a new page
    /// key in place of that one, which opens nothing from now on: checked
    /// and changed under one hold of the sessions' lock. The page asks for
    /// one as soon as it has taken the key out of the address the link
    /// redirected to, since a browser records that address.
    pub fn rotate(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let key = fresh_token().ok()?;
        let mut open = self.open.lock().ok()?;
        let found = self.checked(&mut open, headers)?;
        found.key = key.clone();
        found.rotated = true;
        Some(key)
    }

    /// End the open session `headers` carry, with its page key. Returns the
    /// cookie that clears it in the browser.
    pub fn close(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let session = self.presented(headers)?;
        let mut open = self.open.lock().ok()?;
        self.checked(&mut open, headers)?;
        open.remove(&session)?;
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

/// The page key `headers` carry: exactly one [`KEY_HEADER`].
fn keyed(headers: &axum::http::HeaderMap) -> Option<&[u8]> {
    let mut keys = headers.get_all(KEY_HEADER).iter();
    match (keys.next(), keys.next()) {
        (Some(key), None) => Some(key.as_bytes()),
        _ => None,
    }
}

/// Remove the links other processes left for a holder of `state`'s lock.
/// Best effort: a link left behind names a token no later holder has.
pub fn clear_links(state: &ProjectState) {
    let _ = std::fs::remove_dir_all(links_dir(state));
}

/// Leave a link to the console of `holder`, the process holding `state`'s
/// execution lock, in its private state; return the link's token, for this
/// process to print. Only the token's SHA-256 is written, as the file's
/// name, holding `holder`'s token for this taking of the lock and the time
/// it was made.
pub fn leave_link(state: &ProjectState, holder: &LockHolder) -> std::io::Result<String> {
    let token = fresh_token().map_err(std::io::Error::other)?;
    let made = now_millis().ok_or_else(|| std::io::Error::other("the clock is before 1970"))?;
    let dir = links_dir(state);
    make_private_dir(&dir)?;
    let file = dir.join(hex(&digest(&token)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&file).and_then(|mut f| {
        use std::io::Write;
        f.write_all(format!("{}\n{made}\n", holder.token).as_bytes())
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
/// pipe. A terminal can still be recorded, which is why a link opens once
/// and lapses.
pub fn may_print_link() -> bool {
    atomic_core::redact::stderr_is_terminal()
}

/// Print, on atomic's own terminal, the link `url` + `open/<token>` that
/// opens the console once; `who` starts the line.
pub fn print_link(who: &str, url: &str, token: &str) {
    // Written as it is, not through redaction, which would take the token
    // for a secret; atomic_core::redact writes it whole only when it is a
    // loopback console URL and 64 hex digits.
    atomic_core::redact::log_console_link(who, url, token);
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
        assert!(sessions.open(&fresh_token().expect("a token")).is_none());
    }

    fn cookie(sessions: &Sessions, opened: &Opened) -> axum::http::HeaderMap {
        let pair = opened.set_cookie.split(';').next().expect("a cookie");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::COOKIE, pair.parse().expect("a header"));
        headers.insert(KEY_HEADER, opened.key.parse().expect("a header"));
        assert!(pair.starts_with(&sessions.cookie));
        headers
    }

    #[test]
    fn a_link_lapses_and_so_does_an_idle_session() {
        let sessions = Sessions::lasting(
            7357,
            Lifetimes {
                link: Duration::from_millis(300),
                idle: Duration::from_millis(600),
            },
        );
        let late = sessions.link().expect("a link");
        std::thread::sleep(Duration::from_millis(500));
        assert!(sessions.open(&late).is_none(), "a lapsed link opened");
        let opened = sessions
            .open(&sessions.link().expect("a link"))
            .expect("a link in time opens");
        let headers = cookie(&sessions, &opened);
        // Each request starts the idle limit again.
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(250));
            assert!(sessions.csrf(&headers).is_some(), "a session in use lapsed");
        }
        std::thread::sleep(Duration::from_millis(900));
        assert!(sessions.csrf(&headers).is_none(), "an idle session lasted");
        assert!(
            sessions.open.lock().expect("the sessions").is_empty(),
            "not pruned"
        );
    }

    #[test]
    fn a_link_file_holds_its_holder_and_a_time_in_its_lifetime() {
        let lifetime = Duration::from_secs(600);
        let now = now_millis().expect("a clock");
        assert!(made_within(&now.to_string(), lifetime));
        for refused in [
            String::new(),
            "x".to_owned(),
            "-1".to_owned(),
            (now - 601_000).to_string(),
            (now + 60_000).to_string(),
        ] {
            assert!(!made_within(&refused, lifetime), "{refused:?}");
        }
    }
}
