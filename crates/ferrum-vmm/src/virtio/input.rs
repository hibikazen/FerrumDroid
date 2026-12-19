use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::{VirtQueue, VirtioBackend, VRING_DESC_F_WRITE};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GuestTouchEvent {
    Down { id: u8, x: f32, y: f32 },
    Move { id: u8, x: f32, y: f32 },
    Up { id: u8 },
}

pub const VIRTIO_INPUT_ID: u32 = 18;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;
pub const BTN_TOUCH: u16 = 0x14A;
pub const ABS_MT_SLOT: u16 = 0x2F;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub fn to_bytes(self) -> [u8; 8] {
        let mut buf = [0u8; 8];
        buf[0..2].copy_from_slice(&self.event_type.to_le_bytes());
        buf[2..4].copy_from_slice(&self.code.to_le_bytes());
        buf[4..8].copy_from_slice(&self.value.to_le_bytes());
        buf
    }
}

/// VirtIO-Input multitouch device that translates normalized touch events into Linux `virtio_input_event`s.
#[derive(Default)]
pub struct VirtioInput {
    pending: VecDeque<VirtioInputEvent>,
    external_queue: Option<Arc<Mutex<VecDeque<GuestTouchEvent>>>>,
    cfg_select: u8,
    cfg_subsel: u8,
}

impl VirtioInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_shared_queue(queue: Arc<Mutex<VecDeque<GuestTouchEvent>>>) -> Self {
        Self {
            pending: VecDeque::new(),
            external_queue: Some(queue),
            cfg_select: 0,
            cfg_subsel: 0,
        }
    }

    pub fn drain_external_touches(&mut self) {
        let Some(ext) = &self.external_queue else {
            return;
        };
        let mut drained = Vec::new();
        if let Ok(mut guard) = ext.lock() {
            while let Some(ev) = guard.pop_front() {
                drained.push(ev);
            }
        }
        for ev in drained {
            match ev {
                GuestTouchEvent::Down { id, x, y } | GuestTouchEvent::Move { id, x, y } => {
                    self.push_touch_down(id as i32, x, y);
                }
                GuestTouchEvent::Up { id } => {
                    self.push_touch_up(id as i32);
                }
            }
        }
    }

    pub fn push_touch_down(&mut self, slot: i32, norm_x: f32, norm_y: f32) {
        let x = (norm_x.clamp(0.0, 1.0) * 32767.0) as i32;
        let y = (norm_y.clamp(0.0, 1.0) * 32767.0) as i32;
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_SLOT, value: slot });
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: slot + 1 });
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_POSITION_X, value: x });
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_POSITION_Y, value: y });
        self.pending.push_back(VirtioInputEvent { event_type: EV_KEY, code: BTN_TOUCH, value: 1 });
        self.pending.push_back(VirtioInputEvent { event_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    pub fn push_touch_up(&mut self, slot: i32) {
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_SLOT, value: slot });
        self.pending.push_back(VirtioInputEvent { event_type: EV_ABS, code: ABS_MT_TRACKING_ID, value: -1 });
        self.pending.push_back(VirtioInputEvent { event_type: EV_KEY, code: BTN_TOUCH, value: 0 });
        self.pending.push_back(VirtioInputEvent { event_type: EV_SYN, code: SYN_REPORT, value: 0 });
    }

    pub fn flush_to_queue(&mut self, queue: &mut VirtQueue, ram: &mut [u8]) -> usize {
        let mut sent = 0;
        while let Some(ev) = self.pending.front().copied() {
            let Some(head) = queue.pop_avail(ram) else {
                break;
            };
            if let Some(desc) = queue.read_desc(ram, head) {
                if (desc.flags & VRING_DESC_F_WRITE) != 0
                    && desc.len >= 8
                    && (desc.addr as usize) + 8 <= ram.len()
                {
                    ram[desc.addr as usize..desc.addr as usize + 8].copy_from_slice(&ev.to_bytes());
                    queue.push_used(ram, head, 8);
                    self.pending.pop_front();
                    sent += 1;
                    continue;
                }
            }
            queue.push_used(ram, head, 0);
        }
        sent
    }
}

impl VirtioBackend for VirtioInput {
    fn device_id(&self) -> u32 {
        VIRTIO_INPUT_ID
    }

    fn features(&self) -> u64 {
        1u64 << 32
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 136];
        cfg[0] = self.cfg_select;
        cfg[1] = self.cfg_subsel;
        match (self.cfg_select, self.cfg_subsel) {
            (0x01, 0x00) => {
                // VIRTIO_INPUT_CFG_ID_NAME
                let name = b"FerrumDroid Multitouch";
                cfg[2] = name.len() as u8;
                cfg[8..8 + name.len()].copy_from_slice(name);
            }
            (0x03, 0x00) => {
                // VIRTIO_INPUT_CFG_ID_DEVIDS (bustype=6, vendor=0x1234, product=0x5678, version=1)
                cfg[2] = 8;
                cfg[8..10].copy_from_slice(&6u16.to_le_bytes());
                cfg[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
                cfg[12..14].copy_from_slice(&0x5678u16.to_le_bytes());
                cfg[14..16].copy_from_slice(&1u16.to_le_bytes());
            }
            (0x10, 0x00) => {
                // VIRTIO_INPUT_CFG_PROP_BITS: INPUT_PROP_DIRECT (bit 1)
                cfg[2] = 1;
                cfg[8] = 1 << 1;
            }
            (0x11, 0x01) => {
                // EV_KEY bitmap (BTN_TOUCH = 0x14A)
                cfg[2] = 64;
                let byte_idx = (BTN_TOUCH as usize) / 8;
                let bit = (BTN_TOUCH as usize) % 8;
                cfg[8 + byte_idx] |= 1 << bit;
            }
            (0x11, 0x03) => {
                // EV_ABS bitmap (ABS_X, ABS_Y, ABS_MT_SLOT, POSITION_X, POSITION_Y, TRACKING_ID)
                cfg[2] = 16;
                for &code in &[
                    0u16, // ABS_X
                    1u16, // ABS_Y
                    ABS_MT_SLOT,
                    ABS_MT_POSITION_X,
                    ABS_MT_POSITION_Y,
                    ABS_MT_TRACKING_ID,
                ] {
                    let byte_idx = (code as usize) / 8;
                    let bit = (code as usize) % 8;
                    cfg[8 + byte_idx] |= 1 << bit;
                }
            }
            (0x12, subsel) => {
                // VIRTIO_INPUT_CFG_ABS_INFO (min=0, max depends on axis)
                cfg[2] = 20;
                let max: i32 = match subsel as u16 {
                    ABS_MT_SLOT => 9, // 10 multitouch slots (0..=9); >1024 fails input_mt_init_slots with -EINVAL
                    ABS_MT_TRACKING_ID => 65535,
                    _ => 32767,
                };
                cfg[12..16].copy_from_slice(&max.to_le_bytes());
            }
            _ => {}
        }
        for (i, b) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *b = if idx < cfg.len() { cfg[idx] } else { 0 };
        }
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset as usize + i {
                0 => self.cfg_select = b,
                1 => self.cfg_subsel = b,
                _ => {}
            }
        }
    }

    fn num_queues(&self) -> usize {
        2
    }

    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        if queue_idx == 0 {
            return self.poll(queues, ram);
        }
        false
    }

    fn poll(&mut self, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool {
        self.drain_external_touches();
        if let Some(q) = queues.get_mut(0) {
            return self.flush_to_queue(q, ram) > 0;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_input_flushes_multitouch_events() {
        let mut input = VirtioInput::new();
        input.push_touch_down(0, 0.5, 0.5);

        let mut q = VirtQueue::new(16);
        q.ready = true;
        q.size = 16;
        q.desc_addr = 0x1000;
        q.avail_addr = 0x2000;
        q.used_addr = 0x3000;

        let mut ram = vec![0u8; 65536];
        for i in 0..6u16 {
            let off = 0x1000 + (i as usize) * 16;
            let buf_addr = 0x4000 + (i as u64) * 8;
            ram[off..off + 8].copy_from_slice(&buf_addr.to_le_bytes());
            ram[off + 8..off + 12].copy_from_slice(&8u32.to_le_bytes());
            ram[off + 12..off + 14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
            ram[0x2004 + (i as usize) * 2..0x2004 + (i as usize) * 2 + 2]
                .copy_from_slice(&i.to_le_bytes());
        }
        ram[0x2002..0x2004].copy_from_slice(&6u16.to_le_bytes());

        let sent = input.flush_to_queue(&mut q, &mut ram);
        assert_eq!(sent, 6);
        // First event: EV_ABS (3), ABS_MT_SLOT (0x2F), value 0
        assert_eq!(u16::from_le_bytes(ram[0x4000..0x4002].try_into().unwrap()), EV_ABS);
        assert_eq!(u16::from_le_bytes(ram[0x4002..0x4004].try_into().unwrap()), ABS_MT_SLOT);
    }

    #[test]
    fn virtio_input_reports_valid_mt_slots_and_direct_prop() {
        let mut input = VirtioInput::new();
        let mut buf = [0u8; 32];

        // ABS_MT_SLOT max must be 9 (10 slots) so Linux input_mt_init_slots succeeds
        input.config_write(0, &[0x12, ABS_MT_SLOT as u8]);
        input.config_read(0, &mut buf);
        assert_eq!(buf[2], 20);
        assert_eq!(i32::from_le_bytes(buf[12..16].try_into().unwrap()), 9);

        // INPUT_PROP_DIRECT (bit 1)
        input.config_write(0, &[0x10, 0x00]);
        input.config_read(0, &mut buf);
        assert_eq!(buf[2], 1);
        assert_eq!(buf[8], 0x02);
    }
}
