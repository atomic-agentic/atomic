// SPDX-License-Identifier: Apache-2.0

//! The local console: embedded React pages served on the process's loopback address.
//!
//! Every response carries a Content-Security-Policy that allows only the
//! console's own scripts, styles, fonts and images, with no inline script or
//! style, no frame ancestor and no referrer. A request whose `Host` is not
//! the address the console is bound to (or `localhost` at its port) is
//! refused, so a page on another site whose name an attacker points at this
//! machine (DNS rebinding) reads nothing. That check is not authentication:
//! any program on this machine can still ask. Pages are served to `GET` and
//! `HEAD`, the API to those and `POST`, a link to `GET` only; every other
//! method gets 405. A path names one embedded file, by plain segments only; a page's
//! directory asked for without its trailing slash is redirected to it, and
//! anything else is 404: no directory is listed and nothing outside the
//! embedded set is read.
//!
//! The pages are the same in every copy of atomic and hold no record of the
//! project. What does, the API under `/api/v0`, answers only a browser
//! holding a session that a link atomic printed on its own terminal opened,
//! and a request that changes anything must come from the console's own
//! origin with the session's CSRF token besides (see [`session`]). No
//! response carries a CORS header, and no answer of the API or a link may be
//! stored by the browser (`Cache-Control: no-store`).

mod api;
mod session;
mod web;

use crate::failure::Failure;
use atomic_core::state::{LockHolder, ProjectState};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use include_dir::{Dir, include_dir};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

pub use api::Api;
pub use session::{leave_link, may_print_link, print_link, say_no_link};

/// The sources and dependencies packaged by `console/tools/build.ts`.
static ASSETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/console");

/// Where the console listens unless `--console-addr` says otherwise.
pub const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7357);

/// The variable a test build reads in place of [`DEFAULT_ADDR`], so tests
/// never take the address a person's own atomic listens on. Only a build
/// with crash-test failpoints compiled in, which a release never has (see
/// `scripts/release-package.sh`), reads it.
const TEST_DEFAULT_ADDR: &str = "ATOMIC_TEST_CONSOLE_DEFAULT_ADDR";

/// The address the console takes when none is given: [`DEFAULT_ADDR`], or
/// in a test build the one [`TEST_DEFAULT_ADDR`] names.
pub fn default_addr() -> anyhow::Result<SocketAddr> {
    if !atomic_core::failpoint::armed() {
        return Ok(DEFAULT_ADDR);
    }
    match std::env::var(TEST_DEFAULT_ADDR) {
        Ok(addr) => addr
            .parse()
            .map_err(|e| anyhow::anyhow!("{TEST_DEFAULT_ADDR} is no address: {e}")),
        Err(_) => Ok(DEFAULT_ADDR),
    }
}

/// What every response says the page may load and do: its own files only,
/// never an inline script or style, never inside another page's frame.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
     style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; \
     object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// What every request is answered with: the address the console is bound
/// to, which a request's `Host` must name, and its sessions.
#[derive(Clone, Debug)]
struct Served {
    bound: SocketAddr,
    sessions: Arc<session::Sessions>,
    api: Arc<api::Api>,
}

/// A console listening on a loopback address, not yet serving.
#[derive(Debug)]
pub struct Console {
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
    sessions: Box<session::Sessions>,
}

/// Why the console could not listen where it was asked to.
#[derive(Debug)]
pub enum BindError {
    /// The address is not a loopback address.
    NotLoopback(SocketAddr),
    /// Another program listens there.
    InUse(SocketAddr),
    /// Anything else.
    Other(SocketAddr, std::io::Error),
}

impl BindError {
    /// The failure `atomic serve` reports, naming the flags that change it.
    pub fn failure(&self) -> Failure {
        match self {
            Self::NotLoopback(addr) => Failure::new(
                "console.addr_not_loopback",
                format!(
                    "the console address {addr} is not a loopback address: the console is \
                     served to this machine only"
                ),
                "give --console-addr a loopback address, such as 127.0.0.1:7357",
            ),
            Self::InUse(addr) => Failure::new(
                "console.addr_in_use",
                format!("the console address {addr} is in use by another program"),
                "pick another port with --console-addr 127.0.0.1:<port>, or start without the \
                 console with --no-console",
            ),
            Self::Other(addr, e) => Failure::new(
                "console.bind",
                format!("the console cannot listen on {addr}: {e}"),
                "pick another address with --console-addr 127.0.0.1:<port>, or start without \
                 the console with --no-console",
            ),
        }
    }
}

impl Console {
    /// Bind the console to `addr`, which must be a loopback address.
    pub fn bind(addr: SocketAddr) -> Result<Self, BindError> {
        if !addr.ip().is_loopback() {
            return Err(BindError::NotLoopback(addr));
        }
        let listener = std::net::TcpListener::bind(addr).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                BindError::InUse(addr)
            } else {
                BindError::Other(addr, e)
            }
        })?;
        let other = |e| BindError::Other(addr, e);
        listener.set_nonblocking(true).map_err(other)?;
        let bound = listener.local_addr().map_err(other)?;
        let listener = tokio::net::TcpListener::from_std(listener).map_err(other)?;
        Ok(Self {
            listener,
            addr: bound,
            sessions: Box::new(session::Sessions::new(bound.port())),
        })
    }

    /// The URL a browser opens it at.
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Accept the links that another `atomic` leaves for this console, as
    /// the recorded console of `holder`, the taking of `state`'s execution
    /// lock this process holds. Called before the console is recorded, so
    /// no link left for it is cleared.
    pub fn admit_links(&mut self, state: &ProjectState, holder: &LockHolder) {
        self.sessions.admit_links(state, holder);
    }

    /// Say, as `who`, on atomic's own terminal, the link that opens this
    /// console once; where standard error is no terminal, how to get one.
    pub fn announce_link(&self, who: &str) {
        if !session::may_print_link() {
            session::say_no_link(who);
            return;
        }
        match self.sessions.link() {
            Ok(token) => session::print_link(who, &self.url(), &token),
            Err(e) => atomic_core::log_line!("{who}: warning: no link to the console: {e}"),
        }
    }

    /// Serve it, with `api` answering under `/api/v0`, on the current
    /// runtime until the task is aborted. If it stops serving first,
    /// `recorded`, the record that names it, is removed.
    pub fn spawn(self, api: Api, recorded: Option<ProjectState>) -> tokio::task::JoinHandle<()> {
        let app = router(Served {
            bound: self.addr,
            sessions: Arc::from(self.sessions),
            api: Arc::new(api),
        });
        tokio::spawn(async move {
            let ended = axum::serve(self.listener, app).await;
            if let Some(state) = &recorded {
                unrecord(state);
            }
            match ended {
                Ok(()) => atomic_core::log_line!("atomic: the console stopped"),
                Err(e) => atomic_core::log_line!("atomic: the console stopped: {e}"),
            }
        })
    }
}

/// Record, as the holder of the project's execution lock (`holder`, as it
/// wrote beside the lock), where this process serves the console, for a
/// bare `atomic` that finds the lock held:
/// `{"pid": <pid>, "token": <the lock's token>, "url": "http://127.0.0.1:<port>/"}`
/// in [`ProjectState::console_record_file`]. Taking the lock removed any
/// record before it, so this process serving no console leaves none.
pub fn record(state: &ProjectState, holder: &LockHolder, console: &Console) -> std::io::Result<()> {
    let file = state.console_record_file();
    let text = serde_json::json!({"pid": holder.pid, "token": holder.token, "url": console.url()})
        .to_string();
    let partial = file.with_extension("json.partial");
    let written = std::fs::write(&partial, text).and_then(|()| std::fs::rename(&partial, &file));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// Remove this process's console record, and the links left for its
/// console, as its console stops serving. Best effort: a record or link
/// left behind names a token no later holder has.
pub fn unrecord(state: &ProjectState) {
    let _ = std::fs::remove_file(state.console_record_file());
    session::clear_links(state);
}

/// The console URL the holder of the lock recorded: only a record of that
/// taking of the lock, its token the holder's, whose URL is a loopback
/// console URL. A record that is missing, unreadable, of another
/// holder or of any other shape gives none.
pub fn served_by(state: &ProjectState, holder: &LockHolder) -> Option<String> {
    let text = std::fs::read_to_string(state.console_record_file()).ok()?;
    let record: serde_json::Value = serde_json::from_str(&text).ok()?;
    // The token is new each time the lock is taken, so a record a previous
    // holder left, even one whose pid this holder reuses, is not this one's.
    if record.get("token")?.as_str()? != holder.token {
        return None;
    }
    let url = record.get("url")?.as_str()?;
    let at: SocketAddr = url
        .strip_prefix("http://")?
        .strip_suffix('/')?
        .parse()
        .ok()?;
    if !at.ip().is_loopback() {
        return None;
    }
    Some(url.to_owned())
}

/// The console's routes: the links that open a session, the API under
/// `/api/v0`, the pages elsewhere, every request checked for its `Host` and
/// every response given the security headers.
fn router(served: Served) -> Router {
    Router::new()
        .route("/open/{token}", axum::routing::any(open))
        .route("/api/v0", axum::routing::any(api))
        .route("/api/v0/", axum::routing::any(api))
        .route("/api/v0/{*rest}", axum::routing::any(api))
        .fallback(page)
        .layer(middleware::from_fn_with_state(served.clone(), guard))
        .layer(middleware::from_fn(secure))
        .with_state(served)
}

/// Refuse a request this console must not answer: one whose `Host` is not
/// the console's own address, or that is neither `GET` nor `HEAD` nor a
/// `POST` to the API.
async fn guard(State(served): State<Served>, request: Request, next: Next) -> Response {
    if !host_is_ours(request.headers(), served.bound) {
        return (
            StatusCode::FORBIDDEN,
            "refused: the console answers only requests addressed to its own loopback address\n",
        )
            .into_response();
    }
    let write = request.method() == Method::POST && request.uri().path().starts_with("/api/v0/");
    if !write && request.method() != Method::GET && request.method() != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "the console serves GET and HEAD only, and POST to its API\n",
        )
            .into_response();
    }
    next.run(request).await
}

/// Whether `Sec-Fetch-Site`, if the browser sent it, says the request comes
/// from one of `allowed`; a request with none, as a program's, passes here.
fn fetched_from(headers: &HeaderMap, allowed: &[&str]) -> bool {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    match (sites.next(), sites.next()) {
        (None, _) => true,
        (Some(site), None) => site.to_str().is_ok_and(|site| allowed.contains(&site)),
        (Some(_), Some(_)) => false,
    }
}

/// `GET /open/<token>`: open a session with a link's token and go to the
/// console, or refuse a token opened before or never made. A link followed
/// from another site's page is refused.
async fn open(
    State(served): State<Served>,
    method: Method,
    axum::extract::Path(token): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    // Only a browser opening the link spends it: not a `HEAD` that asks
    // what is there.
    if method != Method::GET {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET")],
            "a link to the console is opened with GET only\n",
        )
            .into_response();
    }
    if !fetched_from(&headers, &["none", "same-origin"]) {
        return (
            StatusCode::FORBIDDEN,
            "refused: a link to the console opens only from atomic's terminal, not from another \
             site\n",
        )
            .into_response();
    }
    match served.sessions.open(&token) {
        Some(opened) => (
            StatusCode::SEE_OTHER,
            [
                (header::SET_COOKIE, opened.set_cookie),
                // The page key in the fragment, which the browser keeps and
                // sends to no server; the page moves it into session storage
                // and takes it out of the address.
                (header::LOCATION, format!("/#k={}", opened.key)),
            ],
        )
            .into_response(),
        None => (
            StatusCode::FORBIDDEN,
            "refused: this link was opened before, or atomic did not make it; run `atomic` in \
             this project from a terminal for a new one\n",
        )
            .into_response(),
    }
}

/// A refusal or an error from the API, as `--json` reports one: status
/// `status`, `{"error": {kind, description, action}}`.
fn api_error(status: StatusCode, failure: &Failure) -> Response {
    json_response(status, &crate::failure::document(failure))
}

/// `value` as a JSON response with `status`.
fn json_response(status: StatusCode, value: &serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

/// The refusal of a request with no open session.
fn no_session() -> Response {
    api_error(
        StatusCode::UNAUTHORIZED,
        &Failure::new(
            "console.no_session",
            "this request carries no open console session",
            "open the console with the link atomic printed on its terminal, or run `atomic` in \
             this project from a terminal for a new one",
        ),
    )
}

/// Whether `Origin` names the console's own origin: exactly one, `http://`
/// and its own address (see [`authority_is_ours`]). A missing, repeated or
/// `null` one does not.
fn origin_is_ours(headers: &HeaderMap, bound: SocketAddr) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let (Some(origin), None) = (origins.next(), origins.next()) else {
        return false;
    };
    origin
        .to_str()
        .ok()
        .and_then(|origin| origin.strip_prefix("http://"))
        .is_some_and(|authority| authority_is_ours(authority, bound))
}

/// Everything under `/api/v0`: refused without an open session, and a
/// `POST` refused unless it comes from the console's own origin with the
/// session's CSRF token.
async fn api(State(served): State<Served>, request: Request) -> Response {
    // The body stays unread until the request has passed every check.
    let (parts, body) = request.into_parts();
    let (method, uri, headers) = (parts.method, parts.uri, parts.headers);
    let headers = &headers;
    let Some(csrf) = served.sessions.csrf(headers) else {
        return no_session();
    };
    // A page key the link's address carried, which the browser recorded,
    // reads the session and exchanges itself for a new one, and nothing else.
    let rotating = matches!(
        (&method, uri.path()),
        (&Method::GET, "/api/v0/session") | (&Method::POST, "/api/v0/session/key")
    );
    if !rotating && !served.sessions.rotated(headers) {
        return no_session();
    }
    let write = method == Method::POST;
    if write {
        let own_origin = origin_is_ours(headers, served.bound);
        let from_its_page = fetched_from(headers, &["same-origin"]);
        if !own_origin || !from_its_page {
            return api_error(
                StatusCode::FORBIDDEN,
                &Failure::new(
                    "console.cross_origin",
                    "a request that changes anything must come from the console's own page",
                    "use the console's page at its own address",
                ),
            );
        }
        let given = headers
            .get(session::CSRF_HEADER)
            .and_then(|v| v.to_str().ok());
        if !session::Sessions::csrf_matches(given, &csrf) {
            return api_error(
                StatusCode::FORBIDDEN,
                &Failure::new(
                    "console.csrf",
                    "a request that changes anything must carry its session's CSRF token",
                    "use the console's page, which sends it",
                ),
            );
        }
    } else if !fetched_from(headers, &["same-origin", "none"]) {
        return api_error(
            StatusCode::FORBIDDEN,
            &Failure::new(
                "console.cross_origin",
                "the console's API answers its own page only",
                "use the console's page at its own address",
            ),
        );
    }
    let path = uri.path().to_owned();
    match (write, path.as_str()) {
        (false, "/api/v0/session") => match api::parameters(uri.query(), &[]) {
            Ok(_) => {
                // Whether this process can decide, and if not why, so the
                // page shows its controls disabled with the reason.
                let decisions = match served.api.decisions_lately() {
                    Ok(()) => serde_json::json!({"available": true}),
                    Err(why) => serde_json::json!({
                        "available": false,
                        "reason": atomic_core::redact::text(&why),
                    }),
                };
                api::polled(
                    headers,
                    &serde_json::json!({"csrf": csrf, "decisions": decisions}),
                )
            }
            Err(refused) => {
                let (status, document) = refused.answer();
                json_response(status, &document)
            }
        },
        (true, "/api/v0/session/key") => match served.sessions.rotate(headers) {
            // The page key the link's address carried, which a browser
            // records in its history, is dead from now on: the page keeps
            // this one, which never was in an address.
            Some(key) => json_response(StatusCode::OK, &serde_json::json!({"key": key})),
            None => no_session(),
        },
        (true, "/api/v0/session/close") => match served.sessions.close(headers) {
            Some(cleared) => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/json".to_owned()),
                    (header::SET_COOKIE, cleared),
                ],
                serde_json::json!({"closed": true}).to_string(),
            )
                .into_response(),
            None => no_session(),
        },
        (false, _) => match served.api.document(&path, uri.query()).await {
            Ok(document) => api::polled(headers, &document),
            Err(refused) => {
                let (status, document) = refused.answer();
                json_response(status, &document)
            }
        },
        (true, _) => match api::decision_target(&path) {
            Ok(Some(target)) => match axum::body::to_bytes(body, api::MAX_BODY).await {
                Err(_) => api_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &Failure::new(
                        "console.too_large",
                        format!("a decision takes at most {} bytes", api::MAX_BODY),
                        "send a shorter comment or answer",
                    ),
                ),
                Ok(body) => match served.api.decide(target, &body).await {
                    Ok(done) => json_response(StatusCode::OK, &done),
                    Err(refused) => {
                        let (status, document) = refused.answer();
                        json_response(status, &document)
                    }
                },
            },
            Ok(None) => (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, "GET, HEAD")],
                "this endpoint is read with GET and HEAD only\n",
            )
                .into_response(),
            Err(refused) => {
                let (status, document) = refused.answer();
                json_response(status, &document)
            }
        },
    }
}

/// Whether `Host` names the console's own address: its IP address, or
/// `localhost`, at its port. A missing, repeated or unreadable `Host` does
/// not.
fn host_is_ours(headers: &HeaderMap, bound: SocketAddr) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    let Ok(host) = host.to_str() else {
        return false;
    };
    authority_is_ours(host, bound)
}

/// Whether `host` (`<host>:<port>`) is the console's own address: its IP
/// address, or `localhost`, at its port.
fn authority_is_ours(host: &str, bound: SocketAddr) -> bool {
    let port = bound.port();
    let ip = match bound.ip() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    host == format!("{ip}:{port}") || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

/// Give every response the console's security headers.
async fn secure(request: Request, next: Next) -> Response {
    let private = holds_records(request.uri().path());
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    // Another site's page may neither load the console's files nor share a
    // browsing context with it, and nothing is served from a stale cache.
    // What the API answers, and a link's answer, are not kept by the
    // browser at all: its cache is on disk.
    let cache = if private { "no-store" } else { "no-cache" };
    for (isolation, value) in [
        ("cross-origin-resource-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cache-control", cache),
    ] {
        headers.insert(isolation, HeaderValue::from_static(value));
    }
    response
}

/// Whether an answer to `path` is the API's or a link's, which no browser
/// keeps.
fn holds_records(path: &str) -> bool {
    if path.starts_with("/open/") {
        return true;
    }
    let Some(rest) = path.strip_prefix("/api/v0") else {
        return false;
    };
    rest.chars().next().unwrap_or('/') == '/'
}

/// One console page or embedded asset, or 404.
async fn page(request: Request) -> Response {
    let path = request.uri().path();
    let head = request.method() == Method::HEAD;
    let answer = |body, kind| {
        (
            [(header::CONTENT_TYPE, kind)],
            if head { Body::empty() } else { body },
        )
            .into_response()
    };
    match lookup(path) {
        Found::Page(route) => match web::page(route).await {
            Ok(html) => answer(Body::from(html), "text/html; charset=utf-8"),
            Err(error) => web_error(&error),
        },
        Found::Module(file) => match web::browser_module(file).await {
            Ok((source, kind)) => answer(Body::from(source), kind),
            Err(error) => web_error(&error),
        },
        Found::File(contents, content_type) => answer(Body::from(contents), content_type),
        Found::Directory => (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, format!("{path}/"))],
        )
            .into_response(),
        Found::Nothing => (StatusCode::NOT_FOUND, "not found\n").into_response(),
    }
}

fn web_error(error: &anyhow::Error) -> Response {
    atomic_core::log_line!("atomic: the console page or module could not be prepared: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "could not prepare the console\n",
    )
        .into_response()
}

/// What a request path names.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    Page(&'static str),
    Module(&'static include_dir::File<'static>),
    /// An embedded file, with its content type.
    File(&'static [u8], &'static str),
    /// A page's directory, asked for without its trailing slash.
    Directory,
    /// Nothing the console serves.
    Nothing,
}

/// The embedded file `path` names. A path is made only of plain segments of
/// the characters the built file names use: an empty, `.` or `..` segment,
/// percent-encoding, a backslash or any other character names nothing, so no
/// spelling of a path aliases another. A path ending in `/` names that
/// directory's `index.html`, which is also served at its own name; a page's
/// directory named without the slash is [`Found::Directory`].
fn lookup(path: &str) -> Found {
    let Some(rest) = path.strip_prefix('/') else {
        return Found::Nothing;
    };
    let page = rest.is_empty() || rest.ends_with('/');
    let name = if page {
        format!("{rest}index.html")
    } else {
        rest.to_owned()
    };
    let plain = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    if !name.split('/').all(plain) {
        return Found::Nothing;
    }
    if let Some(route) = web::routes().iter().find(|route| {
        name.strip_suffix("index.html")
            .is_some_and(|dir| route.strip_prefix('/') == Some(dir))
    }) {
        return Found::Page(route);
    }
    if let Some(file) = web::module_file(&name) {
        return Found::Module(file);
    }
    if name.starts_with("server/") {
        return Found::Nothing;
    }
    if let Some(found) = ASSETS.get_file(&name) {
        return match content_type(&name) {
            Some(content_type) => Found::File(found.contents(), content_type),
            None => Found::Nothing,
        };
    }
    if !page
        && web::routes()
            .iter()
            .any(|route| route.strip_suffix('/') == Some(path))
    {
        return Found::Directory;
    }
    Found::Nothing
}

/// The content type a built file is served with, by its extension; a file
/// of any other kind is not served.
fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every embedded file, by its path under the assets directory.
    fn embedded() -> Vec<&'static include_dir::File<'static>> {
        fn walk(dir: &'static Dir<'static>, out: &mut Vec<&'static include_dir::File<'static>>) {
            out.extend(dir.files());
            for sub in dir.dirs() {
                walk(sub, out);
            }
        }
        let mut out = Vec::new();
        walk(&ASSETS, &mut out);
        out
    }

    #[test]
    fn every_public_embedded_file_is_served_at_its_path() {
        let files = embedded();
        assert!(
            files.len() > 20,
            "only {} console files are embedded",
            files.len()
        );
        for file in files {
            let path = file.path().to_str().expect("a file name in UTF-8");
            let found = lookup(&format!("/{path}"));
            if path.starts_with("server/") {
                assert_eq!(found, Found::Nothing, "{path}");
            } else if path.starts_with("modules/") {
                assert_eq!(found, Found::Module(file), "{path}");
            } else {
                let Found::File(contents, _) = found else {
                    panic!("{path} is embedded but not served");
                };
                assert_eq!(contents, file.contents(), "{path}");
            }
        }
        assert_eq!(lookup("/"), Found::Page("/"));
        assert_eq!(lookup("/runs/"), Found::Page("/runs/"));
        assert_eq!(lookup("/runs/index.html"), Found::Page("/runs/"));
        assert_eq!(lookup("/runs"), Found::Directory);
        assert!(matches!(
            lookup("/modules/vendor/react/jsx-runtime"),
            Found::Module(_)
        ));
    }

    #[test]
    fn a_path_names_one_embedded_file_or_nothing() {
        assert!(matches!(
            lookup("/styles/global.css"),
            Found::File(_, "text/css; charset=utf-8")
        ));
        assert!(matches!(lookup("/modules/App.tsx"), Found::Module(_)));

        for path in [
            "",
            "runs/",
            "/../Cargo.toml",
            "/runs/../index.html",
            "/./index.html",
            "//index.html",
            "/runs//",
            "/runs/./",
            "/runs/.",
            // The embedded file lookup would normalize these aliases.
            "/styles/./global.css",
            "/styles//global.css",
            "/modules/./App.tsx",
            "/%2e%2e/index.html",
            "/index.html%00",
            "/_astro\\x.js",
            "/_astro/",
            "/nothing/",
            "/nothing",
            "/index.htm",
            "/fleet/",
            "/server/react-dom-server.js",
            "/server/routes.json",
            "/modules/server.tsx",
        ] {
            assert_eq!(lookup(path), Found::Nothing, "{path:?}");
        }
    }

    /// Asset URLs are local. The literal namespace names and help links
    /// in the React production sources are compared or printed as text.
    #[test]
    fn embedded_assets_name_only_console_urls() {
        for file in embedded() {
            let path = file.path().display().to_string();
            let Some(text) = file.contents_utf8() else {
                assert!(path.ends_with(".woff2"), "{path} is not text");
                continue;
            };
            for (at, _) in text.match_indices("://") {
                let start = text[..at]
                    .rfind(|c: char| !(c.is_ascii_alphanumeric() || "+.-".contains(c)))
                    .map_or(0, |i| i + 1);
                let end = text[at + 3..]
                    .find(|c: char| c.is_whitespace() || "\"'`<>)\\".contains(c))
                    .map_or(text.len(), |i| at + 3 + i);
                let url = &text[start..end];
                let react_dom = path == "modules/vendor/react-dom-client.js";
                let allowed = match url {
                    "http://www.w3.org/2000/svg" => react_dom || path == "favicon.svg",
                    "http://www.w3.org/1998/Math/MathML"
                    | "http://www.w3.org/1999/xlink"
                    | "http://www.w3.org/XML/1998/namespace" => react_dom,
                    "https://react.dev/errors/" => {
                        react_dom
                            || path == "modules/vendor/react-dom.js"
                            || path == "server/react-dom-server.js"
                    }
                    _ => false,
                };
                assert!(allowed, "{path} names another host: {url}");
            }
        }
    }

    fn headers(host: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for host in host {
            headers.append(header::HOST, HeaderValue::from_str(host).expect("a header"));
        }
        headers
    }

    #[test]
    fn only_the_consoles_own_address_is_its_host() {
        let v4: SocketAddr = "127.0.0.1:7357".parse().expect("an address");
        let v6: SocketAddr = "[::1]:7357".parse().expect("an address");
        assert!(host_is_ours(&headers(&["127.0.0.1:7357"]), v4));
        assert!(host_is_ours(&headers(&["localhost:7357"]), v4));
        assert!(host_is_ours(&headers(&["LOCALHOST:7357"]), v4));
        assert!(host_is_ours(&headers(&["[::1]:7357"]), v6));
        for refused in [
            &[][..],
            &["127.0.0.1"],
            &["127.0.0.1:7358"],
            &["localhost"],
            &["attacker.example:7357"],
            &["127.0.0.1.attacker.example:7357"],
            &["127.0.0.2:7357"],
            &["127.0.0.1:7357", "127.0.0.1:7357"],
        ] {
            assert!(!host_is_ours(&headers(refused), v4), "{refused:?}");
        }
    }

    fn with(name: &str, values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::HeaderName::from_bytes(name.as_bytes()).expect("a name"),
                HeaderValue::from_str(value).expect("a header"),
            );
        }
        headers
    }

    /// The records the Decisions screen's tests read
    /// (`console/tests/fixtures/decisions.json`) are what `atomic gates list
    /// --json --all` and `atomic parks list --json` print: each reads into
    /// the store's own record and writes back the same JSON, no field added
    /// or missing.
    #[test]
    fn the_decisions_screens_fixture_is_in_the_clis_shapes() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../console/tests/fixtures/decisions.json"
        ));
        let doc: serde_json::Value = serde_json::from_str(text).expect("JSON");
        let gates: Vec<atomic_durable::gate::Gate> =
            serde_json::from_value(doc["gates"].clone()).expect("gates as the CLI prints them");
        assert_eq!(serde_json::to_value(&gates).expect("JSON"), doc["gates"]);
        let parks: Vec<atomic_durable::publication::Park> =
            serde_json::from_value(doc["parks"].clone()).expect("parks as the CLI prints them");
        assert_eq!(serde_json::to_value(&parks).expect("JSON"), doc["parks"]);
        // Each kind the screen tells apart is there: approvals and questions
        // waiting, each resolution, and a park.
        let resolutions: Vec<&str> = gates
            .iter()
            .map(|g| match &g.resolution {
                None if g.question.is_some() => "question",
                None => "approval",
                Some(atomic_durable::gate::Resolution::Decided(_)) => "decided",
                Some(atomic_durable::gate::Resolution::Expired { .. }) => "expired",
                Some(atomic_durable::gate::Resolution::Defaulted { .. }) => "defaulted",
            })
            .collect();
        assert_eq!(
            resolutions,
            ["approval", "question", "decided", "expired", "defaulted"]
        );
        assert_eq!(parks.len(), 1);
    }

    #[test]
    fn only_the_consoles_own_origin_writes() {
        let v4: SocketAddr = "127.0.0.1:7357".parse().expect("an address");
        assert!(origin_is_ours(
            &with("origin", &["http://127.0.0.1:7357"]),
            v4
        ));
        assert!(origin_is_ours(
            &with("origin", &["http://localhost:7357"]),
            v4
        ));
        for refused in [
            &[][..],
            &["null"],
            &["127.0.0.1:7357"],
            &["https://127.0.0.1:7357"],
            &["http://127.0.0.1:7358"],
            &["http://127.0.0.1"],
            &["http://127.0.0.1:7357/"],
            &["http://attacker.example:7357"],
            &["http://127.0.0.1:7357", "http://127.0.0.1:7357"],
        ] {
            assert!(!origin_is_ours(&with("origin", refused), v4), "{refused:?}");
        }
    }

    #[test]
    fn a_fetch_from_another_site_is_told_apart() {
        let site = |values: &[&str], allowed: &[&str]| {
            fetched_from(&with("sec-fetch-site", values), allowed)
        };
        assert!(site(&[], &["same-origin"]), "a program sends none");
        assert!(site(&["same-origin"], &["same-origin"]));
        assert!(site(&["none"], &["same-origin", "none"]));
        for refused in [
            &["cross-site"][..],
            &["same-site"],
            &["none"],
            &["Same-Origin"],
            &["same-origin", "same-origin"],
        ] {
            assert!(!site(refused, &["same-origin"]), "{refused:?}");
        }
    }
}
