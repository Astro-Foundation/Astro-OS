//! BSD sockets: `socket`, `socketpair`, `bind`, `listen`, `accept`, `connect`,
//! `send*`/`recv*`, `shutdown`, `get/setsockopt`, `getsockname`/`getpeername`.
//!
//! * **AF_UNIX** (stream and datagram) is complete inside the kernel, including
//!   `socketpair`, pathname sockets (a file is created at the bound path) and
//!   abstract names. File-descriptor passing (SCM_RIGHTS) is not supported.
//! * **AF_INET** TCP and UDP between local sockets (127.0.0.0/8, 0.0.0.0 or the
//!   machine's own address) also stay in the kernel, so servers and clients on
//!   the same machine work, with `bind`/`listen`/`accept`.
//! * **AF_INET** to other machines goes through the real network stack, which
//!   has a single TCP connection: one external stream socket at a time, client
//!   side only. UDP can be sent to other hosts; received UDP packets cannot be
//!   told apart by port, so they go to whichever external-bound socket asks.
//! * **AF_INET `SOCK_RAW` with `IPPROTO_ICMP`** (what `ping` uses): the program sends ICMP
//!   messages, the kernel adds the IP header, and received ICMP packets (IP header
//!   included) are queued on every raw ICMP socket. Pings to this machine are
//!   answered inside the kernel.
//! * AF_INET6 and other families return `EAFNOSUPPORT`.
//!
//! Descriptors are reference counted like pipes (`dup`, `fork`, `close`).
//! Blocking calls sleep 1 ms at a time, and honour `O_NONBLOCK`, `MSG_DONTWAIT`,
//! `SO_RCVTIMEO`/`SO_SNDTIMEO` and signals (`EINTR`).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{errno, fs_errno, install_fd, monotonic_ns, FdKind, OPEN_FILES};
use crate::sync::IrqMutex;
use crate::{process, scheduler, vmm};

const AF_UNSPEC: u64 = 0;
const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;

const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_RAW: u64 = 3;
const IPPROTO_ICMP: u64 = 1;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;

const MSG_PEEK: u64 = 0x2;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_NOSIGNAL: u64 = 0x4000;

const SOL_SOCKET: u64 = 1;
const SO_REUSEADDR: u64 = 2;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_LINGER: u64 = 13;
const SO_PEERCRED: u64 = 17;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;

const EBADF: i64 = 9;
const EAGAIN: i64 = 11;
const EACCES: i64 = 13;
const EFAULT: i64 = 14;
const EINTR: i64 = 4;
const EINVAL: i64 = 22;
const ENOENT: i64 = 2;
const EPIPE: i64 = 32;
const ENOTSOCK: i64 = 88;
const EDESTADDRREQ: i64 = 89;
const EMSGSIZE: i64 = 90;
const ENOPROTOOPT: i64 = 92;
const EPROTONOSUPPORT: i64 = 93;
const ESOCKTNOSUPPORT: i64 = 94;
const EOPNOTSUPP: i64 = 95;
const EAFNOSUPPORT: i64 = 97;
const EADDRINUSE: i64 = 98;
const EADDRNOTAVAIL: i64 = 99;
const ENETUNREACH: i64 = 101;
const ECONNRESET: i64 = 104;
const ENOBUFS: i64 = 105;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ETIMEDOUT: i64 = 110;
const ECONNREFUSED: i64 = 111;

const STREAM_CAPACITY: usize = 64 * 1024;
const DGRAM_QUEUE: usize = 128;
const MAX_DGRAM: usize = 65507;
const MAX_IO: usize = 4 * 1024 * 1024;
const IOV_MAX: u64 = 1024;
const DEFAULT_BUFFER: i32 = 212_992;

#[derive(Clone, PartialEq, Eq)]
enum Addr {
    /// Pathname (absolute) or abstract name (starts with a NUL byte).
    Unix(Vec<u8>),
    Inet([u8; 4], u16),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Fresh,
    Listening,
    Connected,
}

struct Sock {
    id: u64,
    family: u64,
    ty: u64,
    refs: usize,
    nonblock: bool,
    state: State,
    local: Option<Addr>,
    remote: Option<Addr>,
    /// In-kernel peer of a connected stream (or connected datagram pair).
    peer: Option<u64>,
    /// Connections waiting for `accept` (listening sockets).
    queue: VecDeque<u64>,
    backlog: usize,
    rx: VecDeque<u8>,
    msgs: VecDeque<(Option<Addr>, Vec<u8>)>,
    rights: VecDeque<Vec<super::OpenFile>>,
    /// The peer closed (or shut down) its sending side: reads see end of file.
    eof: bool,
    shut_rd: bool,
    shut_wr: bool,
    /// Uses the real network stack's single TCP connection.
    external: bool,
    rcv_timeout_ms: u64,
    snd_timeout_ms: u64,
    opts: Vec<(u64, u64, i32)>,
}

impl Sock {
    fn new(id: u64, family: u64, ty: u64, nonblock: bool) -> Self {
        Sock {
            id,
            family,
            ty,
            refs: 1,
            nonblock,
            state: State::Fresh,
            local: None,
            remote: None,
            peer: None,
            queue: VecDeque::new(),
            backlog: 0,
            rx: VecDeque::new(),
            msgs: VecDeque::new(),
            rights: VecDeque::new(),
            eof: false,
            shut_rd: false,
            shut_wr: false,
            external: false,
            rcv_timeout_ms: 0,
            snd_timeout_ms: 0,
            opts: Vec::new(),
        }
    }

    fn reuse_addr(&self) -> bool {
        self.opts.iter().any(|&(l, n, v)| l == SOL_SOCKET && n == SO_REUSEADDR && v != 0)
    }
}

static SOCKETS: IrqMutex<Vec<Sock>> = IrqMutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_PORT: AtomicU64 = AtomicU64::new(0);
/// The socket that currently owns the network stack's single TCP connection.
static EXTERNAL_OWNER: IrqMutex<Option<u64>> = IrqMutex::new(None);

fn find(socks: &mut [Sock], id: u64) -> Option<&mut Sock> {
    socks.iter_mut().find(|s| s.id == id)
}

fn sock_id(fd: u64) -> Result<u64, u64> {
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    match files.iter().find(|f| f.pid == pid && f.fd == (fd & 0xFFFF_FFFF)) {
        Some(file) => match file.kind {
            FdKind::Socket(id) => Ok(id),
            _ => Err(errno(ENOTSOCK)),
        },
        None => Err(errno(EBADF)),
    }
}

fn is_local_ip(ip: &[u8; 4]) -> bool {
    ip[0] == 127 || *ip == [0; 4] || *ip == crate::network::config().address
}

fn pick_port(socks: &[Sock], ty: u64) -> u16 {
    for _ in 0..28_000 {
        let port = 32_768 + (NEXT_PORT.fetch_add(1, Ordering::Relaxed) % 28_000) as u16;
        let used = socks
            .iter()
            .any(|s| s.ty == ty && matches!(&s.local, Some(Addr::Inet(_, p)) if *p == port));
        if !used {
            return port;
        }
    }
    0
}

/// Gives an unbound AF_INET socket the loopback address and a free port.
fn autobind_inet(socks: &mut Vec<Sock>, id: u64) {
    let (ty, bound) = match socks.iter().find(|s| s.id == id) {
        Some(s) => (s.ty, s.local.is_some()),
        None => return,
    };
    if bound {
        return;
    }
    let port = pick_port(socks, ty);
    if let Some(s) = find(socks, id) {
        s.local = Some(Addr::Inet([127, 0, 0, 1], port));
    }
}

// ------------------------------------------------------------ addresses

fn read_addr(ptr: u64, len: u64, family: u64) -> Result<Addr, u64> {
    let len = (len & 0xFFFF_FFFF) as usize;
    if len < 2 || len > 4096 {
        return Err(errno(EINVAL));
    }
    let mut raw = alloc::vec![0u8; len.min(128)];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(errno(EFAULT));
    }
    let given = u16::from_le_bytes([raw[0], raw[1]]) as u64;
    if given != family {
        return Err(errno(EAFNOSUPPORT));
    }
    match family {
        AF_UNIX => {
            let body = &raw[2..];
            if body.is_empty() {
                return Err(errno(EINVAL));
            }
            if body[0] == 0 {
                Ok(Addr::Unix(body.to_vec()))
            } else {
                let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                Ok(Addr::Unix(body[..end].to_vec()))
            }
        }
        _ => {
            if len < 8 || raw.len() < 8 {
                return Err(errno(EINVAL));
            }
            Ok(Addr::Inet([raw[4], raw[5], raw[6], raw[7]], u16::from_be_bytes([raw[2], raw[3]])))
        }
    }
}

fn encode_addr(addr: Option<&Addr>, family: u64) -> Vec<u8> {
    match addr {
        Some(Addr::Unix(path)) => {
            let mut bytes = alloc::vec![AF_UNIX as u8, 0];
            bytes.extend_from_slice(path);
            if path.first() != Some(&0) {
                bytes.push(0);
            }
            bytes
        }
        Some(Addr::Inet(ip, port)) => {
            let mut bytes = alloc::vec![0u8; 16];
            bytes[0] = AF_INET as u8;
            bytes[2..4].copy_from_slice(&port.to_be_bytes());
            bytes[4..8].copy_from_slice(ip);
            bytes
        }
        None if family == AF_INET => {
            let mut bytes = alloc::vec![0u8; 16];
            bytes[0] = AF_INET as u8;
            bytes
        }
        None => alloc::vec![AF_UNIX as u8, 0],
    }
}

/// Writes an address to a user buffer and its true length to `len_ptr`.
fn write_addr(ptr: u64, len_ptr: u64, addr: Option<&Addr>, family: u64) -> u64 {
    if ptr == 0 || len_ptr == 0 {
        return 0;
    }
    let mut raw = [0u8; 4];
    if !vmm::copy_from_user(&mut raw, len_ptr) {
        return errno(EFAULT);
    }
    let capacity = u32::from_le_bytes(raw) as usize;
    let bytes = encode_addr(addr, family);
    let count = bytes.len().min(capacity);
    if !vmm::copy_to_user(ptr, &bytes[..count]) || !vmm::copy_to_user(len_ptr, &(bytes.len() as u32).to_le_bytes()) {
        return errno(EFAULT);
    }
    0
}

/// Turns the path of a Unix address into an absolute one.
fn unix_key(path: Vec<u8>) -> Result<Vec<u8>, u64> {
    if path.first() == Some(&0) {
        return Ok(path);
    }
    let text = String::from_utf8(path).map_err(|_| errno(EINVAL))?;
    let resolved = crate::vfs::resolve_path(&text, &process::cwd(scheduler::current_id())).map_err(fs_errno)?;
    Ok(resolved.into_bytes())
}

fn normalize_addr(addr: Addr) -> Result<Addr, u64> {
    match addr {
        Addr::Unix(path) => Ok(Addr::Unix(unix_key(path)?)),
        other => Ok(other),
    }
}

fn is_pathname(path: &[u8]) -> bool {
    path.first().is_some_and(|&b| b != 0)
}

fn addr_matches(bound: &Option<Addr>, target: &Addr) -> bool {
    match (bound, target) {
        (Some(Addr::Unix(a)), Addr::Unix(b)) => a == b,
        (Some(Addr::Inet(_, a)), Addr::Inet(_, b)) => a == b,
        _ => false,
    }
}

// --------------------------------------------------------------- creation

fn map_net_error(error: crate::drivers::e1000::Error) -> u64 {
    use crate::drivers::e1000::Error as E;
    errno(match error {
        E::NoDevice | E::LinkDown => ENETUNREACH,
        E::Busy | E::TxBusy => ENOBUFS,
        E::Timeout | E::ArpTimeout => ETIMEDOUT,
        E::InvalidFrame => EINVAL,
        E::TcpReset => ECONNREFUSED,
        E::TcpNotConnected => ENOTCONN,
    })
}

fn new_socket(family: u64, ty: u64, nonblock: bool) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    SOCKETS.lock().push(Sock::new(id, family, ty, nonblock));
    id
}

pub fn sys_socket(domain: u64, ty: u64, protocol: u64) -> u64 {
    let ty = ty & 0xFFFF_FFFF;
    let domain = domain & 0xFFFF_FFFF;
    let protocol = protocol & 0xFFFF_FFFF;
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return errno(EINVAL);
    }
    let kind = ty & 0xf;
    if domain != AF_UNIX && domain != AF_INET {
        return errno(EAFNOSUPPORT);
    }
    match kind {
        SOCK_STREAM | SOCK_DGRAM => {}
        SOCK_RAW if domain == AF_INET => {}
        3 | 5 | 6 | 10 => return errno(ESOCKTNOSUPPORT),
        _ => return errno(EINVAL),
    }
    let protocol_ok = match (domain, kind, protocol) {
        (AF_INET, SOCK_RAW, p) => p == IPPROTO_ICMP,
        (_, _, 0) => true,
        (AF_INET, SOCK_STREAM, 6) | (AF_INET, SOCK_DGRAM, 17) => true,
        _ => false,
    };
    if !protocol_ok {
        return errno(EPROTONOSUPPORT);
    }
    let id = new_socket(domain, kind, ty & SOCK_NONBLOCK != 0);
    match install_fd(FdKind::Socket(id), true, true, ty & SOCK_CLOEXEC != 0) {
        Ok(fd) => fd,
        Err(error) => {
            drop_ref(id);
            error
        }
    }
}

pub fn sys_socketpair(domain: u64, ty: u64, protocol: u64, sv: u64) -> u64 {
    let ty = ty & 0xFFFF_FFFF;
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return errno(EINVAL);
    }
    if domain & 0xFFFF_FFFF != AF_UNIX {
        return errno(EOPNOTSUPP);
    }
    let kind = ty & 0xf;
    if kind != SOCK_STREAM && kind != SOCK_DGRAM {
        return errno(ESOCKTNOSUPPORT);
    }
    if protocol & 0xFFFF_FFFF != 0 {
        return errno(EPROTONOSUPPORT);
    }
    if !vmm::validate_user_range(sv, 8, true) {
        return errno(EFAULT);
    }
    let nonblock = ty & SOCK_NONBLOCK != 0;
    let a = new_socket(AF_UNIX, kind, nonblock);
    let b = new_socket(AF_UNIX, kind, nonblock);
    {
        let mut socks = SOCKETS.lock();
        for (this, other) in [(a, b), (b, a)] {
            if let Some(s) = find(&mut socks, this) {
                s.state = State::Connected;
                s.peer = Some(other);
            }
        }
    }
    let cloexec = ty & SOCK_CLOEXEC != 0;
    let first = match install_fd(FdKind::Socket(a), true, true, cloexec) {
        Ok(fd) => fd,
        Err(error) => {
            drop_ref(a);
            drop_ref(b);
            return error;
        }
    };
    let second = match install_fd(FdKind::Socket(b), true, true, cloexec) {
        Ok(fd) => fd,
        Err(error) => {
            super::sys_close(first);
            drop_ref(b);
            return error;
        }
    };
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&(first as u32).to_le_bytes());
    out[4..].copy_from_slice(&(second as u32).to_le_bytes());
    if !vmm::copy_to_user(sv, &out) {
        super::sys_close(first);
        super::sys_close(second);
        return errno(EFAULT);
    }
    0
}

// ---------------------------------------------------------- bind / listen

pub fn sys_bind(fd: u64, addr: u64, len: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let (family, ty, bound) = {
        let mut socks = SOCKETS.lock();
        match find(&mut socks, id) {
            Some(s) => (s.family, s.ty, s.local.is_some()),
            None => return errno(EBADF),
        }
    };
    if bound {
        return errno(EINVAL);
    }
    let addr = match read_addr(addr, len, family).and_then(normalize_addr) {
        Ok(a) => a,
        Err(e) => return e,
    };
    match &addr {
        Addr::Unix(path) if is_pathname(path) => {
            let text = String::from_utf8_lossy(path).into_owned();
            if crate::vfs::stat(&text).is_ok() || crate::vfs::readlink(&text).is_ok() {
                return errno(EADDRINUSE);
            }
            if let Err(error) = crate::vfs::create_file(&text) {
                return fs_errno(error);
            }
        }
        Addr::Inet(ip, _) => {
            if !is_local_ip(ip) {
                return errno(EADDRNOTAVAIL);
            }
        }
        _ => {}
    }
    let mut socks = SOCKETS.lock();
    let reuse = find(&mut socks, id).map(|s| s.reuse_addr()).unwrap_or(false);
    let addr = match addr {
        Addr::Inet(ip, 0) => {
            let port = pick_port(&socks, ty);
            if port == 0 {
                return errno(EADDRINUSE);
            }
            Addr::Inet(ip, port)
        }
        other => other,
    };
    let conflict = socks.iter().any(|s| {
        s.id != id
            && s.ty == ty
            && s.family == family
            && s.local.as_ref() == Some(&addr)
            && !(reuse && s.reuse_addr())
            && !matches!(&addr, Addr::Unix(p) if is_pathname(p))
    }) || match &addr {
        Addr::Inet(_, port) => socks.iter().any(|s| {
            s.id != id
                && s.ty == ty
                && !(reuse && s.reuse_addr())
                && matches!(&s.local, Some(Addr::Inet(_, p)) if p == port)
        }),
        _ => false,
    };
    if conflict {
        return errno(EADDRINUSE);
    }
    match find(&mut socks, id) {
        Some(s) => {
            s.local = Some(addr);
            0
        }
        None => errno(EBADF),
    }
}

pub fn sys_listen(fd: u64, backlog: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let backlog = (backlog as i32).clamp(1, 128) as usize;
    let mut socks = SOCKETS.lock();
    let (ty, family, state, bound) = match find(&mut socks, id) {
        Some(s) => (s.ty, s.family, s.state, s.local.is_some()),
        None => return errno(EBADF),
    };
    if ty != SOCK_STREAM {
        return errno(EOPNOTSUPP);
    }
    if state == State::Connected {
        return errno(EINVAL);
    }
    if !bound {
        if family != AF_INET {
            return errno(EINVAL);
        }
        autobind_inet(&mut socks, id);
    }
    if let Some(s) = find(&mut socks, id) {
        s.state = State::Listening;
        s.backlog = backlog;
    }
    0
}

// ---------------------------------------------------------------- connect

fn connect_external(id: u64, addr: Addr) -> u64 {
    let Addr::Inet(ip, port) = addr else { return errno(ENETUNREACH) };
    {
        let mut owner = EXTERNAL_OWNER.lock();
        if owner.is_some() {
            return errno(ENOBUFS); // the network stack has one TCP connection
        }
        *owner = Some(id);
    }
    if let Err(error) = crate::network::tcp_connect(ip, port) {
        *EXTERNAL_OWNER.lock() = None;
        return map_net_error(error);
    }
    let status = crate::network::tcp_status();
    let mut socks = SOCKETS.lock();
    if let Some(s) = find(&mut socks, id) {
        s.external = true;
        s.state = State::Connected;
        s.remote = Some(Addr::Inet(ip, port));
        s.local = Some(Addr::Inet(crate::network::config().address, status.local_port));
    }
    0
}

fn connect_stream(id: u64, family: u64, addr: Addr) -> u64 {
    if let Addr::Inet(ip, _) = &addr {
        if !is_local_ip(ip) {
            return connect_external(id, addr);
        }
    }
    if let Addr::Unix(path) = &addr {
        if is_pathname(path) && crate::vfs::stat(&String::from_utf8_lossy(path)).is_err() {
            return errno(ENOENT);
        }
    }
    let mut socks = SOCKETS.lock();
    match find(&mut socks, id) {
        Some(s) if s.state == State::Connected => return errno(EISCONN),
        Some(s) if s.state == State::Listening => return errno(EINVAL),
        Some(_) => {}
        None => return errno(EBADF),
    }
    if family == AF_INET {
        autobind_inet(&mut socks, id);
    }
    let Some(listener) = socks
        .iter()
        .position(|s| s.state == State::Listening && s.ty == SOCK_STREAM && s.family == family && addr_matches(&s.local, &addr))
    else {
        return errno(ECONNREFUSED);
    };
    if socks[listener].queue.len() >= socks[listener].backlog {
        return errno(ECONNREFUSED);
    }
    let listener_id = socks[listener].id;
    let listener_local = match (&socks[listener].local, &addr) {
        (Some(Addr::Inet(_, port)), _) => Some(Addr::Inet([127, 0, 0, 1], *port)),
        (other, _) => other.clone(),
    };
    let client_local = find(&mut socks, id).and_then(|s| s.local.clone());
    let server_id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut server = Sock::new(server_id, family, SOCK_STREAM, false);
    server.refs = 0; // taken over by accept
    server.state = State::Connected;
    server.local = listener_local.clone();
    server.remote = client_local;
    server.peer = Some(id);
    socks.push(server);
    if let Some(l) = find(&mut socks, listener_id) {
        l.queue.push_back(server_id);
    }
    if let Some(c) = find(&mut socks, id) {
        c.state = State::Connected;
        c.peer = Some(server_id);
        c.remote = listener_local;
    }
    0
}

pub fn sys_connect(fd: u64, addr: u64, len: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let (family, ty) = {
        let mut socks = SOCKETS.lock();
        match find(&mut socks, id) {
            Some(s) => (s.family, s.ty),
            None => return errno(EBADF),
        }
    };
    if ty == SOCK_DGRAM {
        let mut head = [0u8; 2];
        if len & 0xFFFF_FFFF >= 2 && vmm::copy_from_user(&mut head, addr) && u16::from_le_bytes(head) as u64 == AF_UNSPEC {
            let mut socks = SOCKETS.lock();
            if let Some(s) = find(&mut socks, id) {
                s.remote = None;
                s.peer = None;
            }
            return 0;
        }
    }
    let target = match read_addr(addr, len, family).and_then(normalize_addr) {
        Ok(a) => a,
        Err(e) => return e,
    };
    if ty == SOCK_STREAM {
        return connect_stream(id, family, target);
    }
    let mut socks = SOCKETS.lock();
    if matches!(target, Addr::Unix(_)) && !socks.iter().any(|s| s.ty == SOCK_DGRAM && addr_matches(&s.local, &target)) {
        return errno(ECONNREFUSED);
    }
    if family == AF_INET {
        autobind_inet(&mut socks, id);
    }
    if let Some(s) = find(&mut socks, id) {
        s.remote = Some(target);
    }
    0
}

pub fn sys_accept4(fd: u64, addr: u64, len_ptr: u64, flags: u64) -> u64 {
    let flags = flags & 0xFFFF_FFFF;
    if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return errno(EINVAL);
    }
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let deadline = deadline_for(id, true);
    let accepted = loop {
        let (taken, nonblock) = {
            let mut socks = SOCKETS.lock();
            let Some(listener) = find(&mut socks, id) else { return errno(EBADF); };
            if listener.state != State::Listening {
                return errno(EINVAL);
            }
            let nonblock = listener.nonblock;
            match listener.queue.pop_front() {
                Some(conn) => {
                    if let Some(c) = find(&mut socks, conn) {
                        c.refs = 1;
                        c.nonblock = flags & SOCK_NONBLOCK != 0;
                    }
                    (Some(conn), nonblock)
                }
                None => (None, nonblock),
            }
        };
        if let Some(conn) = taken {
            break conn;
        }
        if let Err(error) = wait_step(nonblock, deadline) {
            return error;
        }
    };
    let new_fd = match install_fd(FdKind::Socket(accepted), true, true, flags & SOCK_CLOEXEC != 0) {
        Ok(fd) => fd,
        Err(error) => {
            drop_ref(accepted);
            return error;
        }
    };
    let (remote, family) = {
        let mut socks = SOCKETS.lock();
        match find(&mut socks, accepted) {
            Some(s) => (s.remote.clone(), s.family),
            None => (None, AF_UNIX),
        }
    };
    let result = write_addr(addr, len_ptr, remote.as_ref(), family);
    if result != 0 {
        super::sys_close(new_fd);
        return result;
    }
    new_fd
}

// ------------------------------------------------------------- send / recv

fn wait_step(nonblock: bool, deadline: Option<u64>) -> Result<(), u64> {
    if nonblock {
        return Err(errno(EAGAIN));
    }
    if crate::signal::interrupted() {
        return Err(errno(EINTR));
    }
    if deadline.is_some_and(|limit| monotonic_ns() >= limit) {
        return Err(errno(EAGAIN));
    }
    scheduler::sleep_ms(1);
    Ok(())
}

fn deadline_for(id: u64, receive: bool) -> Option<u64> {
    let mut socks = SOCKETS.lock();
    let s = find(&mut socks, id)?;
    let ms = if receive { s.rcv_timeout_ms } else { s.snd_timeout_ms };
    (ms > 0).then(|| monotonic_ns().saturating_add(ms * 1_000_000))
}

struct Received {
    data: Vec<u8>,
    from: Option<Addr>,
    full_len: usize,
}

struct Info {
    family: u64,
    ty: u64,
    state: State,
    external: bool,
    nonblock: bool,
    peer: Option<u64>,
    remote: Option<Addr>,
    local: Option<Addr>,
}

fn info(id: u64) -> Result<Info, u64> {
    let mut socks = SOCKETS.lock();
    match find(&mut socks, id) {
        Some(s) => Ok(Info {
            family: s.family,
            ty: s.ty,
            state: s.state,
            external: s.external,
            nonblock: s.nonblock,
            peer: s.peer,
            remote: s.remote.clone(),
            local: s.local.clone(),
        }),
        None => Err(errno(EBADF)),
    }
}

fn send_external_stream(data: &[u8]) -> u64 {
    match crate::network::tcp_send(data) {
        Ok(count) => count as u64,
        Err(crate::drivers::e1000::Error::TcpReset) => errno(ECONNRESET),
        Err(crate::drivers::e1000::Error::TcpNotConnected) => errno(EPIPE),
        Err(error) => map_net_error(error),
    }
}

fn send_stream(id: u64, peer: Option<u64>, data: &[u8], nonblock: bool) -> u64 {
    let deadline = deadline_for(id, false);
    let mut sent = 0usize;
    loop {
        {
            let mut socks = SOCKETS.lock();
            let Some(this) = find(&mut socks, id) else { return errno(EBADF); };
            if this.shut_wr {
                return if sent > 0 { sent as u64 } else { errno(EPIPE) };
            }
            let peer_id = this.peer.or(peer);
            let Some(peer_id) = peer_id else {
                return if sent > 0 { sent as u64 } else { errno(EPIPE) };
            };
            match find(&mut socks, peer_id) {
                Some(p) if !p.shut_rd => {
                    let room = STREAM_CAPACITY.saturating_sub(p.rx.len());
                    let count = room.min(data.len() - sent);
                    p.rx.extend(data[sent..sent + count].iter().copied());
                    sent += count;
                }
                _ => return if sent > 0 { sent as u64 } else { errno(EPIPE) },
            }
        }
        if sent == data.len() {
            return sent as u64;
        }
        if let Err(error) = wait_step(nonblock, deadline) {
            return if sent > 0 { sent as u64 } else { error };
        }
    }
}

fn deliver_dgram(target: Option<u64>, dest: Option<&Addr>, family: u64, from: Option<Addr>, data: &[u8]) -> Result<(), u64> {
    let mut socks = SOCKETS.lock();
    let index = match (target, dest) {
        (Some(id), _) => socks.iter().position(|s| s.id == id),
        (None, Some(addr)) => socks
            .iter()
            .position(|s| s.ty == SOCK_DGRAM && s.family == family && addr_matches(&s.local, addr)),
        (None, None) => None,
    };
    match index {
        Some(i) => {
            if socks[i].msgs.len() >= DGRAM_QUEUE {
                return if family == AF_UNIX { Err(errno(EAGAIN)) } else { Ok(()) };
            }
            socks[i].msgs.push_back((from, data.to_vec()));
            Ok(())
        }
        // UDP to a port nobody listens on is silently dropped; Unix gets an error.
        None if family == AF_INET => Ok(()),
        None => Err(errno(ECONNREFUSED)),
    }
}

fn send_dgram(id: u64, i: &Info, data: &[u8], dest: Option<Addr>) -> u64 {
    if data.len() > MAX_DGRAM {
        return errno(EMSGSIZE);
    }
    if let Some(peer) = i.peer {
        return match deliver_dgram(Some(peer), None, i.family, i.local.clone(), data) {
            Ok(()) => data.len() as u64,
            Err(error) => error,
        };
    }
    let Some(target) = dest.or_else(|| i.remote.clone()) else {
        return errno(EDESTADDRREQ);
    };
    let target = match normalize_addr(target) { Ok(t) => t, Err(e) => return e };
    if i.family == AF_INET {
        let mut socks = SOCKETS.lock();
        autobind_inet(&mut socks, id);
    }
    let from = if i.family == AF_INET {
        let mut socks = SOCKETS.lock();
        find(&mut socks, id).and_then(|s| s.local.clone())
    } else {
        i.local.clone()
    };
    if let Addr::Inet(ip, port) = &target {
        if !is_local_ip(ip) {
            if data.len() > 1472 {
                return errno(EMSGSIZE);
            }
            let source_port = match &from {
                Some(Addr::Inet(_, p)) => *p,
                _ => 32_768,
            };
            return match crate::network::udp_send(*ip, *port, source_port, data) {
                Ok(count) => count as u64,
                Err(error) => map_net_error(error),
            };
        }
    }
    match deliver_dgram(None, Some(&target), i.family, from, data) {
        Ok(()) => data.len() as u64,
        Err(error) => error,
    }
}

/// Raw ICMP socket send: `data` is an ICMP message, the kernel supplies the IP header.
fn send_raw(id: u64, i: &Info, data: &[u8], dest: Option<Addr>) -> u64 {
    let _ = id;
    if data.len() < 8 {
        return errno(EINVAL);
    }
    if data.len() > 1472 {
        return errno(EMSGSIZE);
    }
    let Some(Addr::Inet(ip, _)) = dest.or_else(|| i.remote.clone()) else {
        return errno(EDESTADDRREQ);
    };
    if is_local_ip(&ip) {
        let address = if ip == [0; 4] { [127, 0, 0, 1] } else { ip };
        if let Some(reply) = crate::network::icmp_loopback_reply(address, data) {
            let from = Addr::Inet([reply[12], reply[13], reply[14], reply[15]], 0);
            let mut socks = SOCKETS.lock();
            for s in socks.iter_mut().filter(|s| s.ty == SOCK_RAW) {
                if s.msgs.len() < DGRAM_QUEUE {
                    s.msgs.push_back((Some(from.clone()), reply.clone()));
                }
            }
        }
        return data.len() as u64;
    }
    match crate::network::icmp_send(ip, data) {
        Ok(count) => count as u64,
        Err(error) => map_net_error(error),
    }
}

/// Sends `data` on socket `id`; `dest` is the address for unconnected datagrams.
fn send_to(id: u64, data: &[u8], dest: Option<Addr>, flags: u64) -> u64 {
    let i = match info(id) { Ok(i) => i, Err(e) => return e };
    let nonblock = i.nonblock || flags & MSG_DONTWAIT != 0;
    if i.ty == SOCK_RAW {
        return send_raw(id, &i, data, dest);
    }
    if i.ty == SOCK_DGRAM {
        return send_dgram(id, &i, data, dest);
    }
    if i.state != State::Connected {
        return errno(ENOTCONN);
    }
    if i.external {
        return send_external_stream(data);
    }
    send_stream(id, i.peer, data, nonblock)
}

fn recv_external(id: u64, max: usize, nonblock: bool, deadline: Option<u64>) -> Result<Received, u64> {
    loop {
        let status = crate::network::tcp_status();
        if status.available > 0 {
            let mut buffer = alloc::vec![0u8; max.min(8192)];
            return match crate::network::tcp_receive(&mut buffer, 0) {
                Ok(count) => {
                    buffer.truncate(count);
                    let remote = {
                        let mut socks = SOCKETS.lock();
                        find(&mut socks, id).and_then(|s| s.remote.clone())
                    };
                    Ok(Received { full_len: count, data: buffer, from: remote })
                }
                Err(error) => Err(map_net_error(error)),
            };
        }
        if status.failed {
            return Err(errno(ECONNRESET));
        }
        if status.peer_closed || status.idle {
            return Ok(Received { data: Vec::new(), from: None, full_len: 0 });
        }
        wait_step(nonblock, deadline)?;
    }
}

fn recv_stream(id: u64, max: usize, peek: bool, nonblock: bool, deadline: Option<u64>) -> Result<Received, u64> {
    enum Step {
        Data(Vec<u8>, Option<Addr>),
        Eof,
        Block,
    }
    loop {
        let step = {
            let mut socks = SOCKETS.lock();
            let Some(s) = find(&mut socks, id) else { return Err(errno(EBADF)); };
            if s.state != State::Connected {
                return Err(errno(ENOTCONN));
            }
            if !s.rx.is_empty() {
                let count = max.min(s.rx.len());
                let data: Vec<u8> = if peek {
                    s.rx.iter().take(count).copied().collect()
                } else {
                    s.rx.drain(..count).collect()
                };
                Step::Data(data, s.remote.clone())
            } else if s.eof || s.shut_rd || s.peer.is_none() {
                Step::Eof
            } else {
                Step::Block
            }
        };
        match step {
            Step::Data(data, from) => return Ok(Received { full_len: data.len(), data, from }),
            Step::Eof => return Ok(Received { data: Vec::new(), from: None, full_len: 0 }),
            Step::Block => wait_step(nonblock, deadline)?,
        }
    }
}

/// Moves a UDP packet from the network card into an externally bound socket.
fn pump_udp(id: u64) {
    let (ty, bound_external) = {
        let mut socks = SOCKETS.lock();
        match find(&mut socks, id) {
            Some(s) => (s.ty, s.ty == SOCK_DGRAM && matches!(&s.local, Some(Addr::Inet(ip, _)) if ip[0] != 127)),
            None => (0, false),
        }
    };
    if ty == SOCK_RAW {
        pump_raw();
        return;
    }
    if !bound_external {
        return;
    }
    let mut buffer = [0u8; 1500];
    if let Ok(Some((ip, port, count))) = crate::network::udp_receive(&mut buffer) {
        let mut socks = SOCKETS.lock();
        if let Some(s) = find(&mut socks, id) {
            if s.msgs.len() < DGRAM_QUEUE {
                s.msgs.push_back((Some(Addr::Inet(ip, port)), buffer[..count].to_vec()));
            }
        }
    }
}

/// Moves an ICMP packet from the network card into every raw ICMP socket.
fn pump_raw() {
    let mut buffer = [0u8; 1500];
    if let Ok(Some(count)) = crate::network::icmp_receive(&mut buffer) {
        let from = Addr::Inet([buffer[12], buffer[13], buffer[14], buffer[15]], 0);
        let mut socks = SOCKETS.lock();
        for s in socks.iter_mut().filter(|s| s.ty == SOCK_RAW) {
            if s.msgs.len() < DGRAM_QUEUE {
                s.msgs.push_back((Some(from.clone()), buffer[..count].to_vec()));
            }
        }
    }
}

fn recv_dgram(id: u64, max: usize, peek: bool, nonblock: bool, deadline: Option<u64>) -> Result<Received, u64> {
    loop {
        pump_udp(id);
        let message = {
            let mut socks = SOCKETS.lock();
            let Some(s) = find(&mut socks, id) else { return Err(errno(EBADF)); };
            if peek { s.msgs.front().cloned() } else { s.msgs.pop_front() }
        };
        if let Some((from, mut data)) = message {
            let full_len = data.len();
            data.truncate(max);
            return Ok(Received { data, from, full_len });
        }
        wait_step(nonblock, deadline)?;
    }
}

fn recv_from(id: u64, max: usize, flags: u64) -> Result<Received, u64> {
    let i = info(id)?;
    let nonblock = i.nonblock || flags & MSG_DONTWAIT != 0;
    let peek = flags & MSG_PEEK != 0;
    let deadline = deadline_for(id, true);
    if i.ty == SOCK_DGRAM || i.ty == SOCK_RAW {
        return recv_dgram(id, max, peek, nonblock, deadline);
    }
    if max == 0 {
        return Ok(Received { data: Vec::new(), from: None, full_len: 0 });
    }
    if i.external {
        return recv_external(id, max, nonblock, deadline);
    }
    let mut got = recv_stream(id, max, peek, nonblock, deadline)?;
    // MSG_WAITALL: keep reading until the buffer is full or the stream ends.
    while flags & MSG_WAITALL != 0 && !peek && !got.data.is_empty() && got.data.len() < max {
        match recv_stream(id, max - got.data.len(), false, nonblock, deadline) {
            Ok(more) if !more.data.is_empty() => got.data.extend_from_slice(&more.data),
            _ => break,
        }
    }
    got.full_len = got.data.len();
    Ok(got)
}

/// read(2) on a socket descriptor.
pub fn read_fd(id: u64, buffer: u64, count: usize) -> u64 {
    match recv_from(id, count, 0) {
        Ok(received) => {
            if vmm::copy_to_user(buffer, &received.data) { received.data.len() as u64 } else { errno(EFAULT) }
        }
        Err(error) => error,
    }
}

/// write(2) on a socket descriptor.
pub fn write_fd(id: u64, data: &[u8]) -> u64 {
    send_to(id, data, None, MSG_NOSIGNAL)
}

pub fn sys_sendto(fd: u64, buffer: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let flags = flags & 0xFFFF_FFFF;
    let len = (len as usize).min(MAX_IO);
    let mut data = alloc::vec![0u8; len];
    if !vmm::copy_from_user(&mut data, buffer) {
        return errno(EFAULT);
    }
    let family = match info(id) { Ok(i) => i.family, Err(e) => return e };
    let dest = if addr != 0 {
        match read_addr(addr, addr_len, family) { Ok(a) => Some(a), Err(e) => return e }
    } else {
        None
    };
    send_to(id, &data, dest, flags)
}

pub fn sys_recvfrom(fd: u64, buffer: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let flags = flags & 0xFFFF_FFFF;
    let max = (len as usize).min(MAX_IO);
    let received = match recv_from(id, max, flags) { Ok(r) => r, Err(e) => return e };
    if !vmm::copy_to_user(buffer, &received.data) {
        return errno(EFAULT);
    }
    let family = info(id).map(|i| i.family).unwrap_or(AF_UNIX);
    let result = write_addr(addr, addr_len, received.from.as_ref(), family);
    if result != 0 {
        return result;
    }
    if flags & MSG_TRUNC != 0 { received.full_len as u64 } else { received.data.len() as u64 }
}

struct MsgHdr {
    name: u64,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
}

fn read_msghdr(ptr: u64) -> Result<(MsgHdr, u32), u64> {
    let mut raw = [0u8; 56];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(errno(EFAULT));
    }
    let word = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
    let namelen = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    Ok((
        MsgHdr { name: word(0), iov: word(16), iovlen: word(24), control: word(32), controllen: word(40) },
        namelen,
    ))
}

fn gather(iov: u64, count: u64) -> Result<Vec<u8>, u64> {
    if count > IOV_MAX {
        return Err(errno(EINVAL));
    }
    let mut data = Vec::new();
    for i in 0..count {
        let mut entry = [0u8; 16];
        if !vmm::copy_from_user(&mut entry, iov + i * 16) {
            return Err(errno(EFAULT));
        }
        let base = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let length = (u64::from_le_bytes(entry[8..].try_into().unwrap()) as usize).min(MAX_IO - data.len().min(MAX_IO));
        let start = data.len();
        data.resize(start + length, 0);
        if length > 0 && !vmm::copy_from_user(&mut data[start..], base) {
            return Err(errno(EFAULT));
        }
    }
    Ok(data)
}

fn scatter(iov: u64, count: u64, data: &[u8]) -> Result<usize, u64> {
    if count > IOV_MAX {
        return Err(errno(EINVAL));
    }
    let mut done = 0usize;
    for i in 0..count {
        if done >= data.len() {
            break;
        }
        let mut entry = [0u8; 16];
        if !vmm::copy_from_user(&mut entry, iov + i * 16) {
            return Err(errno(EFAULT));
        }
        let base = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let length = u64::from_le_bytes(entry[8..].try_into().unwrap()) as usize;
        let chunk = length.min(data.len() - done);
        if chunk > 0 && !vmm::copy_to_user(base, &data[done..done + chunk]) {
            return Err(errno(EFAULT));
        }
        done += chunk;
    }
    Ok(done)
}

fn iov_capacity(iov: u64, count: u64) -> Result<usize, u64> {
    if count > IOV_MAX {
        return Err(errno(EINVAL));
    }
    let mut total = 0usize;
    for i in 0..count {
        let mut entry = [0u8; 16];
        if !vmm::copy_from_user(&mut entry, iov + i * 16) {
            return Err(errno(EFAULT));
        }
        total = total.saturating_add(u64::from_le_bytes(entry[8..].try_into().unwrap()) as usize);
    }
    Ok(total.min(MAX_IO))
}

pub fn sys_sendmsg(fd: u64, msg: u64, flags: u64) -> u64 {
    let id=match sock_id(fd){Ok(id)=>id,Err(e)=>return e};
    let (header,namelen)=match read_msghdr(msg){Ok(h)=>h,Err(e)=>return e};
    let mut passed=Vec::new();
    if header.control!=0 && header.controllen!=0 {
        if header.controllen<16 || header.controllen>4096{return errno(EINVAL)}
        let mut raw=alloc::vec![0u8;header.controllen as usize];
        if !vmm::copy_from_user(&mut raw,header.control){return errno(EFAULT)}
        let clen=u64::from_le_bytes(raw[..8].try_into().unwrap()) as usize;
        let level=i32::from_le_bytes(raw[8..12].try_into().unwrap());
        let kind=i32::from_le_bytes(raw[12..16].try_into().unwrap());
        if clen<16||clen>raw.len()||level!=SOL_SOCKET as i32||kind!=1{return errno(EOPNOTSUPP)}
        if (clen-16)%4!=0{return errno(EINVAL)}
        let pid=scheduler::current_id();let files=OPEN_FILES.lock();
        for chunk in raw[16..clen].chunks_exact(4){let passed_fd=u32::from_le_bytes(chunk.try_into().unwrap()) as u64;let Some(file)=files.iter().find(|f|f.pid==pid&&f.fd==passed_fd)else{return errno(EBADF)};passed.push(file.clone());}
    }
    let data=match gather(header.iov,header.iovlen){Ok(d)=>d,Err(e)=>return e};
    let i=match info(id){Ok(i)=>i,Err(e)=>return e};
    if !passed.is_empty() && (i.family!=AF_UNIX||i.ty!=SOCK_STREAM||i.peer.is_none()){return errno(EOPNOTSUPP)}
    let dest=if header.name!=0{match read_addr(header.name,namelen as u64,i.family){Ok(a)=>Some(a),Err(e)=>return e}}else{None};
    let result=send_to(id,&data,dest,flags&0xffff_ffff);
    if result as i64>=0 && !passed.is_empty(){
        for file in &passed{super::add_pipe_ref(file.kind)}
        let mut socks=SOCKETS.lock();if let Some(peer)=i.peer.and_then(|p|find(&mut socks,p)){peer.rights.push_back(passed)}
    }
    result
}

pub fn sys_recvmsg(fd: u64, msg: u64, flags: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let flags = flags & 0xFFFF_FFFF;
    let (header, _) = match read_msghdr(msg) { Ok(h) => h, Err(e) => return e };
    let capacity = match iov_capacity(header.iov, header.iovlen) { Ok(c) => c, Err(e) => return e };
    let received = match recv_from(id, capacity, flags) { Ok(r) => r, Err(e) => return e };
    if let Err(error) = scatter(header.iov, header.iovlen, &received.data) {
        return error;
    }
    let family = info(id).map(|i| i.family).unwrap_or(AF_UNIX);
    if header.name != 0 {
        let result = write_addr(header.name, msg + 8, received.from.as_ref(), family);
        if result != 0 {
            return result;
        }
    } else {
        let _ = vmm::copy_to_user(msg + 8, &0u32.to_le_bytes());
    }
    let truncated = received.full_len > received.data.len();
    let rights={let mut socks=SOCKETS.lock();find(&mut socks,id).and_then(|s|s.rights.pop_front()).unwrap_or_default()};
    let mut msg_flags=if truncated{MSG_TRUNC as i32}else{0};
    let needed=16+rights.len()*4;
    if !rights.is_empty() && header.control!=0 && header.controllen as usize>=needed {
        let cloexec=flags&0x40000000!=0;
        let mut control=alloc::vec![0u8;needed];control[..8].copy_from_slice(&(needed as u64).to_le_bytes());control[8..12].copy_from_slice(&(SOL_SOCKET as i32).to_le_bytes());control[12..16].copy_from_slice(&1i32.to_le_bytes());
        for (index,file) in rights.iter().cloned().enumerate(){match super::install_transferred(file,cloexec){Ok(newfd)=>control[16+index*4..20+index*4].copy_from_slice(&(newfd as u32).to_le_bytes()),Err(_)=>{msg_flags|=0x8;break}}}
        if !vmm::copy_to_user(header.control,&control){return errno(EFAULT)}
        let _=vmm::copy_to_user(msg+40,&(needed as u64).to_le_bytes());
    } else {
        if !rights.is_empty(){msg_flags|=0x8}
        let _=vmm::copy_to_user(msg+40,&0u64.to_le_bytes());
    }
    for file in rights {super::drop_pipe_ref(file.kind)}
    let _ = vmm::copy_to_user(msg + 48, &msg_flags.to_le_bytes());
    if flags & MSG_TRUNC != 0 { received.full_len as u64 } else { received.data.len() as u64 }
}

pub fn sys_shutdown(fd: u64, how: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    if how > 2 {
        return errno(EINVAL);
    }
    let mut socks = SOCKETS.lock();
    let Some(s) = find(&mut socks, id) else { return errno(EBADF); };
    if s.ty == SOCK_STREAM && s.state != State::Connected {
        return errno(ENOTCONN);
    }
    let peer = s.peer;
    if how == 0 || how == 2 {
        s.shut_rd = true;
    }
    if how == 1 || how == 2 {
        s.shut_wr = true;
        if s.ty == SOCK_STREAM {
            if let Some(p) = peer.and_then(|p| find(&mut socks, p)) {
                p.eof = true;
            }
        }
    }
    0
}

pub fn sys_getsockname(fd: u64, addr: u64, len_ptr: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let i = match info(id) { Ok(i) => i, Err(e) => return e };
    write_addr(addr, len_ptr, i.local.as_ref(), i.family)
}

pub fn sys_getpeername(fd: u64, addr: u64, len_ptr: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let i = match info(id) { Ok(i) => i, Err(e) => return e };
    if i.state != State::Connected && i.remote.is_none() {
        return errno(ENOTCONN);
    }
    write_addr(addr, len_ptr, i.remote.as_ref(), i.family)
}

// ---------------------------------------------------------------- options

pub fn sys_setsockopt(fd: u64, level: u64, name: u64, value: u64, len: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let level = level & 0xFFFF_FFFF;
    let name = name & 0xFFFF_FFFF;
    let len = len & 0xFFFF_FFFF;
    if !matches!(level, 0 | SOL_SOCKET | 6 | 17 | 41) {
        return errno(ENOPROTOOPT);
    }
    if level == SOL_SOCKET && (name == SO_RCVTIMEO || name == SO_SNDTIMEO) {
        let mut raw = [0u8; 16];
        if len < 16 || !vmm::copy_from_user(&mut raw, value) {
            return errno(if len < 16 { EINVAL } else { EFAULT });
        }
        let seconds = i64::from_le_bytes(raw[..8].try_into().unwrap());
        let micros = i64::from_le_bytes(raw[8..].try_into().unwrap());
        if seconds < 0 || !(0..1_000_000).contains(&micros) {
            return errno(EINVAL);
        }
        let ms = (seconds as u64).saturating_mul(1000).saturating_add(micros as u64 / 1000);
        let mut socks = SOCKETS.lock();
        if let Some(s) = find(&mut socks, id) {
            if name == SO_RCVTIMEO { s.rcv_timeout_ms = ms } else { s.snd_timeout_ms = ms }
        }
        return 0;
    }
    let mut raw = [0u8; 4];
    let have = (len as usize).min(4);
    if have == 0 {
        return errno(EINVAL);
    }
    if !vmm::copy_from_user(&mut raw[..have], value) {
        return errno(EFAULT);
    }
    let number = i32::from_le_bytes(raw);
    let mut socks = SOCKETS.lock();
    if let Some(s) = find(&mut socks, id) {
        s.opts.retain(|&(l, n, _)| !(l == level && n == name));
        s.opts.push((level, name, number));
    }
    0
}

pub fn sys_getsockopt(fd: u64, level: u64, name: u64, value: u64, len_ptr: u64) -> u64 {
    let id = match sock_id(fd) { Ok(id) => id, Err(e) => return e };
    let level = level & 0xFFFF_FFFF;
    let name = name & 0xFFFF_FFFF;
    if !matches!(level, 0 | SOL_SOCKET | 6 | 17 | 41) {
        return errno(ENOPROTOOPT);
    }
    let mut raw_len = [0u8; 4];
    if !vmm::copy_from_user(&mut raw_len, len_ptr) {
        return errno(EFAULT);
    }
    let capacity = u32::from_le_bytes(raw_len) as usize;
    let bytes: Vec<u8> = {
        let mut socks = SOCKETS.lock();
        let Some(s) = find(&mut socks, id) else { return errno(EBADF); };
        let stored = s.opts.iter().find(|&&(l, n, _)| l == level && n == name).map(|&(_, _, v)| v);
        let int = |v: i32| v.to_le_bytes().to_vec();
        if level == SOL_SOCKET {
            match name {
                SO_TYPE => int(s.ty as i32),
                SO_ERROR => int(0),
                SO_ACCEPTCONN => int((s.state == State::Listening) as i32),
                SO_DOMAIN => int(s.family as i32),
                SO_PROTOCOL => int(match (s.family, s.ty) { (AF_INET, SOCK_STREAM) => 6, (AF_INET, SOCK_RAW) => 1, (AF_INET, _) => 17, _ => 0 }),
                SO_SNDBUF | SO_RCVBUF => int(stored.unwrap_or(DEFAULT_BUFFER)),
                SO_LINGER => alloc::vec![0u8; 8],
                SO_PEERCRED => {
                    let mut cred = alloc::vec![0u8; 12];
                    cred[..4].copy_from_slice(&(scheduler::current_id() as u32).to_le_bytes());
                    cred
                }
                SO_RCVTIMEO | SO_SNDTIMEO => {
                    let ms = if name == SO_RCVTIMEO { s.rcv_timeout_ms } else { s.snd_timeout_ms };
                    let mut timeval = alloc::vec![0u8; 16];
                    timeval[..8].copy_from_slice(&((ms / 1000) as i64).to_le_bytes());
                    timeval[8..].copy_from_slice(&(((ms % 1000) * 1000) as i64).to_le_bytes());
                    timeval
                }
                _ => int(stored.unwrap_or(0)),
            }
        } else {
            int(stored.unwrap_or(0))
        }
    };
    let count = bytes.len().min(capacity);
    if !vmm::copy_to_user(value, &bytes[..count]) || !vmm::copy_to_user(len_ptr, &(count as u32).to_le_bytes()) {
        return errno(EFAULT);
    }
    0
}

// ---------------------------------------------------- hooks for the rest

pub fn set_nonblock(id: u64, on: bool) {
    let mut socks = SOCKETS.lock();
    if let Some(s) = find(&mut socks, id) {
        s.nonblock = on;
    }
}

pub fn is_nonblock(id: u64) -> bool {
    let mut socks = SOCKETS.lock();
    find(&mut socks, id).is_some_and(|s| s.nonblock)
}

/// Bytes ready to read (FIONREAD).
pub fn pending_bytes(id: u64) -> usize {
    let mut socks = SOCKETS.lock();
    match find(&mut socks, id) {
        Some(s) if s.ty == SOCK_DGRAM || s.ty == SOCK_RAW => s.msgs.front().map_or(0, |m| m.1.len()),
        Some(s) => s.rx.len(),
        None => 0,
    }
}

pub struct PollState {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
}

pub fn poll_state(id: u64) -> PollState {
    let (external, ty) = {
        let mut socks = SOCKETS.lock();
        match find(&mut socks, id) {
            Some(s) => (s.external, s.ty),
            None => return PollState { readable: false, writable: false, hangup: true },
        }
    };
    if external {
        let status = crate::network::tcp_status();
        return PollState {
            readable: status.available > 0 || status.peer_closed || status.failed,
            writable: status.established,
            hangup: status.failed || (status.peer_closed && status.available == 0),
        };
    }
    if ty == SOCK_DGRAM || ty == SOCK_RAW {
        pump_udp(id);
    }
    let mut socks = SOCKETS.lock();
    let Some(s) = find(&mut socks, id) else {
        return PollState { readable: false, writable: false, hangup: true };
    };
    if s.state == State::Listening {
        return PollState { readable: !s.queue.is_empty(), writable: false, hangup: false };
    }
    if s.ty == SOCK_DGRAM || s.ty == SOCK_RAW {
        return PollState { readable: !s.msgs.is_empty(), writable: true, hangup: false };
    }
    if s.state == State::Fresh {
        return PollState { readable: false, writable: true, hangup: true };
    }
    let peer = s.peer;
    let readable = !s.rx.is_empty() || s.eof || s.shut_rd || peer.is_none();
    let hangup = (s.eof && s.rx.is_empty()) || peer.is_none();
    let shut_wr = s.shut_wr;
    let writable = match peer.and_then(|p| find(&mut socks, p)) {
        Some(p) => !shut_wr && p.rx.len() < STREAM_CAPACITY,
        None => true, // a write fails immediately with EPIPE
    };
    PollState { readable, writable, hangup }
}

pub fn add_ref(id: u64) {
    let mut socks = SOCKETS.lock();
    if let Some(s) = find(&mut socks, id) {
        s.refs += 1;
    }
}

/// One descriptor less. The last one closes the connection: the peer sees end
/// of file, queued but unaccepted connections are dropped, and an external TCP
/// connection is closed on the wire.
pub fn drop_ref(id: u64) {
    let (release_external, rights) = {
        let mut socks = SOCKETS.lock();
        let Some(index) = socks.iter().position(|s| s.id == id) else { return; };
        socks[index].refs = socks[index].refs.saturating_sub(1);
        if socks[index].refs > 0 {
            return;
        }
        let gone = socks.remove(index);
        if let Some(peer) = gone.peer.and_then(|p| find(&mut socks, p)) {
            peer.peer = None;
            if gone.ty == SOCK_STREAM {
                peer.eof = true;
            }
        }
        for queued in gone.queue {
            if let Some(position) = socks.iter().position(|s| s.id == queued) {
                let abandoned = socks.remove(position);
                if let Some(client) = abandoned.peer.and_then(|p| find(&mut socks, p)) {
                    client.peer = None;
                    client.eof = true;
                }
            }
        }
        (gone.external, gone.rights.into_iter().flatten().collect::<Vec<_>>())
    };
    for file in rights { super::drop_pipe_ref(file.kind); }
    if release_external {
        let _ = crate::network::tcp_close();
        *EXTERNAL_OWNER.lock() = None;
    }
}