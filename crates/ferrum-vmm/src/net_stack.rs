use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::adb_bridge::AdbBridge;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    Closed,
    SynSent,
    Established,
}

/// Minimal user-mode Ethernet/ARP/DHCP + ADB TCP forwarder for `VirtioNet` (10.0.2.0/24).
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
        if self.pending_to_guest.is_empty() {
            return out;
        }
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
        out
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
                } else if frame.len() >= 282 {
                    self.handle_ipv4_dhcp(frame)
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
        if &frame[26..30] != self.guest_ip || &frame[30..34] != self.gateway_ip {
            return None;
        }
        let ip_total = u16::from_be_bytes([frame[16], frame[17]]) as usize;
        let tcp_off = 14 + ihl;
        let src_port = u16::from_be_bytes([frame[tcp_off], frame[tcp_off + 1]]);
        let dst_port = u16::from_be_bytes([frame[tcp_off + 2], frame[tcp_off + 3]]);
        if src_port != 5555 || dst_port != self.host_port {
            return None;
        }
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

        if (flags & 0x04) != 0 {
            // RST
            self.tcp_state = TcpState::Closed;
            return None;
        }
        if self.tcp_state == TcpState::SynSent && (flags & 0x12) == 0x12 {
            // SYN+ACK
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
                // FIN
                self.guest_seq = self.guest_seq.wrapping_add(1);
                self.tcp_state = TcpState::Closed;
                reply = Some(self.build_tcp_frame(0x11, &[])); // FIN+ACK
                self.host_seq = self.host_seq.wrapping_add(1);
            }
            return reply;
        }
        None
    }

    fn build_tcp_frame(&self, flags: u8, payload: &[u8]) -> Vec<u8> {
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
        pkt[26..30].copy_from_slice(&self.gateway_ip);
        pkt[30..34].copy_from_slice(&self.guest_ip);
        let ip_csum = ipv4_checksum(&pkt[14..34]);
        pkt[24..26].copy_from_slice(&ip_csum.to_be_bytes());

        let t = 34;
        pkt[t..t + 2].copy_from_slice(&self.host_port.to_be_bytes());
        pkt[t + 2..t + 4].copy_from_slice(&5555u16.to_be_bytes());
        pkt[t + 4..t + 8].copy_from_slice(&self.host_seq.to_be_bytes());
        pkt[t + 8..t + 12].copy_from_slice(&self.guest_seq.to_be_bytes());
        pkt[t + 12] = 5 << 4;
        pkt[t + 13] = flags;
        pkt[t + 14..t + 16].copy_from_slice(&65535u16.to_be_bytes());
        pkt[t + 20..t + 20 + payload.len()].copy_from_slice(payload);

        let tcp_csum = tcp_checksum(&self.gateway_ip, &self.guest_ip, &pkt[t..]);
        pkt[t + 16..t + 18].copy_from_slice(&tcp_csum.to_be_bytes());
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

    fn handle_ipv4_dhcp(&self, frame: &[u8]) -> Option<Vec<u8>> {
        let proto = frame[23];
        if proto != 17 {
            return None; // Not UDP
        }
        let ihl = ((frame[14] & 0x0F) as usize) * 4;
        if frame.len() < 14 + ihl + 8 + 240 {
            return None;
        }
        let udp_off = 14 + ihl;
        let dst_port = u16::from_be_bytes([frame[udp_off + 2], frame[udp_off + 3]]);
        if dst_port != 67 {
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

fn tcp_checksum(src_ip: &[u8; 4], dst_ip: &[u8; 4], tcp_seg: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in [
        &src_ip[0..2],
        &src_ip[2..4],
        &dst_ip[0..2],
        &dst_ip[2..4],
    ] {
        sum += u16::from_be_bytes([pair[0], pair[1]]) as u32;
    }
    sum += 6u32; // IPPROTO_TCP
    sum += tcp_seg.len() as u32;
    let mut chunks = tcp_seg.chunks_exact(2);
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
}
