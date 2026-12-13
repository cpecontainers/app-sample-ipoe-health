//! The IPoE Health Check probe of draft-patterson-intarea-ipoe-health-05
//! section 3.4: a UDP packet whose destination is the gateway's own leased
//! address, sent to the upstream router's MAC. The router routes it back
//! like any packet for that address, without looking inside.
//!
//! Both directions use a packet socket on the WAN interface. The kernel
//! would deliver a packet for a local address to itself without it ever
//! leaving, and it drops a returning packet whose source is a local
//! address as a martian, so neither can go through an ordinary socket.
//! Needs CAP_NET_RAW in the gateway's network namespace.

use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

/// The port the draft's model, BFD Echo, uses (RFC 5881). The draft
/// names none for its own probe.
pub const PORT: u16 = 3785;
const MAGIC: &[u8; 8] = b"IPOE-HC1";
const PAYLOAD: usize = 8 + 4 + 8;
const ETH_P_IP: u16 = 0x0800;

/// The IPv4 and UDP headers and payload of one probe.
pub fn build(src: Ipv4Addr, dst: Ipv4Addr, port: u16, seq: u32, sent_ns: u64) -> Vec<u8> {
    let total = 20 + 8 + PAYLOAD;
    let mut p = Vec::with_capacity(total);
    p.extend_from_slice(&[0x45, 0xc0]); // IPv4, IHL 5, DSCP CS6 as BFD sends
    p.extend_from_slice(&(total as u16).to_be_bytes());
    p.extend_from_slice(&(seq as u16).to_be_bytes());
    p.extend_from_slice(&[0x40, 0x00, 255, 17, 0, 0]); // DF, TTL 255, UDP
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    let sum = checksum(&p, 0);
    p[10..12].copy_from_slice(&sum.to_be_bytes());

    let udp_len = (8 + PAYLOAD) as u16;
    let start = p.len();
    p.extend_from_slice(&(49152 + (seq % 16384) as u16).to_be_bytes());
    p.extend_from_slice(&port.to_be_bytes());
    p.extend_from_slice(&udp_len.to_be_bytes());
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(MAGIC);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&sent_ns.to_be_bytes());
    let mut pseudo = Vec::with_capacity(12);
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.extend_from_slice(&[0, 17]);
    pseudo.extend_from_slice(&udp_len.to_be_bytes());
    let sum = checksum(&p[start..], sum_words(&pseudo));
    let sum = if sum == 0 { 0xffff } else { sum };
    p[start + 6..start + 8].copy_from_slice(&sum.to_be_bytes());
    p
}

/// The sequence number of a probe of ours addressed to `own`, or None.
pub fn parse(packet: &[u8], own: Ipv4Addr, port: u16) -> Option<u32> {
    let ihl = usize::from(packet.first()? & 0x0f) * 4;
    if packet.first()? >> 4 != 4 || packet.get(9)? != &17 || ihl < 20 {
        return None;
    }
    if packet.get(16..20)? != own.octets() {
        return None;
    }
    let udp = packet.get(ihl..)?;
    if u16::from_be_bytes([*udp.get(2)?, *udp.get(3)?]) != port {
        return None;
    }
    let body = udp.get(8..8 + PAYLOAD)?;
    if &body[..8] != MAGIC {
        return None;
    }
    Some(u32::from_be_bytes(body[8..12].try_into().ok()?))
}

fn sum_words(b: &[u8]) -> u32 {
    b.chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum()
}

fn checksum(b: &[u8], initial: u32) -> u16 {
    let mut s = initial + sum_words(b);
    while s > 0xffff {
        s = (s & 0xffff) + (s >> 16);
    }
    !(s as u16)
}

pub struct Socket {
    fd: i32,
    index: u32,
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: a descriptor this struct owns.
        unsafe { libc::close(self.fd) };
    }
}

fn os<T: PartialOrd + Default>(r: T) -> io::Result<T> {
    if r < T::default() {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn link(index: u32, mac: Option<&[u8; 6]>) -> libc::sockaddr_ll {
    // SAFETY: an all-zero sockaddr_ll is valid.
    let mut sa: libc::sockaddr_ll = unsafe { mem::zeroed() };
    sa.sll_family = libc::AF_PACKET as u16;
    sa.sll_protocol = ETH_P_IP.to_be();
    sa.sll_ifindex = index as i32;
    if let Some(m) = mac {
        sa.sll_halen = 6;
        sa.sll_addr[..6].copy_from_slice(m);
    }
    sa
}

impl Socket {
    /// A packet socket on one interface that sees only UDP to `port`.
    pub fn open(index: u32, port: u16) -> io::Result<Socket> {
        // SAFETY: plain socket calls; every pointer passed outlives the call.
        unsafe {
            let fd = os(libc::socket(
                libc::AF_PACKET,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                i32::from(ETH_P_IP.to_be()),
            ))?;
            let s = Socket { fd, index };
            // Data starts at the IP header. UDP, not a later fragment, to
            // `port`: everything else on the WAN stays in the kernel.
            let mut code = [
                libc::sock_filter {
                    code: 0x30,
                    jt: 0,
                    jf: 0,
                    k: 9,
                }, // ldb [9]
                libc::sock_filter {
                    code: 0x15,
                    jt: 0,
                    jf: 6,
                    k: 17,
                }, // jeq udp
                libc::sock_filter {
                    code: 0x28,
                    jt: 0,
                    jf: 0,
                    k: 6,
                }, // ldh [6]
                libc::sock_filter {
                    code: 0x45,
                    jt: 4,
                    jf: 0,
                    k: 0x1fff,
                }, // jset offset
                libc::sock_filter {
                    code: 0xb1,
                    jt: 0,
                    jf: 0,
                    k: 0,
                }, // ldxb 4*([0]&0xf)
                libc::sock_filter {
                    code: 0x48,
                    jt: 0,
                    jf: 0,
                    k: 2,
                }, // ldh [x+2]
                libc::sock_filter {
                    code: 0x15,
                    jt: 0,
                    jf: 1,
                    k: u32::from(port),
                }, // jeq port
                libc::sock_filter {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: 0xffff,
                }, // accept
                libc::sock_filter {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: 0,
                }, // drop
            ];
            let prog = libc::sock_fprog {
                len: code.len() as u16,
                filter: code.as_mut_ptr(),
            };
            os(libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ATTACH_FILTER,
                &prog as *const _ as *const libc::c_void,
                mem::size_of::<libc::sock_fprog>() as u32,
            ))?;
            let sa = link(index, None);
            os(libc::bind(
                fd,
                &sa as *const _ as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_ll>() as u32,
            ))?;
            Ok(s)
        }
    }

    pub fn send(&self, to: &[u8; 6], packet: &[u8]) -> io::Result<()> {
        let sa = link(self.index, Some(to));
        // SAFETY: the buffer and address outlive the call.
        os(unsafe {
            libc::sendto(
                self.fd,
                packet.as_ptr() as *const libc::c_void,
                packet.len(),
                0,
                &sa as *const _ as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_ll>() as u32,
            )
        })
        .map(|_| ())
    }

    /// Waits until `deadline` for probe `seq` to come back.
    pub fn await_return(
        &self,
        own: Ipv4Addr,
        port: u16,
        seq: u32,
        deadline: Instant,
    ) -> io::Result<bool> {
        let mut buf = [0u8; 256];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: one pollfd.
            if os(unsafe { libc::poll(&mut pfd, 1, ms) })? == 0 {
                return Ok(false);
            }
            // SAFETY: an all-zero sockaddr_ll is valid; recvfrom fills it.
            let mut from: libc::sockaddr_ll = unsafe { mem::zeroed() };
            let mut len = mem::size_of::<libc::sockaddr_ll>() as u32;
            // SAFETY: the buffer and address outlive the call.
            let n = os(unsafe {
                libc::recvfrom(
                    self.fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    0,
                    &mut from as *mut _ as *mut libc::sockaddr,
                    &mut len,
                )
            })?;
            // Our own probe on its way out is seen here too.
            if from.sll_pkttype == libc::PACKET_OUTGOING {
                continue;
            }
            if parse(&buf[..n as usize], own, port) == Some(seq) {
                return Ok(true);
            }
        }
    }
}

/// Nanoseconds on a monotonic clock, for the probe's payload.
pub fn now_ns(epoch: Instant) -> u64 {
    Duration::as_nanos(&epoch.elapsed()) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_is_addressed_to_itself_and_parses_back() {
        let own = Ipv4Addr::new(10, 1, 1, 10);
        let p = build(own, own, PORT, 7, 123);
        assert_eq!(p.len(), 48);
        assert_eq!(&p[12..16], &own.octets());
        assert_eq!(&p[16..20], &own.octets());
        assert_eq!(p[8], 255);
        assert_eq!(checksum(&p[..20], 0), 0, "IPv4 header checksum");
        assert_eq!(parse(&p, own, PORT), Some(7));
    }

    #[test]
    fn the_udp_checksum_verifies() {
        let own = Ipv4Addr::new(192, 0, 2, 1);
        let p = build(own, own, PORT, 1, 0);
        let mut pseudo = own.octets().to_vec();
        pseudo.extend_from_slice(&own.octets());
        pseudo.extend_from_slice(&[0, 17, 0, 28]);
        assert_eq!(checksum(&p[20..], sum_words(&pseudo)), 0);
    }

    #[test]
    fn a_router_decrementing_ttl_still_matches() {
        let own = Ipv4Addr::new(10, 1, 1, 10);
        let mut p = build(own, own, PORT, 9, 0);
        p[8] = 254;
        assert_eq!(parse(&p, own, PORT), Some(9));
    }

    #[test]
    fn someone_elses_packet_is_not_a_return() {
        let own = Ipv4Addr::new(10, 1, 1, 10);
        let other = build(own, Ipv4Addr::new(10, 1, 1, 11), PORT, 1, 0);
        assert_eq!(parse(&other, own, PORT), None);
        let mut wrong = build(own, own, PORT, 1, 0);
        wrong[28] = b'X';
        assert_eq!(parse(&wrong, own, PORT), None);
        assert_eq!(parse(&build(own, own, 9999, 1, 0), own, PORT), None);
        assert_eq!(parse(&[0x45, 0, 0], own, PORT), None);
    }
}
