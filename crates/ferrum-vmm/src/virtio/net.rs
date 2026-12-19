use std::collections::VecDeque;

use super::{VirtQueue, VirtioBackend, VRING_DESC_F_WRITE};
use crate::net_stack::UserNetStack;

pub const VIRTIO_NET_ID: u32 = 1;
pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;
pub const VIRTIO_NET_HDR_LEN: usize = 12;

/// VirtIO-Net device providing an Ethernet interface (`eth0`) for Android networking & ADB.
pub struct VirtioNet {
    mac: [u8; 6],
    rx_packets: VecDeque<Vec<u8>>,
    tx_packets: VecDeque<Vec<u8>>,
    net_stack: UserNetStack,
}

impl Default for VirtioNet {
    fn default() -> Self {
        Self::new([0x52, 0x54, 0x00, 0xFE, 0x44, 0x01])
    }
}

impl VirtioNet {
    pub fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            rx_packets: VecDeque::new(),
            tx_packets: VecDeque::new(),
            net_stack: UserNetStack::default(),
        }
    }

    pub fn push_rx_frame(&mut self, frame: Vec<u8>) {
        self.rx_packets.push_back(frame);
    }

    pub fn pop_tx_frame(&mut self) -> Option<Vec<u8>> {
        self.tx_packets.pop_front()
    }

    pub fn process_tx(&mut self, queue: &mut VirtQueue, ram: &mut [u8]) -> usize {
        let mut count = 0;
        while let Some(head) = queue.pop_avail(ram) {
            if let Some(desc) = queue.read_desc(ram, head) {
                let addr = desc.addr as usize;
                let len = desc.len as usize;
                if addr.saturating_add(len) <= ram.len() && len > VIRTIO_NET_HDR_LEN {
                    let frame = ram[addr + VIRTIO_NET_HDR_LEN..addr + len].to_vec();
                    if let Some(reply) = self.net_stack.handle_tx_frame(&frame) {
                        self.rx_packets.push_back(reply);
                    }
                    self.tx_packets.push_back(frame);
                }
            }
            queue.push_used(ram, head, 0);
            count += 1;
        }
        count
    }

    pub fn process_rx(&mut self, queue: &mut VirtQueue, ram: &mut [u8]) -> usize {
        let mut count = 0;
        while let Some(frame) = self.rx_packets.front() {
            let Some(head) = queue.pop_avail(ram) else {
                break;
            };
            let mut written = 0u32;
            if let Some(desc) = queue.read_desc(ram, head) {
                let total = VIRTIO_NET_HDR_LEN + frame.len();
                let addr = desc.addr as usize;
                if (desc.flags & VRING_DESC_F_WRITE) != 0
                    && (desc.len as usize) >= total
                    && addr.saturating_add(total) <= ram.len()
                {
                    ram[addr..addr + VIRTIO_NET_HDR_LEN].fill(0);
                    ram[addr + VIRTIO_NET_HDR_LEN..addr + total].copy_from_slice(frame);
                    written = total as u32;
                    self.rx_packets.pop_front();
                }
            }
            queue.push_used(ram, head, written);
            count += 1;
        }
        count
    }
}

impl VirtioBackend for VirtioNet {
    fn device_id(&self) -> u32 {
        VIRTIO_NET_ID
    }

    fn features(&self) -> u64 {
        (1u64 << 32) | VIRTIO_NET_F_MAC
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg[0..6].copy_from_slice(&self.mac);
        cfg[6..8].copy_from_slice(&1u16.to_le_bytes()); // VIRTIO_NET_S_LINK_UP
        for (i, b) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *b = if idx < cfg.len() { cfg[idx] } else { 0 };
        }
    }

    fn num_queues(&self) -> usize {
        2 // 0 = RX, 1 = TX
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        match queue_idx {
            0 => queues.get_mut(0).is_some_and(|q| self.process_rx(q, ram) > 0),
            1 => queues.get_mut(1).is_some_and(|q| self.process_tx(q, ram) > 0),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_net_transmits_and_receives_frames() {
        let mut net = VirtioNet::default();
        let mut tx_q = VirtQueue::new(16);
        tx_q.ready = true;
        tx_q.size = 16;
        tx_q.desc_addr = 0x1000;
        tx_q.avail_addr = 0x2000;
        tx_q.used_addr = 0x3000;

        let mut ram = vec![0u8; 65536];
        let pkt_addr = 0x4000usize;
        let payload = b"\xff\xff\xff\xff\xff\xff\x52\x54\x00\xfe\x44\x01\x08\x06test";
        ram[pkt_addr + VIRTIO_NET_HDR_LEN..pkt_addr + VIRTIO_NET_HDR_LEN + payload.len()]
            .copy_from_slice(payload);

        let total = (VIRTIO_NET_HDR_LEN + payload.len()) as u32;
        ram[0x1000..0x1008].copy_from_slice(&(pkt_addr as u64).to_le_bytes());
        ram[0x1008..0x100C].copy_from_slice(&total.to_le_bytes());
        ram[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());
        ram[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());

        assert_eq!(net.process_tx(&mut tx_q, &mut ram), 1);
        assert_eq!(net.pop_tx_frame().as_deref(), Some(payload.as_slice()));
    }
}
