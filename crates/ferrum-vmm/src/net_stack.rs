/// Minimal user-mode Ethernet/ARP/DHCP responder for `VirtioNet` (10.0.2.0/24).
pub struct UserNetStack {
    gateway_mac: [u8; 6],
    gateway_ip: [u8; 4],
    guest_ip: [u8; 4],
    dns_ip: [u8; 4],
}

impl Default for UserNetStack {
    fn default() -> Self {
        Self {
            gateway_mac: [0x52, 0x54, 0x00, 0x12, 0x35, 0x02],
            gateway_ip: [10, 0, 2, 2],
            guest_ip: [10, 0, 2, 15],
            dns_ip: [8, 8, 8, 8],
        }
    }
}

impl UserNetStack {
    /// Inspects an outgoing Ethernet frame from the guest and returns an optional reply frame.
    pub fn handle_tx_frame(&self, frame: &[u8]) -> Option<Vec<u8>> {
        if frame.len() < 14 {
            return None;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            // ARP (0x0806)
            0x0806 if frame.len() >= 42 => self.handle_arp(frame),
            // IPv4 (0x0800) -> check UDP DHCP (dst port 67)
            0x0800 if frame.len() >= 282 => self.handle_ipv4_dhcp(frame),
            _ => None,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arp_request_for_gateway_returns_reply() {
        let stack = UserNetStack::default();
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
