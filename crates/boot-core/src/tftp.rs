// SPDX-License-Identifier: MIT OR Apache-2.0
//! A TFTP client (RFC 1350 with the blksize and tsize options of RFC 2348/2349) as a state machine with no I/O (F-SDK-2427): the loader's
//! network source for its kernel, device tree and RAM disk. `Client` turns packets into packets; `get` drives it over any `Transport`
//! (the UEFI program supplies one over the firmware's UDP service; the tests use a loopback socket); `fetch_set` fetches a list of files and
//! refuses any whose SHA-256 differs from the digest in the list. Plain TFTP is neither secret nor authenticated: the digests are the
//! only integrity check, and they must come from a trusted source (the signed boot configuration), never from the TFTP server itself.
//!
//! To remove: delete this file, `sha256.rs` and their two lines in lib.rs.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::sha256::{sha256, hex};

const RRQ: u16 = 1;
const DATA: u16 = 3;
const ACK: u16 = 4;
const ERROR: u16 = 5;
const OACK: u16 = 6;
/// Resends of the last packet before the transfer is given up.
pub const MAX_RETRIES: u32 = 5;
/// The block size asked for: 1428 fits one Ethernet frame without fragmentation (1500 - 20 IP - 8 UDP - 4 TFTP header - 40 spare).
pub const DEFAULT_BLKSIZE: u16 = 1428;

/// What the driver must do after a packet or a time-out.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Send these bytes to the server (to its transfer port once known) and wait for the next packet.
    Send(Vec<u8>),
    /// A packet to ignore (wrong port, stray, out of order): keep waiting, send nothing.
    Ignore,
    /// The whole file has arrived; the last ACK, if any, is in the `Send` before this (see `Client::final_ack`).
    Done,
    /// The transfer failed; the text says why. The client must not be used again.
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    /// RRQ sent, nothing heard.
    Requested,
    /// Receiving data blocks.
    Receiving,
    Finished,
    Dead,
}

pub struct Client {
    name: String,
    blksize: usize,
    max_bytes: usize,
    state: State,
    /// The server's transfer port (its TID), fixed by the first reply; other ports are ignored.
    server_port: Option<u16>,
    /// The next block number expected (wraps at 65536; RFC 1350 leaves the wrap undefined, servers and clients wrap to 0).
    next: u16,
    data: Vec<u8>,
    tsize: Option<u64>,
    last_sent: Vec<u8>,
    retries: u32,
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}

fn ack(block: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(4);
    put_u16(&mut v, ACK);
    put_u16(&mut v, block);
    v
}

impl Client {
    /// `name`: the file; `blksize`: the block size to ask for (8 to 65464); `max_bytes`: more than this is refused (no unbounded memory).
    pub fn new(name: &str, blksize: u16, max_bytes: usize) -> Result<Client, String> {
        if name.is_empty() || name.len() > 200 || name.bytes().any(|b| b == 0) || name.contains('\\') {
            return Err("the file name is empty, too long, or holds a NUL or a backslash".to_string());
        }
        if !(8..=65464).contains(&blksize) {
            return Err("the block size must be 8 to 65464".to_string());
        }
        Ok(Client { name: name.to_string(), blksize: blksize as usize, max_bytes, state: State::Requested, server_port: None, next: 1, data: Vec::new(), tsize: None, last_sent: Vec::new(), retries: 0 })
    }

    /// The read request: RRQ, the name, `octet`, `blksize` and `tsize 0` (the server answers with the real size).
    pub fn request(&mut self) -> Vec<u8> {
        let mut v = Vec::new();
        put_u16(&mut v, RRQ);
        for part in [self.name.as_str(), "octet", "blksize", &self.blksize.to_string(), "tsize", "0"] {
            v.extend_from_slice(part.as_bytes());
            v.push(0);
        }
        self.last_sent = v.clone();
        v
    }

    /// The bytes received so far (the whole file after `Done`).
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// The size the server announced with the tsize option, if it did.
    pub fn announced(&self) -> Option<u64> {
        self.tsize
    }

    fn fail(&mut self, why: String) -> Step {
        self.state = State::Dead;
        Step::Failed(why)
    }

    fn send(&mut self, v: Vec<u8>) -> Step {
        self.last_sent = v.clone();
        self.retries = 0;
        Step::Send(v)
    }

    /// A packet came from the server's UDP port `from_port`.
    pub fn on_packet(&mut self, pkt: &[u8], from_port: u16) -> Step {
        if matches!(self.state, State::Finished | State::Dead) || pkt.len() < 4 {
            return Step::Ignore;
        }
        if let Some(p) = self.server_port {
            if p != from_port {
                return Step::Ignore; // a stray sender (RFC 1350: its own error, not ours to answer)
            }
        }
        let op = u16::from_be_bytes([pkt[0], pkt[1]]);
        match op {
            ERROR => {
                let text = pkt[4..].split(|&b| b == 0).next().unwrap_or(&[]);
                let why = String::from_utf8_lossy(text).into_owned();
                self.fail(alloc::format!("the server refused {}: {} (error {})", self.name, why, u16::from_be_bytes([pkt[2], pkt[3]])))
            }
            OACK if self.state == State::Requested => {
                self.server_port = Some(from_port);
                match parse_oack(&pkt[2..]) {
                    Err(e) => self.fail(e),
                    Ok((blk, tsize)) => {
                        if let Some(b) = blk {
                            if b == 0 || b > self.blksize {
                                return self.fail("the server answered with a block size larger than asked".to_string());
                            }
                            self.blksize = b;
                        } else {
                            self.blksize = 512; // the server ignored the option: the default block size
                        }
                        self.tsize = tsize;
                        if tsize.is_some_and(|t| t > self.max_bytes as u64) {
                            return self.fail(alloc::format!("{} is {} bytes, more than the limit of {}", self.name, tsize.unwrap_or(0), self.max_bytes));
                        }
                        self.state = State::Receiving;
                        self.send(ack(0))
                    }
                }
            }
            DATA => {
                if self.state == State::Requested {
                    // a server without options: DATA block 1 straight away, blocks of 512
                    self.server_port = Some(from_port);
                    self.blksize = 512;
                    self.state = State::Receiving;
                }
                let block = u16::from_be_bytes([pkt[2], pkt[3]]);
                let payload = &pkt[4..];
                if block == self.next {
                    if payload.len() > self.blksize {
                        return self.fail("a data block is larger than the block size".to_string());
                    }
                    if self.data.len() + payload.len() > self.max_bytes {
                        return self.fail(alloc::format!("{} is longer than the limit of {} bytes", self.name, self.max_bytes));
                    }
                    self.data.extend_from_slice(payload);
                    self.next = self.next.wrapping_add(1);
                    let a = ack(block);
                    if payload.len() < self.blksize {
                        if let Some(t) = self.tsize {
                            if t != self.data.len() as u64 {
                                return self.fail(alloc::format!("{} arrived with {} bytes but the server announced {}", self.name, self.data.len(), t));
                            }
                        }
                        self.state = State::Finished;
                        self.last_sent = a;
                        return Step::Done;
                    }
                    self.send(a)
                } else if block == self.next.wrapping_sub(1) {
                    Step::Send(ack(block)) // our ACK was lost: the server resent; answer again, no new data
                } else {
                    Step::Ignore
                }
            }
            _ => Step::Ignore,
        }
    }

    /// The final ACK (the last block's), which the driver sends after `Done` so the server can end cleanly.
    pub fn final_ack(&self) -> Option<&[u8]> {
        if self.state == State::Finished { Some(&self.last_sent) } else { None }
    }

    /// No packet came in time: send the last packet again, up to `MAX_RETRIES` times.
    pub fn on_timeout(&mut self) -> Step {
        if matches!(self.state, State::Finished | State::Dead) {
            return Step::Ignore;
        }
        if self.retries >= MAX_RETRIES {
            return self.fail(alloc::format!("no answer for {} after {} tries", self.name, MAX_RETRIES + 1));
        }
        self.retries += 1;
        Step::Send(self.last_sent.clone())
    }
}

/// Reads the options of an OACK (after the opcode): (blksize, tsize). Anything but those two is an error (the client asked for no more).
fn parse_oack(body: &[u8]) -> Result<(Option<usize>, Option<u64>), String> {
    let mut parts = body.split(|&b| b == 0);
    let (mut blk, mut tsize) = (None, None);
    while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
        if k.is_empty() {
            break;
        }
        let key = String::from_utf8_lossy(k).to_ascii_lowercase();
        let val = core::str::from_utf8(v).ok().and_then(|t| t.parse::<u64>().ok()).ok_or_else(|| alloc::format!("the option {key} has no number"))?;
        match key.as_str() {
            "blksize" => blk = Some(val as usize),
            "tsize" => tsize = Some(val),
            _ => return Err(alloc::format!("the server answered with an option that was not asked for: {key}")),
        }
    }
    Ok((blk, tsize))
}

/// What a driver needs from the network: one UDP socket aimed at one server.
pub trait Transport {
    /// Sends to the server's well-known port (`port` None) or to its transfer port.
    fn send(&mut self, port: Option<u16>, bytes: &[u8]) -> Result<(), String>;
    /// Waits up to `ms` for a packet; the sender's port and the bytes, or None on time-out.
    fn recv(&mut self, ms: u32) -> Option<(u16, Vec<u8>)>;
}

/// Fetches one file. `want`: the SHA-256 the bytes must have (refused otherwise, nothing returned).
pub fn get(t: &mut dyn Transport, name: &str, max_bytes: usize, want: &[u8; 32], timeout_ms: u32) -> Result<Vec<u8>, String> {
    let mut c = Client::new(name, DEFAULT_BLKSIZE, max_bytes)?;
    let mut port: Option<u16> = None;
    t.send(None, &c.request())?;
    loop {
        let step = match t.recv(timeout_ms) {
            Some((p, pkt)) => {
                let s = c.on_packet(&pkt, p);
                if port.is_none() && c.server_port.is_some() {
                    port = c.server_port;
                }
                s
            }
            None => c.on_timeout(),
        };
        match step {
            Step::Send(b) => t.send(port, &b)?,
            Step::Ignore => {}
            Step::Failed(e) => return Err(e),
            Step::Done => {
                if let Some(a) = c.final_ack() {
                    let _ = t.send(port, a); // best effort: the data is complete whether or not the server hears it
                }
                break;
            }
        }
    }
    let have = sha256(c.data());
    if &have != want {
        return Err(alloc::format!("{} does not match its checksum (got {}, wanted {}); it was thrown away", name, hex(&have), hex(want)));
    }
    Ok(c.data)
}

/// One file of a network boot: the name on the server and the digest it must have.
pub struct Wanted<'a> {
    pub name: &'a str,
    pub sha256: [u8; 32],
    pub max_bytes: usize,
}

/// Fetches every file of the list in order and returns them in the same order; the first failure ends it (no half set is returned).
pub fn fetch_set(t: &mut dyn Transport, list: &[Wanted], timeout_ms: u32) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::with_capacity(list.len());
    for w in list {
        out.push(get(t, w.name, w.max_bytes, &w.sha256, timeout_ms)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    // ---- the pure state machine, with hand-built packets ----
    fn data(block: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 3];
        v.extend_from_slice(&block.to_be_bytes());
        v.extend_from_slice(payload);
        v
    }
    fn oack(opts: &[(&str, &str)]) -> Vec<u8> {
        let mut v = vec![0, 6];
        for (k, x) in opts {
            v.extend_from_slice(k.as_bytes());
            v.push(0);
            v.extend_from_slice(x.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn the_request_names_the_file_octet_and_the_two_options() {
        let mut c = Client::new("pi/kernel8.img", 1428, 1 << 20).unwrap();
        assert_eq!(c.request(), b"\x00\x01pi/kernel8.img\0octet\0blksize\01428\0tsize\00\0".to_vec());
        for bad in ["", "a\0b", "a\\b"] {
            assert!(Client::new(bad, 512, 10).is_err(), "{bad:?}");
        }
        assert!(Client::new("x", 7, 10).is_err());
    }

    #[test]
    fn a_transfer_with_options_ends_on_the_short_block() {
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        assert_eq!(c.on_packet(&oack(&[("blksize", "8"), ("tsize", "11")]), 5000), Step::Send(vec![0, 4, 0, 0]));
        assert_eq!(c.announced(), Some(11));
        assert_eq!(c.on_packet(&data(1, b"12345678"), 5000), Step::Send(vec![0, 4, 0, 1]));
        assert_eq!(c.on_packet(&data(2, b"abc"), 5000), Step::Done);
        assert_eq!(c.final_ack(), Some(&[0u8, 4, 0, 2][..]));
        assert_eq!(c.data(), b"12345678abc");
    }

    #[test]
    fn a_server_that_ignores_the_options_sends_data_at_512() {
        let mut c = Client::new("f", 1428, 10_000).unwrap();
        c.request();
        let full = vec![7u8; 512];
        assert_eq!(c.on_packet(&data(1, &full), 6000), Step::Send(vec![0, 4, 0, 1]));
        assert_eq!(c.on_packet(&data(2, &[1, 2]), 6000), Step::Done);
        assert_eq!(c.data().len(), 514);
    }

    #[test]
    fn a_resent_block_is_acked_again_but_not_stored_twice_and_a_stray_port_is_ignored() {
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        c.on_packet(&oack(&[("blksize", "8")]), 5000);
        c.on_packet(&data(1, b"12345678"), 5000);
        assert_eq!(c.on_packet(&data(1, b"12345678"), 5000), Step::Send(vec![0, 4, 0, 1]));
        assert_eq!(c.data().len(), 8);
        assert_eq!(c.on_packet(&data(2, b"zzzzzzzz"), 5001), Step::Ignore, "another port");
        assert_eq!(c.on_packet(&data(9, b"zzzzzzzz"), 5000), Step::Ignore, "a block from the future");
        assert_eq!(c.data().len(), 8);
    }

    #[test]
    fn the_block_number_wraps_after_65535() {
        let mut c = Client::new("f", 8, 10_000_000).unwrap();
        c.request();
        c.on_packet(&oack(&[("blksize", "8")]), 1);
        for i in 1..=65535u32 {
            assert!(matches!(c.on_packet(&data(i as u16, b"12345678"), 1), Step::Send(_)));
        }
        assert_eq!(c.on_packet(&data(0, b"12345678"), 1), Step::Send(vec![0, 4, 0, 0]), "block 65536 is numbered 0");
        assert_eq!(c.on_packet(&data(1, b"end"), 1), Step::Done);
        assert_eq!(c.data().len(), 65536 * 8 + 3);
    }

    #[test]
    fn refusals_and_limits() {
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        assert!(matches!(c.on_packet(b"\0\x05\0\x01file not found\0", 9), Step::Failed(m) if m.contains("file not found")));
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        assert!(matches!(c.on_packet(&oack(&[("blksize", "8"), ("tsize", "101")]), 9), Step::Failed(m) if m.contains("limit")), "announced too big");
        let mut c = Client::new("f", 8, 10).unwrap();
        c.request();
        c.on_packet(&oack(&[("blksize", "8")]), 9);
        c.on_packet(&data(1, b"12345678"), 9);
        assert!(matches!(c.on_packet(&data(2, b"12345678"), 9), Step::Failed(m) if m.contains("longer than")), "grew past the limit");
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        assert!(matches!(c.on_packet(&oack(&[("blksize", "9")]), 9), Step::Failed(_)), "larger than asked");
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        assert!(matches!(c.on_packet(&oack(&[("windowsize", "4")]), 9), Step::Failed(m) if m.contains("not asked for")));
        let mut c = Client::new("f", 8, 100).unwrap();
        c.request();
        c.on_packet(&oack(&[("blksize", "8"), ("tsize", "20")]), 9);
        c.on_packet(&data(1, b"12345678"), 9);
        assert!(matches!(c.on_packet(&data(2, b"abc"), 9), Step::Failed(m) if m.contains("announced")), "announced 20, got 11");
    }

    #[test]
    fn a_timeout_resends_then_gives_up() {
        let mut c = Client::new("f", 8, 100).unwrap();
        let rrq = c.request();
        for _ in 0..MAX_RETRIES {
            assert_eq!(c.on_timeout(), Step::Send(rrq.clone()));
        }
        assert!(matches!(c.on_timeout(), Step::Failed(m) if m.contains("no answer")));
        assert_eq!(c.on_timeout(), Step::Ignore, "a dead client stays dead");
    }

    // ---- the driver over a real loopback socket against a small server written here (not the client's own code) ----
    /// Serves `files` (name, bytes) to every RRQ on its own thread; `drop_first_data`: loses the first DATA packet of each transfer
    /// once (so the client's time-out and resend path runs); `with_options`: answers the options like a real server.
    fn spawn_server(files: Vec<(&'static str, Vec<u8>)>, with_options: bool, drop_first_data: bool, stop: Arc<AtomicBool>) -> u16 {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let port = sock.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::SeqCst) {
                let Ok((n, peer)) = sock.recv_from(&mut buf) else { continue };
                let req = buf[..n].to_vec();
                let files = files.clone();
                std::thread::spawn(move || {
                    let parts: Vec<&[u8]> = req[2..].split(|&b| b == 0).collect();
                    let name = std::str::from_utf8(parts[0]).unwrap().to_string();
                    let t = UdpSocket::bind("127.0.0.1:0").unwrap();
                    t.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                    t.connect(peer).unwrap();
                    let Some((_, body)) = files.iter().find(|(n, _)| *n == name) else {
                        t.send(b"\0\x05\0\x01file not found\0").unwrap();
                        return;
                    };
                    let mut blk = 512usize;
                    if with_options {
                        let asked = parts.iter().position(|p| p.eq_ignore_ascii_case(b"blksize")).map(|i| std::str::from_utf8(parts[i + 1]).unwrap().parse::<usize>().unwrap());
                        blk = asked.unwrap_or(512).min(1000); // the server's own cap: smaller than asked
                        t.send(&oack(&[("blksize", &blk.to_string()), ("tsize", &body.len().to_string())])).unwrap();
                        let mut b = [0u8; 16];
                        t.recv(&mut b).unwrap();
                    }
                    let mut dropped = !drop_first_data;
                    let mut n: usize = 0;
                    loop {
                        let start = n * blk;
                        let end = (start + blk).min(body.len());
                        let pkt = data(((n + 1) & 0xffff) as u16, &body[start..end]);
                        let last = end - start < blk;
                        loop {
                            if dropped {
                                t.send(&pkt).unwrap();
                            } else {
                                dropped = true;
                            }
                            let mut b = [0u8; 16];
                            // only the ACK of this very block ends the wait; anything else (a resent ACK of the block before) means resend
                            match t.recv(&mut b) {
                                Ok(k) if k == 4 && u16::from_be_bytes([b[2], b[3]]) == ((n + 1) & 0xffff) as u16 => break,
                                _ => dropped = true,
                            }
                        }
                        if last {
                            return;
                        }
                        n += 1;
                    }
                });
            }
        });
        port
    }

    struct Udp {
        sock: UdpSocket,
        server: u16,
    }
    impl Transport for Udp {
        fn send(&mut self, port: Option<u16>, bytes: &[u8]) -> Result<(), String> {
            self.sock.send_to(bytes, ("127.0.0.1", port.unwrap_or(self.server))).map(|_| ()).map_err(|e| e.to_string())
        }
        fn recv(&mut self, ms: u32) -> Option<(u16, Vec<u8>)> {
            self.sock.set_read_timeout(Some(Duration::from_millis(ms as u64))).unwrap();
            let mut b = [0u8; 2048];
            self.sock.recv_from(&mut b).ok().map(|(n, from)| (from.port(), b[..n].to_vec()))
        }
    }
    fn blob(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }
    fn client_for(port: u16) -> Udp {
        Udp { sock: UdpSocket::bind("127.0.0.1:0").unwrap(), server: port }
    }

    #[test]
    fn a_set_of_files_is_fetched_over_loopback_and_checked_by_sha() {
        let files = vec![("kernel8.img", blob(300_017)), ("bcm2712d0-rpi-5-b.dtb", blob(30_000)), ("initrd", blob(1_000))];
        let stop = Arc::new(AtomicBool::new(false));
        let port = spawn_server(files.clone(), true, false, stop.clone());
        let list: Vec<Wanted> = files.iter().map(|(n, b)| Wanted { name: n, sha256: sha256(b), max_bytes: 1 << 20 }).collect();
        let got = fetch_set(&mut client_for(port), &list, 1000).expect("set");
        for (g, (_, want)) in got.iter().zip(&files) {
            assert_eq!(g, want);
        }
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_lost_packet_is_recovered_and_a_server_without_options_works() {
        let f = vec![("a", blob(5_000))];
        let stop = Arc::new(AtomicBool::new(false));
        let port = spawn_server(f.clone(), true, true, stop.clone());
        assert_eq!(get(&mut client_for(port), "a", 1 << 20, &sha256(&f[0].1), 150).unwrap(), f[0].1, "first DATA dropped once");
        let port = spawn_server(f.clone(), false, false, stop.clone());
        assert_eq!(get(&mut client_for(port), "a", 1 << 20, &sha256(&f[0].1), 500).unwrap(), f[0].1, "no OACK, 512-byte blocks");
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_wrong_digest_a_missing_file_and_a_silent_server_are_errors_and_return_nothing() {
        let f = vec![("a", blob(3_000))];
        let stop = Arc::new(AtomicBool::new(false));
        let port = spawn_server(f.clone(), true, false, stop.clone());
        let mut bad = sha256(&f[0].1);
        bad[0] ^= 1;
        let e = get(&mut client_for(port), "a", 1 << 20, &bad, 500).unwrap_err();
        assert!(e.contains("does not match its checksum") && e.contains("thrown away"), "{e}");
        let e = get(&mut client_for(port), "nope", 1 << 20, &bad, 500).unwrap_err();
        assert!(e.contains("file not found"), "{e}");
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap(); // nobody answers on this port
        let e = get(&mut client_for(silent.local_addr().unwrap().port()), "a", 1 << 20, &bad, 20).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        // a set fails whole on its first bad file
        let list = [Wanted { name: "a", sha256: sha256(&f[0].1), max_bytes: 1 << 20 }, Wanted { name: "nope", sha256: bad, max_bytes: 10 }];
        assert!(fetch_set(&mut client_for(port), &list, 500).is_err());
        stop.store(true, Ordering::SeqCst);
    }
}
