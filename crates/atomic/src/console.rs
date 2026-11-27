// SPDX-License-Identifier: Apache-2.0

//! The local console: the pages built from `console/` and embedded in this
//! binary, served from atomic's own process on a loopback address only.
//!
//! Every response carries a Content-Security-Policy that allows only the
//! console's own scripts, styles, fonts and images, with no inline script or
//! style, no frame ancestor and no referrer. A request whose `Host` is not
//! the address the console is bound to (or `localhost` at its port) is
//! refused, so a page on another site whose name an attacker points at this
//! machine (DNS rebinding) reads nothing. Only `GET` and `HEAD` are served;
//! a path names one embedded file or nothing: no directory is listed and
//! nothing outside the embedded set is read. `/api/v0` is where the read API
//! will be; until then it answers 404.

use crate::failure::Failure;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use include_dir::{Dir, include_dir};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// The pages, built by `console/tools/build.mjs` and committed.
static ASSETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/console");

/// Where the console listens unless `--console-addr` says otherwise.
pub const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7357);

/// What every response says the page may load and do: its own files only,
/// never an inline script or style, never inside another page's frame.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
     style-src 'self'; img-src 'self'; font-src 'self'; connect-src 'self'; \
     object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// The address the console is bound to, which a request's `Host` must name.
#[derive(Clone, Copy, Debug)]
struct Bound(SocketAddr);

/// A console listening on a loopback address, not yet serving.
pub struct Console {
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
}

impl Console {
    /// Bind the console to `addr`, which must be a loopback address.
    pub fn bind(addr: SocketAddr) -> anyhow::Result<Self> {
        if !addr.ip().is_loopback() {
            return Err(Failure::new(
                "console.addr_not_loopback",
                format!(
                    "the console address {addr} is not a loopback address: the console is \
                     served to this machine only"
                ),
                "give --console-addr a loopback address, such as 127.0.0.1:7357",
            )
            .into());
        }
        let listener = std::net::TcpListener::bind(addr).map_err(|e| {
            let anyhow_error: anyhow::Error = if e.kind() == std::io::ErrorKind::AddrInUse {
                Failure::new(
                    "console.addr_in_use",
                    format!("the console address {addr} is in use by another program"),
                    "pick another port with --console-addr 127.0.0.1:<port>, or start without \
                     the console with --no-console",
                )
                .into()
            } else {
                Failure::new(
                    "console.bind",
                    format!("the console cannot listen on {addr}: {e}"),
                    "pick another address with --console-addr 127.0.0.1:<port>, or start \
                     without the console with --no-console",
                )
                .into()
            };
            anyhow_error
        })?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        Ok(Self { listener, addr })
    }

    /// The URL a browser opens it at.
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Serve it on the current runtime until the task is aborted.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        let app = router(Bound(self.addr));
        tokio::spawn(async move {
            if let Err(e) = axum::serve(self.listener, app).await {
                atomic_core::log_line!("atomic: the console stopped: {e}");
            }
        })
    }
}

/// The console's routes: the API under `/api/v0`, the pages elsewhere, every
/// request checked for its `Host` and every response given the security
/// headers.
fn router(bound: Bound) -> Router {
    Router::new()
        .nest("/api/v0", api())
        .fallback(page)
        .layer(middleware::from_fn_with_state(bound, guard))
        .layer(middleware::from_fn(secure))
}

/// The read API, not built yet: every path under it answers 404.
fn api() -> Router {
    Router::new().fallback(|| async { (StatusCode::NOT_FOUND, "no such API endpoint\n") })
}

/// Refuse a request this console must not answer: one whose `Host` is not
/// the console's own address, or that is neither `GET` nor `HEAD`.
async fn guard(State(bound): State<Bound>, request: Request, next: Next) -> Response {
    if !host_is_ours(request.headers(), bound.0) {
        return (
            StatusCode::FORBIDDEN,
            "refused: the console answers only requests addressed to its own loopback address\n",
        )
            .into_response();
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "the console serves GET and HEAD only\n",
        )
            .into_response();
    }
    next.run(request).await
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
    let port = bound.port();
    let ip = match bound.ip() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    host == format!("{ip}:{port}") || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

/// Give every response the console's security headers.
async fn secure(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CACHE_CONTROL, "no-cache"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// One embedded page or file, or 404.
async fn page(request: Request) -> Response {
    let path = request.uri().path();
    match lookup(path) {
        Found::File(contents, content_type) => {
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(contents)
            };
            ([(header::CONTENT_TYPE, content_type)], body).into_response()
        }
        Found::Directory => (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, format!("{path}/"))],
        )
            .into_response(),
        Found::Nothing => (StatusCode::NOT_FOUND, "not found\n").into_response(),
    }
}

/// What a request path names.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// An embedded file, with its content type.
    File(&'static [u8], &'static str),
    /// A page's directory, asked for without its trailing slash.
    Directory,
    /// Nothing the console serves.
    Nothing,
}

/// The embedded file `path` names. A path is made only of plain segments of
/// the characters the built file names use: an empty, `.` or `..` segment,
/// percent-encoding, a backslash or any other character names nothing, so
/// one file has one path. A path ending in `/` names that directory's
/// `index.html`.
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
    if let Some(found) = ASSETS.get_file(&name) {
        return match content_type(&name) {
            Some(content_type) => Found::File(found.contents(), content_type),
            None => Found::Nothing,
        };
    }
    if !page && ASSETS.get_file(format!("{name}/index.html")).is_some() {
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
    fn every_embedded_file_is_served_at_its_path_with_its_type() {
        let files = embedded();
        assert!(
            files.len() > 20,
            "only {} console files are embedded",
            files.len()
        );
        for file in files {
            let path = file.path().to_str().expect("a file name in UTF-8");
            let Found::File(contents, _) = lookup(&format!("/{path}")) else {
                panic!("{path} is embedded but not served");
            };
            assert_eq!(contents, file.contents(), "{path}");
        }
        assert!(matches!(
            lookup("/"),
            Found::File(_, "text/html; charset=utf-8")
        ));
        assert!(matches!(lookup("/runs/"), Found::File(..)));
        assert_eq!(lookup("/runs"), Found::Directory);
    }

    #[test]
    fn a_path_names_one_embedded_file_or_nothing() {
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
            "/%2e%2e/index.html",
            "/index.html%00",
            "/_astro\\x.js",
            "/_astro/",
            "/nothing/",
            "/nothing",
            "/index.htm",
            "/fleet/",
        ] {
            assert_eq!(lookup(path), Found::Nothing, "{path:?}");
        }
    }

    /// The pages hold nothing the Content-Security-Policy would block: no
    /// inline script or style, no style or event-handler attribute, and no
    /// URL to another host but the namespace names and React's error link,
    /// which nothing fetches.
    #[test]
    fn the_embedded_pages_hold_nothing_the_policy_blocks() {
        let not_fetched = [
            "http://www.w3.org/2000/svg",
            "http://www.w3.org/1998/Math/MathML",
            "http://www.w3.org/1999/xlink",
            "http://www.w3.org/XML/1998/namespace",
            "https://react.dev/errors/",
        ];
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
                assert!(
                    not_fetched.contains(&url) || url.starts_with("http://127.0.0.1:"),
                    "{path} names another host: {url}"
                );
            }
            if !path.ends_with(".html") {
                continue;
            }
            let lower = text.to_ascii_lowercase();
            for (at, _) in lower.match_indices("<script") {
                let tag = &lower[at..at + lower[at..].find('>').expect("a closed tag")];
                assert!(tag.contains(" src="), "{path} has an inline script: {tag}");
            }
            assert!(!lower.contains("<style"), "{path} has an inline style");
            assert!(!lower.contains(" style="), "{path} has a style attribute");
            for handler in [" onclick=", " onload=", " onerror=", " onsubmit="] {
                assert!(!lower.contains(handler), "{path} has {handler}");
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
}
