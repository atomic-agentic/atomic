// SPDX-License-Identifier: Apache-2.0

//! A fake npm registry on a loopback port, for tests of
//! `atomic runtimes lock`: it serves each package's packument at
//! `/<name>`, with the publish `time` of each release, and each release's
//! tarball at `/<name>/-/<name>-<version>.tgz`, whose `sha512` integrity the
//! packument gives. It counts the requests it answers.

use sha2::Digest;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// One release: its version, its publish time (RFC 3339, or none) and the
/// files its tarball holds under `package/`.
#[derive(Clone, Debug)]
pub struct Release {
    /// The release's version.
    pub version: String,
    /// When it was published, in RFC 3339, or `None` for no time at all.
    pub time: Option<String>,
    /// Its files' paths and text, under `package/` in its tarball.
    pub files: Vec<(String, String)>,
}

impl Release {
    /// A release of `name` whose `index.js` exports `export`, published at
    /// `time`.
    pub fn commonjs(name: &str, version: &str, time: Option<&str>, export: &str) -> Self {
        Self {
            version: version.to_owned(),
            time: time.map(str::to_owned),
            files: vec![
                (
                    "package.json".to_owned(),
                    format!(r#"{{"name": "{name}", "version": "{version}", "main": "index.js"}}"#),
                ),
                (
                    "index.js".to_owned(),
                    format!("module.exports = {export};\n"),
                ),
            ],
        }
    }
}

/// The registry, serving until it is dropped.
pub struct FakeRegistry {
    port: u16,
    requests: Arc<AtomicUsize>,
    packages: Arc<Mutex<BTreeMap<String, Vec<Release>>>>,
    served: Arc<Mutex<Served>>,
}

/// How the registry answers besides its packages.
#[derive(Default)]
struct Served {
    /// The host its packuments name in tarball URLs; `127.0.0.1` unless set.
    tarball_host: Option<String>,
    /// Paths answered with a redirect to a location.
    redirects: BTreeMap<String, String>,
}

impl FakeRegistry {
    /// Serves `packages`, by name, on a loopback port.
    pub fn start(packages: BTreeMap<String, Vec<Release>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().expect("its address").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let packages = Arc::new(Mutex::new(packages));
        let served = Arc::new(Mutex::new(Served::default()));
        let counted = requests.clone();
        let (held, how) = (packages.clone(), served.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let counted = counted.clone();
                let (held, how) = (held.clone(), how.clone());
                std::thread::spawn(move || {
                    let _ = answer(stream, port, &held, &how, &counted);
                });
            }
        });
        Self {
            port,
            requests,
            packages,
            served,
        }
    }

    /// The registry's URL, as `.npmrc` names it.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// The folder its packages land in under the package cache's `npm/`:
    /// Deno names it by the registry's domain and port, and an IP address
    /// is no domain.
    pub fn cache_folder(&self) -> String {
        self.port.to_string()
    }

    /// How many requests it has answered.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// Name `host` (with the registry's port) in the tarball URLs of the
    /// packuments it serves from now on.
    pub fn tarball_host(&self, host: &str) {
        self.served.lock().expect("served").tarball_host = Some(host.to_owned());
    }

    /// Answer `path` (such as `/aged`) with a redirect to `location`.
    pub fn redirect(&self, path: &str, location: &str) {
        self.served
            .lock()
            .expect("served")
            .redirects
            .insert(path.to_owned(), location.to_owned());
    }

    /// Adds or replaces a package's releases.
    pub fn set(&self, name: &str, releases: Vec<Release>) {
        self.packages
            .lock()
            .expect("packages")
            .insert(name.to_owned(), releases);
    }
}

fn answer(
    stream: std::net::TcpStream,
    port: u16,
    packages: &Mutex<BTreeMap<String, Vec<Release>>>,
    served: &Mutex<Served>,
    requests: &AtomicUsize,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }
    requests.fetch_add(1, Ordering::SeqCst);
    let (tarball_host, redirect) = {
        let served = served.lock().expect("served");
        (
            served
                .tarball_host
                .clone()
                .unwrap_or_else(|| "127.0.0.1".to_owned()),
            served.redirects.get(&path).cloned(),
        )
    };
    if let Some(location) = redirect {
        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        return stream.flush();
    }
    let packages = packages.lock().expect("packages").clone();
    let path = percent_decode(path.trim_start_matches('/'));
    let (status, body, kind) = match path.split_once("/-/") {
        Some((name, file)) => match tarball_for(&packages, name, file) {
            Some(tgz) => ("200 OK", tgz, "application/octet-stream"),
            None => ("404 Not Found", b"{}".to_vec(), "application/json"),
        },
        None => match packages.get(&path) {
            Some(releases) => (
                "200 OK",
                packument(&tarball_host, port, &path, releases).into_bytes(),
                "application/json",
            ),
            None => ("404 Not Found", b"{}".to_vec(), "application/json"),
        },
    };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()
}

fn percent_decode(text: &str) -> String {
    text.replace("%2f", "/")
        .replace("%2F", "/")
        .replace("%40", "@")
}

fn tarball_for(
    packages: &BTreeMap<String, Vec<Release>>,
    name: &str,
    file: &str,
) -> Option<Vec<u8>> {
    let base = name.rsplit('/').next().unwrap_or(name);
    packages.get(name)?.iter().find_map(|release| {
        (file == format!("{base}-{}.tgz", release.version)).then(|| tarball(release))
    })
}

fn packument(host: &str, port: u16, name: &str, releases: &[Release]) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let mut versions = serde_json::Map::new();
    let mut time = serde_json::Map::new();
    for release in releases {
        let integrity = integrity(release);
        versions.insert(
            release.version.clone(),
            serde_json::json!({
                "name": name,
                "version": release.version,
                "dist": {
                    "tarball": format!("http://{host}:{port}/{name}/-/{base}-{}.tgz", release.version),
                    "integrity": integrity,
                },
            }),
        );
        if let Some(published) = &release.time {
            time.insert(release.version.clone(), published.clone().into());
        }
    }
    let latest = releases
        .last()
        .map(|release| release.version.clone())
        .unwrap_or_default();
    serde_json::json!({
        "name": name,
        "dist-tags": { "latest": latest },
        "versions": versions,
        "time": time,
    })
    .to_string()
}

/// The `sha512-` integrity of the release's tarball, as a packument and a
/// lockfile give it.
pub fn integrity(release: &Release) -> String {
    format!("sha512-{}", base64(&sha2::Sha512::digest(tarball(release))))
}

/// The release's files under `package/`, as a gzipped tar: ustar headers,
/// and deflate's stored blocks, which need no compressor.
pub fn tarball(release: &Release) -> Vec<u8> {
    let files: Vec<(String, Vec<u8>)> = release
        .files
        .iter()
        .map(|(name, text)| (format!("package/{name}"), text.as_bytes().to_vec()))
        .collect();
    gzip_stored(&tar(&files))
}

/// `files` (path and bytes) as an uncompressed ustar archive.
pub fn tar(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (path, text) in files {
        let mut header = [0u8; 512];
        header[..path.len()].copy_from_slice(path.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[108..115].copy_from_slice(b"0000000");
        header[116..123].copy_from_slice(b"0000000");
        header[124..135].copy_from_slice(format!("{:011o}", text.len()).as_bytes());
        header[136..147].copy_from_slice(b"00000000000");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(text);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    tar
}

/// `data` gzipped.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    gzip_stored(data)
}

fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let chunks: Vec<&[u8]> = data.chunks(0xffff).collect();
    for (index, chunk) in chunks.iter().enumerate() {
        out.push(u8::from(index + 1 == chunks.len()));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
