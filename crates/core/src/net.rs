//! Sockets. One UDP port and one TCP port carry media for every participant.
//!
//! A new address identifies itself through the ICE username in its first STUN packet. After that
//! packets are routed by source address.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use str0m::Candidate;
use str0m::ice::StunMessage;
use str0m::net::{Protocol, TcpType, Transmit};
#[cfg(unix)]
use tokio::io::Interest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::FxHashMap;
use crate::shard::{ShardMsg, ShardSender};

/// Largest datagram we accept. Browsers stay below 1300 bytes.
const MAX_PACKET: usize = 2_000;
/// Media waiting for one worker before new packets are dropped. About a second at 100 Mbps.
const MAX_QUEUED_PACKETS: usize = 10_000;
/// Outgoing packets waiting on one slow TCP connection. Beyond this it is better to drop media
/// and let bandwidth estimation react than to play ever later.
const TCP_QUEUE: usize = 256;
const TCP_IDENTIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// In every STUN message, at the same place.
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

#[derive(Debug, Clone)]
pub struct NetConfig {
    /// Local UDP address. `None` turns UDP off.
    pub udp_bind: Option<SocketAddr>,
    /// Local address for ICE over TCP. `None` turns it off.
    pub tcp_bind: Option<SocketAddr>,
    /// Addresses clients can reach the UDP port on. Empty means this machine's own addresses.
    pub udp_advertise: Vec<SocketAddr>,
    /// Addresses clients can reach the TCP port on.
    pub tcp_advertise: Vec<SocketAddr>,
    /// Ask this STUN server for our public UDP address, and send connectivity checks ourselves.
    /// For hosts that allow outgoing UDP but don't route incoming UDP.
    pub stun_server: Option<String>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            udp_bind: Some((Ipv4Addr::UNSPECIFIED, 7882).into()),
            tcp_bind: Some((Ipv4Addr::UNSPECIFIED, 7881).into()),
            udp_advertise: vec![],
            tcp_advertise: vec![],
            stun_server: None,
        }
    }
}

/// Where packets for one connection go.
#[derive(Clone)]
pub(crate) struct Route {
    pub peer: u64,
    pub shard: ShardSender,
    /// Cleared when the connection closes, so stale addresses can be forgotten.
    pub alive: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct NetCounters {
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub dropped: AtomicU64,
}

pub(crate) struct Net {
    udp: Option<UdpSocket>,
    udp_local: Vec<SocketAddr>,
    tcp_local: RwLock<Vec<SocketAddr>>,
    reflexive: RwLock<Option<SocketAddr>>,
    /// Keyed by our side of the ICE username.
    routes: RwLock<FxHashMap<String, Route>>,
    tcp: RwLock<FxHashMap<SocketAddr, mpsc::Sender<Vec<u8>>>>,
    /// Addresses we contacted first, for `stun_server` mode.
    hints: mpsc::UnboundedSender<(SocketAddr, Route)>,
    pub sends_checks: bool,
    pub counters: NetCounters,
}

pub(crate) struct Packet {
    pub peer: u64,
    pub proto: Protocol,
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub data: Vec<u8>,
    pub at: Instant,
}

impl Net {
    pub async fn start(config: &NetConfig) -> io::Result<Arc<Self>> {
        let (hints, hints_rx) = mpsc::unbounded_channel();
        let mut udp = None;
        let mut udp_local = vec![];
        let mut udp_reader = None;
        if let Some(bind) = config.udp_bind {
            let socket = bind_udp(bind)?;
            let port = socket.local_addr()?.port();
            udp_local = if config.udp_advertise.is_empty() {
                own_addresses(bind.ip()).into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
            } else {
                config.udp_advertise.clone()
            };
            udp_reader = Some(UdpReader::new(socket.try_clone()?)?);
            info!(%bind, advertise = ?udp_local, "UDP media port open");
            udp = Some(socket);
        }

        let mut tcp_local = vec![];
        let mut listener = None;
        if let Some(bind) = config.tcp_bind {
            let l = TcpListener::bind(bind).await?;
            let port = l.local_addr()?.port();
            tcp_local = if config.tcp_advertise.is_empty() {
                own_addresses(bind.ip()).into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
            } else {
                config.tcp_advertise.clone()
            };
            info!(%bind, advertise = ?tcp_local, "TCP media port open");
            listener = Some(l);
        }

        let net = Arc::new(Self {
            udp,
            udp_local,
            tcp_local: RwLock::new(tcp_local),
            reflexive: RwLock::new(None),
            routes: Default::default(),
            tcp: Default::default(),
            hints,
            sends_checks: config.stun_server.is_some(),
            counters: Default::default(),
        });

        if let Some(reader) = udp_reader {
            let stun = config.stun_server.clone();
            tokio::spawn(net.clone().read_udp(reader, hints_rx, stun));
        }
        if let Some(l) = listener {
            tokio::spawn(net.clone().accept_tcp(l));
        }
        Ok(net)
    }

    /// Replace the advertised TCP addresses, for hosts whose proxy address can change.
    pub fn set_tcp_advertise(&self, addrs: Vec<SocketAddr>) {
        *self.tcp_local.write() = addrs;
    }

    pub fn candidates(&self) -> Vec<Candidate> {
        let mut out = vec![];
        let mut add = |c: Result<Candidate, str0m::error::IceError>| match c {
            Ok(c) => out.push(c),
            Err(e) => warn!("skipping unusable address: {e}"),
        };
        for &addr in &self.udp_local {
            add(Candidate::host(addr, "udp"));
        }
        if let (Some(public), Some(&base)) = (*self.reflexive.read(), self.udp_local.first()) {
            add(Candidate::server_reflexive(public, base, "udp"));
        }
        for &addr in self.tcp_local.read().iter() {
            add(Candidate::builder().tcp().host(addr).tcptype(TcpType::Passive).build());
        }
        out
    }

    pub fn register(&self, ufrag: String, route: Route) {
        self.routes.write().insert(ufrag, route);
    }

    pub fn unregister(&self, ufrag: &str) {
        self.routes.write().remove(ufrag);
    }

    pub fn send(&self, t: &Transmit, route: &Route) {
        self.counters.bytes_out.fetch_add(t.contents.len() as u64, Relaxed);
        if t.proto == Protocol::Udp {
            let Some(udp) = &self.udp else { return };
            if self.sends_checks && t.contents.first().is_some_and(|b| *b < 4) {
                let _ = self.hints.send((t.destination, route.clone()));
            }
            // A full socket buffer means the machine is saturated. Losing the packet is what UDP
            // would do anyway; blocking would stall every room on this worker.
            if udp.send_to(&t.contents, t.destination).is_err() {
                self.counters.dropped.fetch_add(1, Relaxed);
            }
        } else {
            let sent = match self.tcp.read().get(&t.destination) {
                Some(tx) => tx.try_send(frame(&t.contents)).is_ok(),
                None => false,
            };
            if !sent {
                self.counters.dropped.fetch_add(1, Relaxed);
            }
        }
    }

    /// Our address as the client sees it, chosen by who is asking.
    fn udp_destination(&self, source: SocketAddr) -> Option<SocketAddr> {
        let same = |a: &&SocketAddr| {
            a.is_ipv4() == source.is_ipv4() && a.ip().is_loopback() == source.ip().is_loopback()
        };
        self.udp_local
            .iter()
            .find(same)
            .or_else(|| self.udp_local.iter().find(|a| a.is_ipv4() == source.is_ipv4()))
            .or(self.udp_local.first())
            .copied()
    }

    fn route_for_stun(&self, data: &[u8]) -> Option<Route> {
        let msg = StunMessage::parse(data).ok()?;
        let (ours, _) = msg.split_username()?;
        self.routes.read().get(ours).cloned()
    }

    fn deliver(&self, route: &Route, packet: Packet) {
        self.counters.bytes_in.fetch_add(packet.data.len() as u64, Relaxed);
        if route.shard.queued() > MAX_QUEUED_PACKETS {
            self.counters.dropped.fetch_add(1, Relaxed);
            return;
        }
        route.shard.send(ShardMsg::Packet(packet));
    }

    async fn read_udp(
        self: Arc<Self>,
        socket: UdpReader,
        mut hints: mpsc::UnboundedReceiver<(SocketAddr, Route)>,
        stun_server: Option<String>,
    ) {
        let mut addresses: FxHashMap<SocketAddr, Route> = Default::default();
        let mut buf = vec![0u8; MAX_PACKET];
        let mut cleanup = tokio::time::interval(Duration::from_secs(20));
        let mut stun_id = None;
        loop {
            tokio::select! {
                biased;
                r = socket.readable() => if r.is_err() { continue },
                Some((addr, route)) = hints.recv() => {
                    addresses.entry(addr).or_insert(route);
                    continue;
                }
                _ = cleanup.tick() => {
                    addresses.retain(|_, r| r.alive.load(Relaxed));
                    if let (Some(server), Some(udp)) = (&stun_server, &self.udp) {
                        // Repeating this also keeps the mapping open.
                        stun_id = ask_public_address(udp, server).await;
                    }
                    continue;
                }
            }
            // Take everything that is waiting before going back to the scheduler.
            for _ in 0..256 {
                let (len, source) = match socket.try_recv_from(&mut buf) {
                    Ok(r) => r,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    // Windows reports ICMP errors from earlier sends here.
                    Err(_) => continue,
                };
                let data = &buf[..len];
                while let Ok((addr, route)) = hints.try_recv() {
                    addresses.entry(addr).or_insert(route);
                }
                let Some(&first) = data.first() else { continue };
                if first < 4 {
                    if let Some(route) = self.route_for_stun(data) {
                        addresses.insert(source, route);
                    } else if let Some(public) = public_address(data, stun_id) {
                        if self.reflexive.write().replace(public) != Some(public) {
                            info!(%public, "public UDP address found");
                        }
                        continue;
                    }
                }
                let Some(route) = addresses.get(&source) else { continue };
                let Some(destination) = self.udp_destination(source) else { continue };
                self.deliver(
                    route,
                    Packet {
                        peer: route.peer,
                        proto: Protocol::Udp,
                        source,
                        destination,
                        data: data.to_vec(),
                        at: Instant::now(),
                    },
                );
            }
        }
    }

    async fn accept_tcp(self: Arc<Self>, listener: TcpListener) {
        // Connections that haven't identified themselves yet. Caps what a scanner can hold open.
        let pending = Arc::new(AtomicUsize::new(0));
        loop {
            let (stream, source) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    debug!("TCP accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            if pending.load(Relaxed) > 1_000 {
                continue;
            }
            pending.fetch_add(1, Relaxed);
            let net = self.clone();
            let pending = pending.clone();
            tokio::spawn(async move {
                let _ = stream.set_nodelay(true);
                net.serve_tcp(stream, source, pending).await;
            });
        }
    }

    async fn serve_tcp(self: Arc<Self>, stream: TcpStream, source: SocketAddr, pending: Arc<AtomicUsize>) {
        let (mut read, mut write) = stream.into_split();
        let mut buf = vec![0u8; MAX_PACKET];

        let first = tokio::time::timeout(TCP_IDENTIFY_TIMEOUT, read_frame(&mut read, &mut buf)).await;
        pending.fetch_sub(1, Relaxed);
        let Ok(Ok(mut len)) = first else { return };
        let Some(route) = self.route_for_stun(&buf[..len]) else { return };
        let advertised = self.tcp_local.read().first().copied();
        let Some(destination) = advertised else { return };

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(TCP_QUEUE);
        self.tcp.write().insert(source, tx);
        let writer = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(16_384);
            while let Some(first) = rx.recv().await {
                batch.clear();
                batch.extend_from_slice(&first);
                while batch.len() < 16_384 {
                    let Ok(more) = rx.try_recv() else { break };
                    batch.extend_from_slice(&more);
                }
                if write.write_all(&batch).await.is_err() {
                    break;
                }
            }
        });

        loop {
            if !route.alive.load(Relaxed) {
                break;
            }
            let packet = Packet {
                peer: route.peer,
                proto: Protocol::Tcp,
                source,
                destination,
                data: buf[..len].to_vec(),
                at: Instant::now(),
            };
            self.deliver(&route, packet);
            match tokio::time::timeout(Duration::from_secs(60), read_frame(&mut read, &mut buf)).await {
                Ok(Ok(n)) => len = n,
                _ => break,
            }
        }
        self.tcp.write().remove(&source);
        writer.abort();
    }
}

/// RFC 4571: each packet is preceded by its length.
fn frame(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(data.len() + 2);
    v.extend_from_slice(&(data.len() as u16).to_be_bytes());
    v.extend_from_slice(data);
    v
}

async fn read_frame(r: &mut (impl AsyncReadExt + Unpin), buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let len = r.read_u16().await? as usize;
        if len == 0 {
            continue;
        }
        let Some(target) = buf.get_mut(..len) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        };
        r.read_exact(target).await?;
        return Ok(len);
    }
}

/// Waits for packets, and only for those. Tokio's own socket also asks to hear when it can send
/// again, so on Linux every packet we send would wake one of its threads.
#[cfg(unix)]
struct UdpReader(tokio::io::unix::AsyncFd<UdpSocket>);

#[cfg(unix)]
impl UdpReader {
    fn new(socket: UdpSocket) -> io::Result<Self> {
        // SAFETY: the socket owns its descriptor, and keeps the same one until it is dropped.
        Ok(Self(unsafe { tokio::io::unix::AsyncFd::register_with_interest(socket, Interest::READABLE) }?))
    }
    async fn readable(&self) -> io::Result<()> {
        self.0.readable().await.map(drop)
    }
    fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0.try_io(Interest::READABLE, |s| s.recv_from(buf))
    }
}

#[cfg(not(unix))]
struct UdpReader(tokio::net::UdpSocket);

#[cfg(not(unix))]
impl UdpReader {
    fn new(socket: UdpSocket) -> io::Result<Self> {
        tokio::net::UdpSocket::from_std(socket).map(Self)
    }
    async fn readable(&self) -> io::Result<()> {
        self.0.readable().await
    }
    fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0.try_recv_from(buf)
    }
}

fn bind_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, None)?;
    if addr.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        let _ = s.set_only_v6(false);
    }
    // Room for bursts. The kernel may grant less.
    let _ = s.set_recv_buffer_size(4 << 20);
    let _ = s.set_send_buffer_size(4 << 20);
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    Ok(s.into())
}

/// This machine's address on its default route, plus loopback for local development. Avoids
/// listing interfaces, which some container sandboxes block.
fn own_addresses(bind: IpAddr) -> Vec<IpAddr> {
    if !bind.is_unspecified() {
        return vec![bind];
    }
    let mut out = vec![];
    // Connecting a UDP socket sends nothing. It only selects a route.
    if let Ok(s) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok()
        && let Ok(a) = s.local_addr()
        && !a.ip().is_unspecified()
    {
        out.push(a.ip());
    }
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    if !out.contains(&loopback) {
        out.push(loopback);
    }
    out
}

async fn ask_public_address(socket: &UdpSocket, server: &str) -> Option<[u8; 12]> {
    let addr = tokio::net::lookup_host(server).await.ok()?.find(SocketAddr::is_ipv4)?;
    let id: [u8; 12] = rand::random();
    let mut request = [0u8; 20];
    request[1] = 1; // Binding request
    request[4..8].copy_from_slice(&STUN_COOKIE);
    request[8..20].copy_from_slice(&id);
    socket.send_to(&request, addr).ok()?;
    Some(id)
}

/// Reads the answer to `ask_public_address`. `StunMessage::parse` can't: it refuses answers without
/// MESSAGE-INTEGRITY, and public STUN servers never send that, as they share no password with us.
/// The random id shows that the answer is for us. We ask over IPv4, so only an IPv4 address fits.
fn public_address(data: &[u8], expected: Option<[u8; 12]>) -> Option<SocketAddr> {
    let expected = expected?;
    let (header, mut attributes) = data.split_first_chunk::<20>()?;
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if header[..2] != [1, 1] // Successful binding response
        || header[4..8] != STUN_COOKIE
        || header[8..] != expected
        || length != attributes.len()
        || length % 4 != 0
    {
        return None;
    }
    while let Some((&[k0, k1, l0, l1], rest)) = attributes.split_first_chunk::<4>() {
        let length = usize::from(u16::from_be_bytes([l0, l1]));
        let value = rest.get(..length)?;
        if [k0, k1] == [0, 0x20] {
            // XOR-MAPPED-ADDRESS: a zero, the family (1 is IPv4), then port and address.
            let &[_, 1, p0, p1, a, b, c, d] = value else { return None };
            let [x0, x1, x2, x3] = STUN_COOKIE;
            let ip = Ipv4Addr::new(a ^ x0, b ^ x1, c ^ x2, d ^ x3);
            return Some((ip, u16::from_be_bytes([p0 ^ x0, p1 ^ x1])).into());
        }
        // Values are padded to a multiple of four.
        attributes = rest.get(length.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_oversized_ones_are_refused() {
        let mut data = frame(b"hello");
        data.extend(frame(b""));
        data.extend(frame(b"world"));
        let mut r = &data[..];
        let mut buf = [0u8; 16];
        assert_eq!(read_frame(&mut r, &mut buf).await.unwrap(), 5);
        assert_eq!(read_frame(&mut r, &mut buf).await.unwrap(), 5);
        assert_eq!(&buf[..5], b"world");
        let big = frame(&[0u8; 100]);
        assert!(read_frame(&mut &big[..], &mut buf).await.is_err());
    }

    #[test]
    fn finds_an_own_address_without_listing_interfaces() {
        let a = own_addresses(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert!(a.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert_eq!(own_addresses("10.1.2.3".parse().unwrap()), ["10.1.2.3".parse::<IpAddr>().unwrap()]);
    }

    const ID: [u8; 12] = *b"abcdefghijkl";

    /// An answer as public servers send it, without MESSAGE-INTEGRITY.
    fn stun_answer(attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = vec![];
        for (kind, value) in attributes {
            body.extend(kind.to_be_bytes());
            body.extend((value.len() as u16).to_be_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut data = vec![1, 1];
        data.extend((body.len() as u16).to_be_bytes());
        data.extend(STUN_COOKIE);
        data.extend(ID);
        data.extend(body);
        data
    }

    /// 203.0.113.7:50000, mixed with the cookie.
    const MAPPED: (u16, &[u8]) = (0x20, &[0, 1, 0xE2, 0x42, 0xEA, 0x12, 0xD5, 0x45]);

    #[test]
    fn reads_our_public_address_from_an_answer_without_integrity() {
        let public = Some("203.0.113.7:50000".parse().unwrap());
        assert_eq!(public_address(&stun_answer(&[MAPPED]), Some(ID)), public);
        // Behind an attribute that needs padding, and before one we don't know.
        let data = stun_answer(&[(0x8022, b"hello"), MAPPED, (0x8028, &[1, 2, 3, 4])]);
        assert_eq!(public_address(&data, Some(ID)), public);
    }

    #[test]
    fn ignores_stun_answers_we_did_not_ask_for() {
        let data = stun_answer(&[MAPPED]);
        assert_eq!(public_address(&data, Some(*b"another id!!")), None);
        assert_eq!(public_address(&data, None), None);
        assert_eq!(public_address(&[], None), None);
        // A request, an error, and another cookie.
        for (at, value) in [(0, 0), (1, 0x11), (4, 0)] {
            let mut data = data.clone();
            data[at] = value;
            assert_eq!(public_address(&data, Some(ID)), None);
        }
    }

    #[test]
    fn malformed_stun_answers_are_ignored() {
        let data = stun_answer(&[(0x8022, b"hello"), MAPPED]);
        for len in 0..data.len() {
            let mut cut = data[..len].to_vec();
            assert_eq!(public_address(&cut, Some(ID)), None, "cut to {len}");
            // The same, with a header that agrees with the shorter length.
            if len >= 20 {
                cut[2..4].copy_from_slice(&((len - 20) as u16).to_be_bytes());
                assert_eq!(public_address(&cut, Some(ID)), None, "cut to {len}");
            }
        }
        // Attributes that claim to be longer than the packet, or to have another size than they should.
        for length in [0, 4, 7, 9, 20, u16::MAX] {
            let mut data = stun_answer(&[MAPPED]);
            data[22..24].copy_from_slice(&length.to_be_bytes());
            assert_eq!(public_address(&data, Some(ID)), None, "length {length}");
        }
        assert_eq!(public_address(&stun_answer(&[]), Some(ID)), None);
        // IPv6, which we didn't ask over.
        let mut v6 = [0u8; 20];
        v6[1] = 2;
        assert_eq!(public_address(&stun_answer(&[(0x20, &v6)]), Some(ID)), None);
        // Whatever a single wrong byte does, it must not panic.
        for at in 0..data.len() {
            for value in 0..=u8::MAX {
                let mut data = data.clone();
                data[at] = value;
                public_address(&data, Some(ID));
            }
        }
    }
}
