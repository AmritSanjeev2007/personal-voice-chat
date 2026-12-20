//! Wire protocol, the relay server and the client. Everything runs over one UDP port.
//!
//! Every packet starts with `VC1` and a type byte:
//!   HELLO  client -> server  [muted u8][name utf-8]         sent every second; joins and keeps alive
//!   ROSTER server -> client  [your id][count]([id][muted][name len][name])*
//!   VOICE  client -> server  [seq u32][480 x i16 PCM]       10 ms of 48 kHz mono
//!   VOICE  server -> client  [speaker id][seq u32][480 x i16 PCM]
//!   BYE    either direction  leaving / server closing
//!   FULL   server -> client  no room left

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::state::{FRAME, Link, Member, Shared, lock};

pub const DEFAULT_PORT: u16 = 47800;
pub const MAX_NAME: usize = 32;
const MAX_CLIENTS: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(5);

const HEADER: usize = 4;
const MAGIC: &[u8; 3] = b"VC1";
const HELLO: u8 = 1;
const ROSTER: u8 = 2;
const VOICE: u8 = 3;
const BYE: u8 = 4;
const FULL: u8 = 5;
const VOICE_BODY: usize = 4 + FRAME * 2;

fn packet(kind: u8) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + 1 + VOICE_BODY);
    p.extend_from_slice(MAGIC);
    p.push(kind);
    p
}

fn parse(data: &[u8]) -> Option<(u8, &[u8])> {
    let rest = data.strip_prefix(MAGIC)?;
    rest.split_first().map(|(kind, body)| (*kind, body))
}

/// Trim to at most `MAX_NAME` bytes on a character boundary, without control characters.
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.is_empty() { "Guest".into() } else { out }
}

/// Receive one packet, or `None` on timeout. Windows reports an earlier send to a closed
/// port as an error on the *next receive*, so errors must not end the loop.
fn recv<'a>(socket: &UdpSocket, buf: &'a mut [u8]) -> Option<(&'a [u8], SocketAddr)> {
    match socket.recv_from(buf) {
        Ok((n, from)) => Some((&buf[..n], from)),
        Err(e) => {
            use io::ErrorKind::*;
            if !matches!(e.kind(), WouldBlock | TimedOut | ConnectionReset) {
                thread::sleep(Duration::from_millis(5));
            }
            None
        }
    }
}

// ---------------------------------------------------------------- server

struct Peer {
    id: u8,
    name: String,
    muted: bool,
    seen: Instant,
}

/// Relays each client's voice to every other client.
pub struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    pub port: u16,
}

impl Server {
    pub fn start(port: u16) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        #[cfg(test)]
        let port = socket.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || serve(socket, &flag));
        Ok(Self {
            stop,
            thread: Some(thread),
            #[cfg(test)]
            port,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(socket: UdpSocket, stop: &AtomicBool) {
    let mut peers: HashMap<SocketAddr, Peer> = HashMap::new();
    let mut next_id = 0u8;
    let mut buf = [0u8; 2048];

    while !stop.load(Relaxed) {
        let mut changed = false;
        if let Some((data, from)) = recv(&socket, &mut buf) {
            match parse(data) {
                Some((HELLO, [muted, name @ ..])) => {
                    let name = clean_name(&String::from_utf8_lossy(name));
                    let muted = *muted != 0;
                    if let Some(p) = peers.get_mut(&from) {
                        p.seen = Instant::now();
                        changed = p.muted != muted || p.name != name;
                        p.muted = muted;
                        p.name = name;
                    } else if peers.len() >= MAX_CLIENTS {
                        let _ = socket.send_to(&packet(FULL), from);
                    } else {
                        while peers.values().any(|p| p.id == next_id) {
                            next_id = next_id.wrapping_add(1);
                        }
                        let seen = Instant::now();
                        peers.insert(from, Peer { id: next_id, name, muted, seen });
                        next_id = next_id.wrapping_add(1);
                        changed = true;
                    }
                    // The reply doubles as the client's "server is alive" signal.
                    if !changed && let Some(p) = peers.get(&from) {
                        let _ = socket.send_to(&roster_packet(p.id, &peers), from);
                    }
                }
                Some((VOICE, body)) if body.len() == VOICE_BODY => {
                    if let Some(p) = peers.get_mut(&from) {
                        p.seen = Instant::now();
                        let mut out = packet(VOICE);
                        out.push(p.id);
                        out.extend_from_slice(body);
                        for addr in peers.keys().filter(|a| **a != from) {
                            let _ = socket.send_to(&out, addr);
                        }
                    }
                }
                Some((BYE, _)) => changed = peers.remove(&from).is_some(),
                _ => {}
            }
        }

        let before = peers.len();
        peers.retain(|_, p| p.seen.elapsed() < TIMEOUT);
        if changed || peers.len() != before {
            for (addr, p) in &peers {
                let _ = socket.send_to(&roster_packet(p.id, &peers), addr);
            }
        }
    }

    for addr in peers.keys() {
        let _ = socket.send_to(&packet(BYE), addr);
    }
}

fn roster_packet(your_id: u8, peers: &HashMap<SocketAddr, Peer>) -> Vec<u8> {
    let mut p = packet(ROSTER);
    p.push(your_id);
    p.push(peers.len() as u8);
    for peer in peers.values() {
        p.extend_from_slice(&[peer.id, peer.muted as u8, peer.name.len() as u8]);
        p.extend_from_slice(peer.name.as_bytes());
    }
    p
}

fn parse_roster(body: &[u8]) -> Option<(u8, Vec<Member>)> {
    let (&[my_id, count], mut rest) = body.split_first_chunk::<2>()?;
    let mut members = Vec::new();
    for _ in 0..count {
        let (&[id, muted, len], tail) = rest.split_first_chunk::<3>()?;
        let (name, tail) = tail.split_at_checked(len as usize)?;
        members.push(Member {
            id,
            muted: muted != 0,
            name: String::from_utf8_lossy(name).into_owned(),
        });
        rest = tail;
    }
    members.sort_by_key(|m| m.id);
    Some((my_id, members))
}

// ---------------------------------------------------------------- client

/// A connection to a server. Keeps retrying by itself if the server goes away.
pub struct Client {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Client {
    /// `frames` carries captured 10 ms microphone frames.
    pub fn connect(
        address: &str,
        name: &str,
        shared: Arc<Shared>,
        frames: Receiver<Vec<i16>>,
    ) -> Result<Self, String> {
        let server = resolve(address)?;
        let open = || -> io::Result<(UdpSocket, UdpSocket)> {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            // A connected UDP socket only accepts packets from the server.
            socket.connect(server)?;
            socket.set_read_timeout(Some(Duration::from_millis(200)))?;
            let tx = socket.try_clone()?;
            Ok((socket, tx))
        };
        let (rx, tx) = open().map_err(|e| format!("Cannot reach {server}: {e}"))?;

        let name = clean_name(name);
        let (s1, s2) = (shared.clone(), shared.clone());
        let threads = vec![
            thread::spawn(move || client_send(tx, &name, &s1, frames)),
            thread::spawn(move || client_recv(rx, &s2)),
        ];
        Ok(Self { shared, threads })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Accepts `host` or `host:port`.
fn resolve(address: &str) -> Result<SocketAddr, String> {
    let address = address.trim();
    if address.is_empty() {
        return Err("Enter the host's IP address".into());
    }
    let full = if address.contains(':') {
        address.to_string()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    };
    full.to_socket_addrs()
        .ok()
        .and_then(|mut found| found.find(SocketAddr::is_ipv4))
        .ok_or_else(|| format!("\"{address}\" is not a valid address"))
}

fn client_send(socket: UdpSocket, name: &str, shared: &Shared, frames: Receiver<Vec<i16>>) {
    let mut seq = 0u32;
    let mut last_hello: Option<Instant> = None;
    let mut sent_mute = false;
    while !shared.stop.load(Relaxed) {
        let muted = shared.muted.load(Relaxed);
        if muted != sent_mute || last_hello.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let mut p = packet(HELLO);
            p.push(muted as u8);
            p.extend_from_slice(name.as_bytes());
            let _ = socket.send(&p);
            last_hello = Some(Instant::now());
            sent_mute = muted;
        }
        match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(frame) if !muted && frame.len() == FRAME => {
                let mut p = packet(VOICE);
                p.extend_from_slice(&seq.to_le_bytes());
                p.extend(frame.iter().flat_map(|s| s.to_le_bytes()));
                let _ = socket.send(&p);
                seq = seq.wrapping_add(1);
            }
            Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(50)),
            _ => {}
        }
    }
    let _ = socket.send(&packet(BYE));
}

fn client_recv(socket: UdpSocket, shared: &Shared) {
    let mut buf = [0u8; 2048];
    let mut last_seen = Instant::now();
    while !shared.stop.load(Relaxed) {
        if let Some((data, _)) = recv(&socket, &mut buf) {
            match parse(data) {
                Some((ROSTER, body)) => {
                    if let Some((my_id, members)) = parse_roster(body) {
                        last_seen = Instant::now();
                        lock(&shared.speakers).retain(|id, _| members.iter().any(|m| m.id == *id));
                        *lock(&shared.link) = Link::Connected { my_id, members };
                    }
                }
                Some((VOICE, [id, body @ ..])) if body.len() == VOICE_BODY => {
                    let (seq, pcm) = body.split_at(4);
                    let seq = u32::from_le_bytes([seq[0], seq[1], seq[2], seq[3]]);
                    let samples: Vec<f32> = pcm
                        .chunks_exact(2)
                        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                        .collect();
                    lock(&shared.speakers).entry(*id).or_default().push(seq, &samples);
                }
                Some((BYE, _)) => disconnect(shared, "The host closed the room. Retrying..."),
                Some((FULL, _)) => {
                    last_seen = Instant::now();
                    disconnect(shared, "The room is full. Retrying...");
                }
                _ => {}
            }
        }
        if last_seen.elapsed() > TIMEOUT {
            last_seen = Instant::now();
            disconnect(
                shared,
                "No answer from the host. Check the address and the host's firewall. Retrying...",
            );
        }
    }
}

fn disconnect(shared: &Shared, why: &str) {
    *lock(&shared.link) = Link::Waiting(why.into());
    lock(&shared.speakers).clear();
}

/// This PC's IPv4 addresses, most likely LAN address first.
pub fn local_ips() -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    // Connecting a UDP socket sends nothing; it only makes Windows pick the outgoing adapter.
    if let Ok(s) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok()
        && let Ok(SocketAddr::V4(a)) = s.local_addr()
    {
        ips.push(*a.ip());
    }
    if let Ok(host) = std::env::var("COMPUTERNAME")
        && let Ok(found) = (host.as_str(), 0).to_socket_addrs()
    {
        for a in found {
            if let SocketAddr::V4(a) = a
                && !ips.contains(a.ip())
            {
                ips.push(*a.ip());
            }
        }
    }
    ips.retain(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified());
    ips
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Sender, channel};

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(8);
        while !ok() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn join(port: u16, name: &str) -> (Client, Arc<Shared>, Sender<Vec<i16>>) {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = channel();
        let c = Client::connect(&format!("127.0.0.1:{port}"), name, shared.clone(), rx).unwrap();
        (c, shared, tx)
    }

    fn names(s: &Shared) -> Vec<(String, bool)> {
        match &*lock(&s.link) {
            Link::Connected { members, .. } => {
                members.iter().map(|m| (m.name.clone(), m.muted)).collect()
            }
            _ => vec![],
        }
    }

    fn buffered(s: &Shared) -> usize {
        lock(&s.speakers).values().map(|s| s.buffered()).sum()
    }

    #[test]
    fn voice_reaches_the_other_client_and_not_the_speaker() {
        let server = Server::start(0).unwrap();
        let (_a, sa, mic_a) = join(server.port, "Alice");
        let (b, sb, _mic_b) = join(server.port, "Bob");
        wait_for("both rosters", || names(&sa).len() == 2 && names(&sb).len() == 2);

        for _ in 0..10 {
            mic_a.send(vec![8192; FRAME]).unwrap();
        }
        wait_for("voice", || buffered(&sb) == 10 * FRAME);
        assert_eq!(lock(&sb.speakers).values_mut().next().unwrap().pop(), 0.25);
        assert!(lock(&sa.speakers).is_empty(), "speaker must not hear themself");

        // Muting is announced and stops voice.
        sa.muted.store(true, Relaxed);
        wait_for("mute", || names(&sb).contains(&("Alice".into(), true)));
        let before = buffered(&sb);
        mic_a.send(vec![8192; FRAME]).unwrap();
        thread::sleep(Duration::from_millis(150));
        assert_eq!(buffered(&sb), before);

        drop(b);
        wait_for("Bob to leave", || names(&sa).len() == 1);
    }

    #[test]
    fn client_reconnects_after_host_restart() {
        let server = Server::start(0).unwrap();
        let port = server.port;
        let (_a, sa, _mic) = join(port, "Alice");
        wait_for("join", || names(&sa).len() == 1);
        drop(server);
        wait_for("closed notice", || names(&sa).is_empty());
        let _server = Server::start(port).unwrap();
        wait_for("rejoin", || names(&sa).len() == 1);
    }

    #[test]
    fn garbage_is_ignored() {
        let server = Server::start(0).unwrap();
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        for junk in [&b""[..], b"V", b"VC1", b"VC1\x01", b"VC1\x03abc", b"VC1\xff", &[0; 4000]] {
            let _ = s.send_to(junk, ("127.0.0.1", server.port));
        }
        let (_a, sa, _mic) = join(server.port, "Alice");
        wait_for("join", || names(&sa).len() == 1);
        assert!(parse_roster(&[0, 3, 1, 0, 200, b'x']).is_none());
    }

    #[test]
    fn names_and_addresses() {
        assert_eq!(clean_name("  \n "), "Guest");
        assert!(clean_name(&"é".repeat(40)).len() <= MAX_NAME);
        assert_eq!(resolve("10.0.0.2").unwrap().port(), DEFAULT_PORT);
        assert_eq!(resolve(" 10.0.0.2:99 ").unwrap().port(), 99);
        assert!(resolve("").is_err());
    }
}
