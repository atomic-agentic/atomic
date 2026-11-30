// SPDX-License-Identifier: Apache-2.0

//! A command's bridge to its relay, for a command confined under Seatbelt.
//!
//! On Linux a command that declares hosts runs in a network namespace of
//! its own, whose only way out is the sandbox helper's bridge; macOS has
//! neither. There atomic itself runs the bridge: a listener on this
//! machine's loopback interface, one for each command, which the command
//! finds in its proxy variables and which its Seatbelt policy names as the
//! only address it may connect to. The bridge opens a connection to the
//! relay for each one it accepts, sends the command's relay token first, as
//! the sandbox helper's bridge does, and then passes bytes both ways. The
//! token is never in the command's environment.
//!
//! Any local process may connect to a loopback port, so before it passes a
//! connection on, the bridge finds which process holds the other end: one
//! in the process group the command started in, whose socket is connected
//! from that port to the bridge, or none ([`Attribute`]). A connection held
//! by no process of the group, including one of a process that has left
//! it, and one the bridge cannot attribute, because the group is not known
//! yet or a process cannot be read, is closed unanswered. A connection
//! that passes still meets the relay's own checks: its count against the
//! command's limit, and the command's end.
//!
//! The bridge holds at most [`MAX_CONNECTIONS`] connections at once, its
//! share of the command's room among atomic's descriptors, and closes any
//! past that at once.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};

/// The most connections a bridge holds at once: as many as the sandbox
/// helper's bridge on Linux opens for a command.
pub(super) const MAX_CONNECTIONS: usize = super::relay::MAX_CONNECTIONS_PER_COMMAND as usize;

/// How long a connection waits for the command's process group to be
/// known: the backend says it as soon as the command has started, which a
/// command can connect before.
const GROUP_WAIT: Duration = Duration::from_secs(2);

/// Whether a process in process group `group` holds a TCP socket connected
/// from loopback port `peer` to the bridge's port `bridge`. An error is
/// anything that keeps that from being known, and refuses the connection.
pub(super) type Attribute =
    Arc<dyn Fn(u32, u16, u16) -> std::io::Result<bool> + Send + Sync + 'static>;

/// A command's bridge, listening while it is kept.
pub(crate) struct Bridge {
    addr: SocketAddr,
    group: watch::Sender<Option<u32>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge").field("addr", &self.addr).finish()
    }
}

impl Bridge {
    /// Start a bridge to the relay at `relay` for the command whose relay
    /// token is `token`, on the current runtime, admitting connections that
    /// `attribute` finds held in the command's process group.
    pub(super) async fn start(
        relay: SocketAddr,
        token: String,
        attribute: Attribute,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!token.is_empty(), "the command's bridge was given no token");
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let (group, groups) = watch::channel(None);
        let shared = Arc::new(Shared {
            relay,
            token,
            port: addr.port(),
            groups,
            attribute,
            room: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        });
        let accept = tokio::spawn(accept(listener, shared));
        Ok(Self {
            addr,
            group,
            accept,
        })
    }

    /// Where the bridge listens.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The command started in process group `group`: from now on only its
    /// processes' connections are passed on. A later group replaces it, as
    /// when a runner that ended is started again.
    pub(crate) fn started(&self, group: u32) {
        self.group.send_replace(Some(group));
    }
}

struct Shared {
    relay: SocketAddr,
    token: String,
    port: u16,
    groups: watch::Receiver<Option<u32>>,
    attribute: Attribute,
    room: Arc<Semaphore>,
}

/// Accept connections until the bridge is dropped. An accept that fails,
/// as when the process is out of descriptors, leaves the connection
/// waiting, never passed on.
async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let Ok(permit) = shared.room.clone().try_acquire_owned() else {
                    // Past the bridge's share: closed at once.
                    continue;
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    serve(shared, stream, peer).await;
                    drop(permit);
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// The command's process group, waiting [`GROUP_WAIT`] for it at most.
async fn group(shared: &Shared) -> Option<u32> {
    let mut groups = shared.groups.clone();
    let wait = groups.wait_for(Option::is_some);
    match tokio::time::timeout(GROUP_WAIT, wait).await {
        Ok(Ok(group)) => *group,
        _ => None,
    }
}

/// Pass one connection on to the relay, or close it unanswered.
async fn serve(shared: Arc<Shared>, mut client: TcpStream, peer: SocketAddr) {
    // Only this machine's loopback reaches the listener; anything else is
    // not a command's.
    if !peer.ip().is_loopback() {
        return;
    }
    let Some(group) = group(&shared).await else {
        return;
    };
    let attribute = shared.attribute.clone();
    let (peer_port, bridge_port) = (peer.port(), shared.port);
    let held = tokio::task::spawn_blocking(move || attribute(group, peer_port, bridge_port)).await;
    if !matches!(held, Ok(Ok(true))) {
        return;
    }
    let Ok(Ok(mut relay)) =
        tokio::time::timeout(super::CONNECT_TIMEOUT, TcpStream::connect(shared.relay)).await
    else {
        return;
    };
    let mut frame = Vec::new();
    if codex_network_proxy::write_attribution_frame(&mut frame, &shared.token).is_err() {
        return;
    }
    if relay.write_all(&frame).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut relay).await;
}

/// The command's proxy variables, as the proxy prepared them for the relay
/// at `relay`, sent to the bridge at `bridge` instead, and the relay's
/// token, taken out of them: the token stays with the bridge. Refused when
/// no variable names the relay, or one names it in a form this does not
/// rewrite, since the command would then try to reach the relay directly,
/// which its sandbox refuses; and when there is no token.
pub(super) fn bridged_env(
    mut env: std::collections::HashMap<String, String>,
    relay: SocketAddr,
    bridge: SocketAddr,
) -> anyhow::Result<(std::collections::HashMap<String, String>, String)> {
    let token = env
        .remove(codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow::anyhow!("the proxy gave the command no token"))?;
    let (from, to) = (format!("http://{relay}"), format!("http://{bridge}"));
    let mut rewritten = 0;
    for value in env.values_mut() {
        if *value == from {
            value.clone_from(&to);
            rewritten += 1;
        }
    }
    anyhow::ensure!(
        rewritten > 0,
        "the relay is named in none of the command's variables"
    );
    if let Some(key) = env
        .iter()
        .find(|(_, value)| super::names(value, &relay.to_string()))
        .map(|(key, _)| key)
    {
        anyhow::bail!("the relay is named in {key} in a form atomic does not send to its bridge");
    }
    Ok((env, token))
}

/// Which process holds a loopback connection to a bridge, read from the
/// kernel's own tables with libproc.
#[cfg(target_os = "macos")]
pub(super) mod attribution {
    #![allow(unsafe_code)]

    /// `PROC_PIDFDSOCKETINFO`, which `proc_pidfdinfo` answers with a
    /// `struct socket_fdinfo` (`<sys/proc_info.h>`).
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;

    /// The size of `struct socket_fdinfo`: its `proc_fileinfo` (24 bytes)
    /// and its `socket_info`, whose protocol union is as large as its Unix
    /// member (528 bytes) after 240 bytes of the socket's own. A reply of
    /// any other size is not read: the layout below would not be its.
    const SOCKET_FDINFO_SIZE: usize = 792;

    /// Offsets in `struct socket_fdinfo`, all at their natural alignment:
    /// `psi.soi_family` and `psi.soi_kind`, then, in `psi.soi_proto`, an
    /// `in_sockinfo` (the first member of a `tcp_sockinfo` too): its
    /// foreign and local ports, its `insi_vflag`, and the IPv4 address of
    /// its foreign address (`insi_faddr.ina_46.i46a_addr4`).
    const FAMILY: usize = 24 + 160;
    const KIND: usize = 24 + 232;
    const FPORT: usize = 24 + 240;
    const LPORT: usize = FPORT + 4;
    const VFLAG: usize = FPORT + 24;
    const FADDR4: usize = FPORT + 32 + 12;

    /// `SOCKINFO_TCP`, and `INI_IPV4` in `insi_vflag`.
    const SOCKINFO_TCP: i32 = 2;
    const INI_IPV4: u8 = 0x1;

    /// Whether a process in process group `group` holds a TCP socket
    /// connected from loopback port `peer` to 127.0.0.1 port `bridge`. A
    /// process that is gone by the time it is read holds nothing; any
    /// other failure to read one is an error.
    ///
    /// A process id is read before and after its sockets, and it counts
    /// only if it was the same process, by its start time, in `group` both
    /// times: an id the system gave to another process between the two
    /// readings, which cannot be in the group since the group is in a
    /// session of its own, holds nothing.
    pub(in super::super) fn held(group: u32, peer: u16, bridge: u16) -> std::io::Result<bool> {
        for pid in members(group)? {
            let Some(before) = identity(pid)? else {
                continue;
            };
            if before.0 != group {
                continue;
            }
            let Some(fds) = sockets(pid)? else { continue };
            for fd in fds {
                if let Some(info) = socket(pid, fd)?
                    && connects(&info, peer, bridge)
                {
                    return Ok(identity(pid)? == Some(before));
                }
            }
        }
        Ok(false)
    }

    /// Process `pid`'s process group and start time, or `None` if it is
    /// gone.
    fn identity(pid: libc::pid_t) -> std::io::Result<Option<(u32, u64, u64)>> {
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .map_err(std::io::Error::other)?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        // SAFETY: the buffer is a whole proc_bsdinfo, `size` bytes long, which
        // is what PROC_PIDTBSDINFO writes; it returns how many it wrote.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written <= 0 {
            return gone().map(|()| None);
        }
        if written != size {
            return Err(std::io::Error::other(format!(
                "process {pid}'s information came in {written} bytes, not {size}"
            )));
        }
        // SAFETY: zeroed, then wholly written by the kernel; every field is
        // a plain integer.
        let info = unsafe { info.assume_init() };
        Ok(Some((
            info.pbi_pgid,
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        )))
    }

    fn i32_at(info: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes(info[at..at + 4].try_into().expect("four bytes"))
    }

    /// Whether `info`, a `socket_fdinfo`, is a TCP socket over IPv4 from
    /// local port `peer` to 127.0.0.1 port `bridge`. The ports are kept in
    /// network byte order.
    fn connects(info: &[u8], peer: u16, bridge: u16) -> bool {
        let family = i32_at(info, FAMILY);
        let port = |at: usize| u16::from_be(i32_at(info, at) as u16);
        (family == libc::AF_INET || family == libc::AF_INET6)
            && i32_at(info, KIND) == SOCKINFO_TCP
            && info[VFLAG] & INI_IPV4 != 0
            && info[FADDR4..FADDR4 + 4] == [127, 0, 0, 1]
            && port(LPORT) == peer
            && port(FPORT) == bridge
    }

    /// The processes in process group `group`, as libproc lists them.
    fn members(group: u32) -> std::io::Result<Vec<libc::pid_t>> {
        let group = libc::pid_t::try_from(group).map_err(std::io::Error::other)?;
        let mut room = 64usize;
        loop {
            let mut pids: Vec<libc::pid_t> = vec![0; room];
            let bytes = libc::c_int::try_from(room * std::mem::size_of::<libc::pid_t>())
                .map_err(|_| std::io::Error::other("too many processes to list"))?;
            // SAFETY: the buffer holds `bytes` bytes, which is all
            // proc_listpgrppids writes.
            let listed = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
            let Ok(listed) = usize::try_from(listed) else {
                return Err(std::io::Error::last_os_error());
            };
            // A full buffer may have left some out: look again with more.
            if listed < room {
                pids.truncate(listed);
                pids.retain(|p| *p > 0);
                return Ok(pids);
            }
            room *= 4;
        }
    }

    /// Whether the error of the libproc call just made says that the
    /// process, or the descriptor, is no longer there.
    fn gone() -> Result<(), std::io::Error> {
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ESRCH) | Some(libc::EBADF) => Ok(()),
            _ => Err(e),
        }
    }

    /// The socket descriptors process `pid` holds, or `None` if it is gone.
    fn sockets(pid: libc::pid_t) -> std::io::Result<Option<Vec<i32>>> {
        let each = std::mem::size_of::<libc::proc_fdinfo>();
        let mut room = 256usize;
        loop {
            let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(room);
            let bytes = libc::c_int::try_from(room * each)
                .map_err(|_| std::io::Error::other("too many descriptors to list"))?;
            // SAFETY: the buffer has room for `room` entries, `bytes` bytes,
            // which is all PROC_PIDLISTFDS writes; it returns how many bytes
            // it wrote.
            let written = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    bytes,
                )
            };
            let Ok(written) = usize::try_from(written) else {
                return gone().map(|()| None);
            };
            if written == 0 {
                // Every process holds some descriptor, unless it is gone.
                return gone().map(|()| None);
            }
            if written % each != 0 || written > room * each {
                return Err(std::io::Error::other(format!(
                    "process {pid}'s descriptors were listed in {written} bytes"
                )));
            }
            // A full buffer may have left some out: look again with more.
            if written == room * each {
                room *= 4;
                continue;
            }
            // SAFETY: the kernel wrote `written / each` whole entries.
            unsafe { fds.set_len(written / each) };
            return Ok(Some(
                fds.into_iter()
                    .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
                    .map(|f| f.proc_fd)
                    .collect(),
            ));
        }
    }

    /// The `socket_fdinfo` of descriptor `fd` of process `pid`, or `None`
    /// if the descriptor or the process is gone.
    fn socket(pid: libc::pid_t, fd: i32) -> std::io::Result<Option<Vec<u8>>> {
        // Room past the structure's size, eight-byte aligned: the kernel
        // writes no more than its own size, and says how much.
        let mut buffer = vec![0u64; 1024 / 8];
        let bytes = libc::c_int::try_from(buffer.len() * 8).map_err(std::io::Error::other)?;
        // SAFETY: the buffer holds `bytes` bytes; proc_pidfdinfo writes at
        // most that and returns how many it wrote.
        let written = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd,
                PROC_PIDFDSOCKETINFO,
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        };
        let Ok(written) = usize::try_from(written) else {
            return gone().map(|()| None);
        };
        if written == 0 {
            return gone().map(|()| None);
        }
        if written != SOCKET_FDINFO_SIZE {
            return Err(std::io::Error::other(format!(
                "a socket's information came in {written} bytes, not the \
                 {SOCKET_FDINFO_SIZE} atomic reads"
            )));
        }
        // SAFETY: the buffer is `bytes` bytes of plain integers, of which the
        // kernel wrote the first `written`.
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast(), written) };
        Ok(Some(bytes.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Read as _;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// A stand-in for the relay: a listener this test reads.
    fn relay() -> (std::net::TcpListener, SocketAddr) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("relay");
        let addr = listener.local_addr().expect("address");
        (listener, addr)
    }

    /// Whether `relay` was connected to within a short wait, and what came.
    fn relayed(relay: &std::net::TcpListener) -> Option<Vec<u8>> {
        relay.set_nonblocking(true).expect("nonblocking");
        let until = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match relay.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking");
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .expect("timeout");
                    let mut got = vec![0u8; 256];
                    let mut have = 0;
                    while let Ok(n) = stream.read(&mut got[have..]) {
                        if n == 0 {
                            break;
                        }
                        have += n;
                    }
                    got.truncate(have);
                    return Some(got);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() > until {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    /// Connect to the bridge at `addr`, send `bytes`, and return whether the
    /// bridge closed the connection without a byte.
    fn send(addr: SocketAddr, bytes: &[u8]) -> std::net::TcpStream {
        let mut client = std::net::TcpStream::connect(addr).expect("connect");
        std::io::Write::write_all(&mut client, bytes).expect("send");
        client
    }

    fn closed(mut client: std::net::TcpStream) -> bool {
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut byte = [0u8; 1];
        let got = client.read(&mut byte);
        match got {
            Ok(0) => true,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            Ok(_) => false,
        }
    }

    /// A connection the command's group holds reaches the relay, opened with
    /// the command's token, then its own bytes; the attribution is asked
    /// about the command's group, the client's port and the bridge's.
    #[test]
    fn a_connection_of_the_commands_group_reaches_the_relay_with_its_token_first() {
        let rt = runtime();
        let (relay, relay_addr) = relay();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let attribute: Attribute = Arc::new(move |group, peer, port| {
            seen.lock().expect("asked").push((group, peer, port));
            Ok(group == 4242)
        });
        let bridge = rt
            .block_on(Bridge::start(relay_addr, "the-token".into(), attribute))
            .expect("bridge");
        bridge.started(4242);
        let client = send(bridge.addr(), b"GET / HTTP/1.1\r\n");
        let client_port = client.local_addr().expect("client").port();
        let got = relayed(&relay).expect("the relay was reached");
        let mut frame = Vec::new();
        codex_network_proxy::write_attribution_frame(&mut frame, "the-token").expect("frame");
        frame.extend_from_slice(b"GET / HTTP/1.1\r\n");
        assert_eq!(got, frame);
        assert_eq!(
            *asked.lock().expect("asked"),
            [(4242, client_port, bridge.addr().port())]
        );
    }

    /// A connection no process of the command's group holds, and one whose
    /// holder cannot be told, is closed and never reaches the relay.
    #[test]
    fn a_connection_the_group_does_not_hold_or_that_cannot_be_attributed_is_closed() {
        let rt = runtime();
        for attribute in [
            Arc::new(|_, _, _| Ok(false)) as Attribute,
            Arc::new(|_, _, _| Err(std::io::Error::other("unreadable"))) as Attribute,
        ] {
            let (relay, relay_addr) = relay();
            let bridge = rt
                .block_on(Bridge::start(relay_addr, "the-token".into(), attribute))
                .expect("bridge");
            bridge.started(4242);
            let client = send(bridge.addr(), b"GET / HTTP/1.1\r\n");
            assert!(closed(client), "the bridge closed it");
            assert_eq!(relayed(&relay), None, "the relay was never reached");
        }
    }

    /// Until the command's group is known a connection is not attributed:
    /// after a short wait it is closed, unpassed.
    #[test]
    fn a_connection_before_the_commands_group_is_known_is_closed() {
        let rt = runtime();
        let (relay, relay_addr) = relay();
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = asked.clone();
        let attribute: Attribute = Arc::new(move |_, _, _| {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        });
        let bridge = rt
            .block_on(Bridge::start(relay_addr, "the-token".into(), attribute))
            .expect("bridge");
        let client = send(bridge.addr(), b"GET / HTTP/1.1\r\n");
        assert!(closed(client), "the bridge closed it");
        assert_eq!(relayed(&relay), None, "the relay was never reached");
        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// No bridge starts without a token to send.
    #[test]
    fn a_bridge_needs_a_token() {
        let rt = runtime();
        let (_relay, relay_addr) = relay();
        let refused = rt
            .block_on(Bridge::start(
                relay_addr,
                String::new(),
                Arc::new(|_, _, _| Ok(true)),
            ))
            .expect_err("no token");
        assert_eq!(
            refused.to_string(),
            "the command's bridge was given no token"
        );
    }

    fn proxied(relay: SocketAddr) -> HashMap<String, String> {
        HashMap::from([
            ("HTTP_PROXY".to_owned(), format!("http://{relay}")),
            ("https_proxy".to_owned(), format!("http://{relay}")),
            ("NO_PROXY".to_owned(), "localhost".to_owned()),
            (
                codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY.to_owned(),
                "relay-token".to_owned(),
            ),
        ])
    }

    /// The command's variables name the bridge wherever they named the
    /// relay, and lose the token, which comes back to the bridge.
    #[test]
    fn the_commands_variables_name_the_bridge_and_hold_no_token() {
        let relay: SocketAddr = "127.0.0.1:4100".parse().expect("relay");
        let bridge: SocketAddr = "127.0.0.1:4200".parse().expect("bridge");
        let (env, token) = bridged_env(proxied(relay), relay, bridge).expect("bridged");
        assert_eq!(token, "relay-token");
        assert_eq!(env["HTTP_PROXY"], "http://127.0.0.1:4200");
        assert_eq!(env["https_proxy"], "http://127.0.0.1:4200");
        assert_eq!(env["NO_PROXY"], "localhost");
        assert!(!env.contains_key(codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY));
    }

    /// Variables with no token, naming the relay nowhere, or naming it in a
    /// form not rewritten, are refused.
    #[test]
    fn variables_that_would_leave_the_relay_named_or_give_no_token_are_refused() {
        let relay: SocketAddr = "127.0.0.1:4100".parse().expect("relay");
        let bridge: SocketAddr = "127.0.0.1:4200".parse().expect("bridge");
        let mut no_token = proxied(relay);
        no_token.remove(codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY);
        let mut empty_token = proxied(relay);
        empty_token.insert(
            codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY.to_owned(),
            String::new(),
        );
        let mut unnamed = proxied(relay);
        unnamed.retain(|k, _| k == codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY);
        let mut other_form = proxied(relay);
        other_form.insert("ALL_PROXY".to_owned(), format!("socks5h://{relay}"));
        for (env, why) in [
            (no_token, "the proxy gave the command no token"),
            (empty_token, "the proxy gave the command no token"),
            (
                unnamed,
                "the relay is named in none of the command's variables",
            ),
            (
                other_form,
                "the relay is named in ALL_PROXY in a form atomic does not send to its bridge",
            ),
        ] {
            let refused = bridged_env(env, relay, bridge).expect_err(why);
            assert_eq!(refused.to_string(), why);
        }
    }

    /// The kernel's tables, read on macOS: a socket a process of a group
    /// holds, connected to a listener, is found by its port; one this test
    /// process holds is not in that group's; and a port nobody holds is
    /// found nowhere.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_holder_of_a_loopback_connection_is_found_in_its_process_group() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("address").port();
        let mut child = std::process::Command::new("python3")
            .args([
                "-c",
                "import socket, sys, time\n\
                 s = socket.create_connection(('127.0.0.1', int(sys.argv[1])))\n\
                 time.sleep(30)",
                &port.to_string(),
            ])
            .process_group(0)
            .spawn()
            .expect("python3");
        use std::os::unix::process::CommandExt as _;
        let group = child.id();
        let (_theirs, theirs) = listener.accept().expect("the child's connection");
        let ours = std::net::TcpStream::connect(("127.0.0.1", port)).expect("ours");
        let (_ours_accepted, ours_peer) = listener.accept().expect("our connection");
        let found = attribution::held(group, theirs.port(), port);
        let not_ours = attribution::held(group, ours_peer.port(), port);
        let nobody = attribution::held(group, 1, port);
        let _ = child.kill();
        let _ = child.wait();
        drop(ours);
        assert!(found.expect("read the child's group"), "the child's socket");
        assert!(
            !not_ours.expect("read the child's group"),
            "this test's socket"
        );
        assert!(!nobody.expect("read the child's group"), "no socket");
    }
}
