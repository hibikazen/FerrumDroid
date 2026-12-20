use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::adb_bridge::AdbBridge;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    Closed,
    SynSent,
    Established,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpNatKey {
    guest_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
}

enum OutboundTcpState {
    Connecting(Arc<Mutex<Option<std::io::Result<TcpStream>>>>),
    Established(TcpStream),
}

struct OutboundTcpConn {
    state: OutboundTcpState,
    host_seq: u32,
    guest_seq: u32,
    last_active: Instant,
}

struct UdpNatEntry {
    sock: UdpSocket,
    last_active: Instant,
}

/// Minimal user-mode Ethernet/ARP/DHCP + ADB & internet NAT forwarder for `VirtioNet` (10.0.2.0/24).
pub struct UserNetStack {
    gateway_mac: [u8; 6],
    guest_mac: [u8; 6],
    gateway_ip: [u8; 4],
    guest_ip: [u8; 4],
    dns_ip: [u8; 4],
    adb: Option<Arc<AdbBridge>>,
    adb_session_id: u64,
    tcp_state: TcpState,
    syn_sent_at: Option<Instant>,
    host_port: u16,
    host_seq: u32,
    guest_seq: u32,
    pending_to_guest: Vec<u8>,
    udp_nat: HashMap<(u16, [u8; 4], u16), UdpNatEntry>,
    tcp_nat: HashMap<TcpNatKey, OutboundTcpConn>,
}

impl Default for UserNetStack {
    fn default() -> Self {
        Self {
            gateway_mac: [0x52, 0x54, 0x00, 0x12, 0x35, 0x02],
            guest_mac: [0x52, 0x54, 0x00, 0xFE, 0x44, 0x01],
            gateway_ip: [10, 0, 2, 2],
            guest_ip: [10, 0, 2, 15],
            dns_ip: [8, 8, 8, 8],
            adb: None,
            adb_session_id: 0,
            tcp_state: TcpState::Closed,
            syn_sent_at: None,
            host_port: 55555,
            host_seq: 0x1000_0000,
            guest_seq: 0,
            pending_to_guest: Vec::new(),
            udp_nat: HashMap::new(),
            tcp_nat: HashMap::new(),
        }
    }
}

impl UserNetStack {
    pub fn with_adb_bridge(adb: Arc<AdbBridge>) -> Self {
        Self {
            adb: Some(adb),
            ..Self::default()
        }
    }

    /// Polls `AdbBridge` for host->guest bytes and emits TCP SYN / PSH+ACK frames.
    pub fn poll(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if let Some(adb) = &self.adb {
            let sid = adb.session_id();
            if sid != self.adb_session_id {
                self.adb_session_id = sid;
                self.tcp_state = TcpState::Closed;
                self.syn_sent_at = None;
                self.pending_to_guest.clear();
            }
            let incoming = adb.take_incoming();
            if !incoming.is_empty() {
                self.pending_to_guest.extend_from_slice(&incoming);
            }
        }
        if self.tcp_state == TcpState::SynSent {
            if let Some(t) = self.syn_sent_at {
                if t.elapsed() >= Duration::from_millis(500) {
                    self.tcp_state = TcpState::Closed;
                    self.syn_sent_at = None;
                }
            }
        }
        if !self.pending_to_guest.is_empty() {
            match self.tcp_state {
                TcpState::Closed => {
                    self.host_port = if self.host_port >= 60000 { 55555 } else { self.host_port + 1 };
                    self.host_seq = 0x1000_0000;
                    self.guest_seq = 0;
                    self.tcp_state = TcpState::SynSent;
                    self.syn_sent_at = Some(Instant::now());
                    out.push(self.build_tcp_frame(0x02, &[])); // SYN
                }
                TcpState::SynSent => {}
                TcpState::Established => {
                    let n = self.pending_to_guest.len().min(32 * 1024);
                    let data: Vec<u8> = self.pending_to_guest.drain(..n).collect();
                    for chunk in data.chunks(1400) {
                        out.push(self.build_tcp_frame(0x18, chunk)); // PSH | ACK
                        self.host_seq = self.host_seq.wrapping_add(chunk.len() as u32);
                    }
                }
            }
        }
        self.poll_udp_nat(&mut out);
        self.poll_tcp_nat(&mut out);
        out
    }

    fn poll_udp_nat(&mut self, out: &mut Vec<Vec<u8>>) {
        let mut buf = [0u8; 2048];
        let mut expired = Vec::new();
        let mut replies = Vec::new();
        for (&(guest_port, dst_ip, dst_port), entry) in &mut self.udp_nat {
            for _ in 0..8 {
                match entry.sock.recv_from(&mut buf) {
                    Ok((n, _)) if n > 0 => {
                        entry.last_active = Instant::now();
                        replies.push((dst_ip, dst_port, guest_port, buf[..n].to_vec()));
                    }
                    _ => break,
                }
            }
            if entry.last_active.elapsed() >= Duration::from_secs(60) {
                expired.push((guest_port, dst_ip, dst_port));
            }
        }
        for k in expired {
            self.udp_nat.remove(&k);
        }
        for (src_ip, src_port, dst_port, payload) in replies {
            out.push(self.build_ipv4_udp_frame(src_ip, src_port, dst_port, &payload));
        }
    }

    fn poll_tcp_nat(&mut self, out: &mut Vec<Vec<u8>>) {
        let mut to_remove = Vec::new();
        let mut frames_info: Vec<([u8; 4], u16, u16, u32, u32, u8, Vec<u8>)> = Vec::new();
        let mut buf = [0u8; 4096];

        for (&key, conn) in &mut self.tcp_nat {
            let mut connected_stream: Option<TcpStream> = None;
            let mut connect_failed = false;
            if let OutboundTcpState::Connecting(res_arc) = &conn.state {
                if let Ok(mut guard) = res_arc.lock() {
                    if let Some(res) = guard.take() {
                        match res {
                            Ok(s) => connected_stream = Some(s),
                            Err(_) => connect_failed = true,
                        }
                    }
                }
            }
            if connect_failed {
                frames_info.push((
                    key.dst_ip,
                    key.dst_port,
                    key.guest_port,
                    conn.host_seq,
                    conn.guest_seq,
                    0x14, // RST | ACK
                    Vec::new(),
                ));
                to_remove.push(key);
                continue;
            }
            if let Some(s) = connected_stream {
                conn.state = OutboundTcpState::Established(s);
                conn.last_active = Instant::now();
                frames_info.push((
                    key.dst_ip,
                    key.dst_port,
                    key.guest_port,
                    conn.host_seq,
                    conn.guest_seq,
                    0x12, // SYN | ACK
                    Vec::new(),
                ));
                conn.host_seq = conn.host_seq.wrapping_add(1);
                continue;
            }

            if let OutboundTcpState::Established(stream) = &mut conn.state {
                let mut total_read = 0usize;
                while total_read < 16 * 1024 {
                    match stream.read(&mut buf) {
                        Ok(0) => {
                            frames_info.push((
                                key.dst_ip,
                                key.dst_port,
                                key.guest_port,
                                conn.host_seq,
                                conn.guest_seq,
                                0x11, // FIN | ACK
                                Vec::new(),
                            ));
                            conn.host_seq = conn.host_seq.wrapping_add(1);
                            to_remove.push(key);
                            break;
                        }
                        Ok(n) => {
                            conn.last_active = Instant::now();
                            total_read += n;
                            for chunk in buf[..n].chunks(1400) {
                                frames_info.push((
                                    key.dst_ip,
                                    key.dst_port,
                                    key.guest_port,
                                    conn.host_seq,
                                    conn.guest_seq,
                                    0x18, // PSH | ACK
                                    chunk.to_vec(),
                                ));
                                conn.host_seq = conn.host_seq.wrapping_add(chunk.len() as u32);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            frames_info.push((
                                key.dst_ip,
                                key.dst_port,
                                key.guest_port,
                                conn.host_seq,
                                conn.guest_seq,
                                0x14, // RST | ACK
                                Vec::new(),
                            ));
                            to_remove.push(key);
                            break;
                        }
                    }
                }
            }
            if conn.last_active.elapsed() >= Duration::from_secs(120) {
                to_remove.push(key);
            }
        }
        for k in to_remove {
            self.tcp_nat.remove(&k);
        }
        for (src_ip, src_port, dst_port, seq, ack, flags, payload) in frames_info {
            out.push(self.build_ipv4_tcp_frame(src_ip, src_port, dst_port, seq, ack, flags, &payload));
        }
    }

    /// Inspects an outgoing Ethernet frame from the guest and returns an optional reply frame.
    pub fn handle_tx_frame(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        if frame.len() < 14 {
            return None;
        }
        self.guest_mac.copy_from_slice(&frame[6..12]);
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            // ARP (0x0806)
            0x0806 if frame.len() >= 42 => self.handle_arp(frame),
            // IPv4 (0x0800)
            0x0800 if frame.len() >= 34 => {
                if frame[23] == 6 {
                    self.handle_ipv4_tcp(frame)
                } else if frame[23] == 17 {
                    self.handle_ipv4_udp(frame)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn handle_ipv4_tcp(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let ihl = ((frame[14] & 0x0F) as usize) * 4;
        if ihl < 20 || frame.len() < 14 + ihl + 20 {
            return None;
        }
        if &frame[26..30] != self.guest_ip {
            return None;
        }
        let dst_ip: [u8; 4] = frame[30..34].try_into().ok()?;
        let ip_total = u16::from_be_bytes([frame[16], frame[17]]) as usize;
        let tcp_off = 14 + ihl;
        let src_port = u16::from_be_bytes([frame[tcp_off], frame[tcp_off + 1]]);
        let dst_port = u16::from_be_bytes([frame[tcp_off + 2], frame[tcp_off + 3]]);
        let seq = u32::from_be_bytes(frame[tcp_off + 4..tcp_off + 8].try_into().ok()?);
        let data_off = ((frame[tcp_off + 12] >> 4) as usize) * 4;
        let flags = frame[tcp_off + 13];
        let payload_start = tcp_off + data_off;
        let payload_end = (14 + ip_total).min(frame.len());
        let payload = if payload_start < payload_end {
            &frame[payload_start..payload_end]
        } else {
            &[]
        };

        if dst_ip == self.gateway_ip && src_port == 5555 && dst_port == self.host_port {
            if (flags & 0x04) != 0 {
                self.tcp_state = TcpState::Closed;
                return None;
            }
            if self.tcp_state == TcpState::SynSent && (flags & 0x12) == 0x12 {
                self.host_seq = self.host_seq.wrapping_add(1);
                self.guest_seq = seq.wrapping_add(1);
                self.tcp_state = TcpState::Established;
                return Some(self.build_tcp_frame(0x10, &[])); // ACK
            }
            if self.tcp_state == TcpState::Established {
                let mut reply = None;
                if !payload.is_empty() {
                    if let Some(adb) = &self.adb {
                        adb.send_outgoing(payload);
                    }
                    self.guest_seq = seq.wrapping_add(payload.len() as u32);
                    reply = Some(self.build_tcp_frame(0x10, &[])); // ACK
                }
                if (flags & 0x01) != 0 {
                    self.guest_seq = self.guest_seq.wrapping_add(1);
                    self.tcp_state = TcpState::Closed;
                    reply = Some(self.build_tcp_frame(0x11, &[])); // FIN+ACK
                    self.host_seq = self.host_seq.wrapping_add(1);
                }
                return reply;
            }
            return None;
        }

        // Outbound TCP NAT to host/internet
        if dst_ip == self.gateway_ip {
            return None;
        }
        let key = TcpNatKey {
            guest_port: src_port,
            dst_ip,
            dst_port,
        };
        if (flags & 0x04) != 0 {
            self.tcp_nat.remove(&key);
            return None;
        }
        if (flags & 0x02) != 0 && (flags & 0x10) == 0 {
            // New SYN
            let res_slot: Arc<Mutex<Option<std::io::Result<TcpStream>>>> = Arc::new(Mutex::new(None));
            let res_clone = res_slot.clone();
            let target = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(dst_ip), dst_port));
            std::thread::spawn(move || {
                let res = TcpStream::connect_timeout(&target, Duration::from_secs(5)).and_then(|s| {
                    s.set_nonblocking(true)?;
                    let _ = s.set_nodelay(true);
                    Ok(s)
                });
                if let Ok(mut g) = res_clone.lock() {
                    *g = Some(res);
                }
            });
            self.tcp_nat.insert(
                key,
                OutboundTcpConn {
                    state: OutboundTcpState::Connecting(res_slot),
                    host_seq: 0x2000_0000u32.wrapping_add(src_port as u32),
                    guest_seq: seq.wrapping_add(1),
                    last_active: Instant::now(),
                },
            );
            return None;
        }
        let mut remove = false;
        let mut reply_params: Option<(u32, u32, u8)> = None;
        if let Some(conn) = self.tcp_nat.get_mut(&key) {
            conn.last_active = Instant::now();
            if let OutboundTcpState::Established(stream) = &mut conn.state {
                if !payload.is_empty() {
                    if seq == conn.guest_seq {
                        if stream.write_all(payload).is_err() {
                            remove = true;
                            reply_params = Some((conn.host_seq, conn.guest_seq, 0x14));
                        } else {
                            conn.guest_seq = seq.wrapping_add(payload.len() as u32);
                            reply_params = Some((conn.host_seq, conn.guest_seq, 0x10));
                        }
                    } else {
                        reply_params = Some((conn.host_seq, conn.guest_seq, 0x10));
                    }
                }
                if !remove && (flags & 0x01) != 0 {
                    conn.guest_seq = conn.guest_seq.wrapping_add(1);
                    reply_params = Some((conn.host_seq, conn.guest_seq, 0x11));
                    remove = true;
                }
            }
        }
        if remove {
            self.tcp_nat.remove(&key);
        }
        reply_params.map(|(hseq, gseq, rflags)| {
            self.build_ipv4_tcp_frame(dst_ip, dst_port, src_port, hseq, gseq, rflags, &[])
        })
    }

    fn build_tcp_frame(&self, flags: u8, payload: &[u8]) -> Vec<u8> {
        self.build_ipv4_tcp_frame(
            self.gateway_ip,
            self.host_port,
            5555,
            self.host_seq,
            self.guest_seq,
            flags,
            payload,
        )
    }

    fn build_ipv4_tcp_frame(
        &self,
        src_ip: [u8; 4],
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let tcp_len = 20 + payload.len();
        let ip_len = 20 + tcp_len;
        let mut pkt = vec![0u8; 14 + ip_len];

        pkt[0..6].copy_from_slice(&self.guest_mac);
        pkt[6..12].copy_from_slice(&self.gateway_mac);
        pkt[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

        pkt[14] = 0x45;
        pkt[16..18].copy_from_slice(&(ip_len as u16).to_be_bytes());
        pkt[22] = 64;
        pkt[23] = 6; // TCP
        pkt[26..30].copy_from_slice(&src_ip);
        pkt[30..34].copy_from_slice(&self.guest_ip);
        let ip_csum = ipv4_checksum(&pkt[14..34]);
        pkt[24..26].copy_from_slice(&ip_csum.to_be_bytes());

        let t = 34;
        pkt[t..t + 2].copy_from_slice(&src_port.to_be_bytes());
        pkt[t + 2..t + 4].copy_from_slice(&dst_port.to_be_bytes());
        pkt[t + 4..t + 8].copy_from_slice(&seq.to_be_bytes());
        pkt[t + 8..t + 12].copy_from_slice(&ack.to_be_bytes());
        pkt[t + 12] = 5 << 4;
        pkt[t + 13] = flags;
        pkt[t + 14..t + 16].copy_from_slice(&65535u16.to_be_bytes());
        pkt[t + 20..t + 20 + payload.len()].copy_from_slice(payload);

        let tcp_csum = transport_checksum(6, &src_ip, &self.guest_ip, &pkt[t..]);
        pkt[t + 16..t + 18].copy_from_slice(&tcp_csum.to_be_bytes());
        pkt
    }

    fn build_ipv4_udp_frame(
        &self,
        src_ip: [u8; 4],
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let udp_len = 8 + payload.len();
        let ip_len = 20 + udp_len;
        let mut pkt = vec![0u8; 14 + ip_len];

        pkt[0..6].copy_from_slice(&self.guest_mac);
        pkt[6..12].copy_from_slice(&self.gateway_mac);
        pkt[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

        pkt[14] = 0x45;
        pkt[16..18].copy_from_slice(&(ip_len as u16).to_be_bytes());
        pkt[22] = 64;
        pkt[23] = 17; // UDP
        pkt[26..30].copy_from_slice(&src_ip);
        pkt[30..34].copy_from_slice(&self.guest_ip);
        let ip_csum = ipv4_checksum(&pkt[14..34]);
        pkt[24..26].copy_from_slice(&ip_csum.to_be_bytes());

        let u = 34;
        pkt[u..u + 2].copy_from_slice(&src_port.to_be_bytes());
        pkt[u + 2..u + 4].copy_from_slice(&dst_port.to_be_bytes());
        pkt[u + 4..u + 6].copy_from_slice(&(udp_len as u16).to_be_bytes());
        pkt[u + 8..u + 8 + payload.len()].copy_from_slice(payload);

        let csum = transport_checksum(17, &src_ip, &self.guest_ip, &pkt[u..]);
        pkt[u + 6..u + 8].copy_from_slice(&(if csum == 0 { 0xFFFF } else { csum }).to_be_bytes());
        pkt
    }

    fn handle_arp(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let oper = u16::from_be_bytes([frame[20], frame[21]]);
        if oper != 1 {
            return None; // Only ARP Request
        }
        let target_ip = &frame[38..42];
        if target_ip != self.gateway_ip {
            return None;
        }

        let mut reply = vec![0u8; 42];
        reply[0..6].copy_from_slice(&frame[6..12]); // dst MAC = sender MAC
        reply[6..12].copy_from_slice(&self.gateway_mac); // src MAC = gateway
        reply[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        reply[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
        reply[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
        reply[18] = 6;
        reply[19] = 4;
        reply[20..22].copy_from_slice(&2u16.to_be_bytes()); // ARP Reply
        reply[22..28].copy_from_slice(&self.gateway_mac);
        reply[28..32].copy_from_slice(&self.gateway_ip);
        reply[32..38].copy_from_slice(&frame[22..28]);
        reply[38..42].copy_from_slice(&frame[28..32]);
        Some(reply)
    }

    fn handle_ipv4_udp(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let proto = frame[23];
        if proto != 17 {
            return None; // Not UDP
        }
        let ihl = ((frame[14] & 0x0F) as usize) * 4;
        if ihl < 20 || frame.len() < 14 + ihl + 8 {
            return None;
        }
        let udp_off = 14 + ihl;
        let src_port = u16::from_be_bytes([frame[udp_off], frame[udp_off + 1]]);
        let dst_port = u16::from_be_bytes([frame[udp_off + 2], frame[udp_off + 3]]);
        let udp_len = u16::from_be_bytes([frame[udp_off + 4], frame[udp_off + 5]]) as usize;
        if dst_port != 67 {
            if &frame[26..30] != self.guest_ip || udp_len < 8 || frame.len() < udp_off + udp_len {
                return None;
            }
            let dst_ip: [u8; 4] = frame[30..34].try_into().ok()?;
            if dst_ip == [255, 255, 255, 255] || dst_ip == self.gateway_ip {
                return None;
            }
            let payload = &frame[udp_off + 8..udp_off + udp_len];
            let key = (src_port, dst_ip, dst_port);
            if !self.udp_nat.contains_key(&key) {
                if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                    let _ = sock.set_nonblocking(true);
                    self.udp_nat.insert(
                        key,
                        UdpNatEntry {
                            sock,
                            last_active: Instant::now(),
                        },
                    );
                }
            }
            if let Some(entry) = self.udp_nat.get_mut(&key) {
                entry.last_active = Instant::now();
                let target = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(dst_ip), dst_port));
                let _ = entry.sock.send_to(payload, target);
            }
            return None;
        }
        if frame.len() < 14 + ihl + 8 + 240 {
            return None;
        }
        let bootp_off = udp_off + 8;
        if frame[bootp_off] != 1 {
            return None; // Not BOOTREQUEST
        }
        let xid = &frame[bootp_off + 4..bootp_off + 8];
        let chaddr = &frame[bootp_off + 28..bootp_off + 34];

        // Determine DHCP message type (option 53): 1=DISCOVER -> 2=OFFER, 3=REQUEST -> 5=ACK
        let mut msg_type = 5u8;
        let mut opt_i = bootp_off + 240;
        while opt_i < frame.len() {
            let code = frame[opt_i];
            if code == 255 {
                break;
            }
            if code == 0 {
                opt_i += 1;
                continue;
            }
            if opt_i + 1 >= frame.len() {
                break;
            }
            let len = frame[opt_i + 1] as usize;
            if code == 53 && len >= 1 && opt_i + 2 < frame.len() {
                msg_type = if frame[opt_i + 2] == 1 { 2 } else { 5 };
                break;
            }
            opt_i += 2 + len;
        }

        // Build minimal DHCP OFFER/ACK (300-byte BOOTP + options)
        let bootp_len = 240 + 32;
        let udp_len = 8 + bootp_len;
        let ip_len = 20 + udp_len;
        let mut pkt = vec![0u8; 14 + ip_len];

        // Ethernet header (broadcast)
        pkt[0..6].fill(0xFF);
        pkt[6..12].copy_from_slice(&self.gateway_mac);
        pkt[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

        // IPv4 header
        pkt[14] = 0x45;
        pkt[16..18].copy_from_slice(&(ip_len as u16).to_be_bytes());
        pkt[22] = 64; // TTL
        pkt[23] = 17; // UDP
        pkt[26..30].copy_from_slice(&self.gateway_ip);
        pkt[30..34].fill(0xFF);
        let csum = ipv4_checksum(&pkt[14..34]);
        pkt[24..26].copy_from_slice(&csum.to_be_bytes());

        // UDP header
        pkt[34..36].copy_from_slice(&67u16.to_be_bytes());
        pkt[36..38].copy_from_slice(&68u16.to_be_bytes());
        pkt[38..40].copy_from_slice(&(udp_len as u16).to_be_bytes());

        // BOOTP reply
        let b = 42;
        pkt[b] = 2; // BOOTREPLY
        pkt[b + 1] = 1;
        pkt[b + 2] = 6;
        pkt[b + 4..b + 8].copy_from_slice(xid);
        pkt[b + 16..b + 20].copy_from_slice(&self.guest_ip); // yiaddr
        pkt[b + 20..b + 24].copy_from_slice(&self.gateway_ip); // siaddr
        pkt[b + 28..b + 34].copy_from_slice(chaddr);
        pkt[b + 236..b + 240].copy_from_slice(&[99, 130, 83, 99]); // Magic cookie

        // Options
        let o = b + 240;
        pkt[o..o + 3].copy_from_slice(&[53, 1, msg_type]);
        pkt[o + 3..o + 9].copy_from_slice(&[54, 4, 10, 0, 2, 2]); // Server ID
        pkt[o + 9..o + 15].copy_from_slice(&[1, 4, 255, 255, 255, 0]); // Subnet mask
        pkt[o + 15..o + 21].copy_from_slice(&[3, 4, 10, 0, 2, 2]); // Router
        pkt[o + 21..o + 27].copy_from_slice(&[6, 4, self.dns_ip[0], self.dns_ip[1], self.dns_ip[2], self.dns_ip[3]]);
        pkt[o + 27] = 255; // End

        Some(pkt)
    }
}

fn ipv4_checksum(hdr: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in hdr.chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn transport_checksum(proto: u8, src_ip: &[u8; 4], dst_ip: &[u8; 4], seg: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in [
        &src_ip[0..2],
        &src_ip[2..4],
        &dst_ip[0..2],
        &dst_ip[2..4],
    ] {
        sum += u16::from_be_bytes([pair[0], pair[1]]) as u32;
    }
    sum += proto as u32;
    sum += seg.len() as u32;
    let mut chunks = seg.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arp_request_for_gateway_returns_reply() {
        let mut stack = UserNetStack::default();
        let mut req = vec![0u8; 42];
        req[0..6].fill(0xFF);
        req[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0xFE, 0x44, 0x01]);
        req[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        req[20..22].copy_from_slice(&1u16.to_be_bytes());
        req[22..28].copy_from_slice(&[0x52, 0x54, 0x00, 0xFE, 0x44, 0x01]);
        req[28..32].copy_from_slice(&[10, 0, 2, 15]);
        req[38..42].copy_from_slice(&[10, 0, 2, 2]);

        let reply = stack.handle_tx_frame(&req).unwrap();
        assert_eq!(&reply[20..22], &2u16.to_be_bytes());
        assert_eq!(&reply[28..32], &[10, 0, 2, 2]);
    }

    #[test]
    fn udp_nat_forwards_to_host_loopback() {
        let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv_port = srv.local_addr().unwrap().port();
        srv.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        let mut stack = UserNetStack::default();
        let payload = b"DNS?";
        let udp_len = (8 + payload.len()) as u16;
        let ip_len = 20 + udp_len;
        let mut pkt = vec![0u8; 14 + ip_len as usize];
        pkt[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0xFE, 0x44, 0x01]);
        pkt[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        pkt[14] = 0x45;
        pkt[16..18].copy_from_slice(&ip_len.to_be_bytes());
        pkt[23] = 17;
        pkt[26..30].copy_from_slice(&[10, 0, 2, 15]);
        pkt[30..34].copy_from_slice(&[127, 0, 0, 1]);
        pkt[34..36].copy_from_slice(&40000u16.to_be_bytes());
        pkt[36..38].copy_from_slice(&srv_port.to_be_bytes());
        pkt[38..40].copy_from_slice(&udp_len.to_be_bytes());
        pkt[42..].copy_from_slice(payload);

        assert!(stack.handle_tx_frame(&pkt).is_none());
        let mut rbuf = [0u8; 32];
        let (n, peer) = srv.recv_from(&mut rbuf).unwrap();
        assert_eq!(&rbuf[..n], payload);

        srv.send_to(b"OK", peer).unwrap();
        let mut got_reply = false;
        for _ in 0..20 {
            let frames = stack.poll();
            if let Some(f) = frames.first() {
                assert_eq!(&f[26..30], &[127, 0, 0, 1]);
                assert_eq!(&f[42..], b"OK");
                got_reply = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(got_reply);
    }

    #[test]
    fn tcp_nat_forwards_to_host_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let srv_port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut b = [0u8; 16];
                if let Ok(n) = s.read(&mut b) {
                    let _ = s.write_all(&b[..n]);
                }
            }
        });

        let mut stack = UserNetStack::default();
        let mut syn = vec![0u8; 54];
        syn[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0xFE, 0x44, 0x01]);
        syn[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        syn[14] = 0x45;
        syn[16..18].copy_from_slice(&40u16.to_be_bytes());
        syn[23] = 6;
        syn[26..30].copy_from_slice(&[10, 0, 2, 15]);
        syn[30..34].copy_from_slice(&[127, 0, 0, 1]);
        syn[34..36].copy_from_slice(&41000u16.to_be_bytes());
        syn[36..38].copy_from_slice(&srv_port.to_be_bytes());
        syn[38..42].copy_from_slice(&100u32.to_be_bytes());
        syn[46] = 5 << 4;
        syn[47] = 0x02; // SYN
        assert!(stack.handle_tx_frame(&syn).is_none());

        let mut got_syn_ack = false;
        for _ in 0..50 {
            let frames = stack.poll();
            if let Some(f) = frames.first() {
                assert_eq!(f[47] & 0x12, 0x12);
                got_syn_ack = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got_syn_ack);
    }
}
