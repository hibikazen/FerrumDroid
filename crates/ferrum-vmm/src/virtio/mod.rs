pub mod blk;
pub mod gpu;
pub mod input;
pub mod net;

use crate::mmio::MmioDevice;

/// Safe handle to guest RAM bytes for VirtIO DMA descriptor processing.
///
/// # Safety
/// The caller must guarantee the underlying `GuestMemory` outlives any `VirtioMmio`
/// using this view and is not freed while the VMM is running.
#[derive(Clone, Copy)]
pub struct GuestRamView {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for GuestRamView {}

impl GuestRamView {
    /// # Safety
    /// `ptr` must point to `len` valid, writable bytes for the lifetime of the VM.
    pub unsafe fn from_raw_parts(ptr: *mut u8, len: usize) -> Self {
        Self { ptr, len }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const VIRTIO_VENDOR_ID: u32 = 0x5252_4546; // "FERR"

pub const VIRTIO_STATUS_ACKNOWLEDGE: u32 = 1;
pub const VIRTIO_STATUS_DRIVER: u32 = 2;
pub const VIRTIO_STATUS_DRIVER_OK: u32 = 4;
pub const VIRTIO_STATUS_FEATURES_OK: u32 = 8;

pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;

#[derive(Debug, Clone, Copy)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[derive(Debug, Clone)]
pub struct VirtQueue {
    pub max_size: u32,
    pub size: u32,
    pub ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub last_avail_idx: u16,
}

impl VirtQueue {
    pub fn new(max_size: u32) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            last_avail_idx: 0,
        }
    }

    pub fn read_desc(&self, ram: &[u8], idx: u16) -> Option<VirtqDesc> {
        let base = (self.desc_addr as usize).checked_add((idx as usize) * 16)?;
        if base + 16 > ram.len() {
            return None;
        }
        Some(VirtqDesc {
            addr: u64::from_le_bytes(ram[base..base + 8].try_into().ok()?),
            len: u32::from_le_bytes(ram[base + 8..base + 12].try_into().ok()?),
            flags: u16::from_le_bytes(ram[base + 12..base + 14].try_into().ok()?),
            next: u16::from_le_bytes(ram[base + 14..base + 16].try_into().ok()?),
        })
    }

    pub fn pop_avail(&mut self, ram: &[u8]) -> Option<u16> {
        if !self.ready || self.size == 0 {
            return None;
        }
        let avail = self.avail_addr as usize;
        if avail + 4 > ram.len() {
            return None;
        }
        let idx = u16::from_le_bytes(ram[avail + 2..avail + 4].try_into().ok()?);
        if self.last_avail_idx == idx {
            return None;
        }
        let ring_slot = (self.last_avail_idx as usize) % (self.size as usize);
        let entry_off = avail + 4 + ring_slot * 2;
        if entry_off + 2 > ram.len() {
            return None;
        }
        let head = u16::from_le_bytes(ram[entry_off..entry_off + 2].try_into().ok()?);
        self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
        Some(head)
    }

    pub fn push_used(&self, ram: &mut [u8], head: u16, len: u32) -> bool {
        if !self.ready || self.size == 0 {
            return false;
        }
        let used = self.used_addr as usize;
        if used + 4 > ram.len() {
            return false;
        }
        let idx = u16::from_le_bytes(ram[used + 2..used + 4].try_into().unwrap());
        let ring_slot = (idx as usize) % (self.size as usize);
        let elem_off = used + 4 + ring_slot * 8;
        if elem_off + 8 > ram.len() {
            return false;
        }
        ram[elem_off..elem_off + 4].copy_from_slice(&(head as u32).to_le_bytes());
        ram[elem_off + 4..elem_off + 8].copy_from_slice(&len.to_le_bytes());
        let next_idx = idx.wrapping_add(1);
        ram[used + 2..used + 4].copy_from_slice(&next_idx.to_le_bytes());
        true
    }
}

pub trait VirtioBackend {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    fn config_read(&self, offset: u64, data: &mut [u8]);
    fn config_write(&mut self, _offset: u64, _data: &[u8]) {}
    fn num_queues(&self) -> usize;
    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue], ram: &mut [u8]) -> bool;
    fn poll(&mut self, _queues: &mut [VirtQueue], _ram: &mut [u8]) -> bool {
        false
    }
}

pub type IrqNotifier = Box<dyn Fn() + Send>;

/// VirtIO-MMIO v2 transport wrapper.
pub struct VirtioMmio<B: VirtioBackend> {
    backend: B,
    queues: Vec<VirtQueue>,
    queue_sel: u32,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    status: u32,
    interrupt_status: u32,
    config_generation: u32,
    ram: Option<GuestRamView>,
    irq_notifier: Option<IrqNotifier>,
}

impl<B: VirtioBackend> VirtioMmio<B> {
    pub fn new(backend: B) -> Self {
        let queues = (0..backend.num_queues())
            .map(|_| VirtQueue::new(128))
            .collect();
        Self {
            backend,
            queues,
            queue_sel: 0,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            status: 0,
            interrupt_status: 0,
            config_generation: 0,
            ram: None,
            irq_notifier: None,
        }
    }

    pub fn attach_ram_and_irq(&mut self, ram: GuestRamView, irq_notifier: IrqNotifier) {
        self.ram = Some(ram);
        self.irq_notifier = Some(irq_notifier);
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn queues_mut(&mut self) -> &mut [VirtQueue] {
        &mut self.queues
    }

    fn read_u32(&self, offset: u64) -> u32 {
        match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => self.backend.device_id(),
            0x00C => VIRTIO_VENDOR_ID,
            0x010 => {
                let f = self.backend.features();
                if self.device_features_sel == 0 {
                    f as u32
                } else {
                    (f >> 32) as u32
                }
            }
            0x034 => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| q.max_size),
            0x044 => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| u32::from(q.ready)),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            0x0B0 | 0x0B4 | 0x0B8 | 0x0BC => 0xFFFF_FFFF, // SHM not present
            0x0FC => self.config_generation,
            _ => 0,
        }
    }

    fn write_u32(&mut self, offset: u64, val: u32) {
        match offset {
            0x014 => self.device_features_sel = val,
            0x020 => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & !0xFFFF_FFFF) | (val as u64);
                } else {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x024 => self.driver_features_sel = val,
            0x030 => self.queue_sel = val,
            0x038 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.size = val.min(q.max_size);
                }
            }
            0x044 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.ready = val != 0;
                }
            }
            0x050 => {
                let q_idx = val as usize;
                let raised_irq = if let Some(mut ram_view) = self.ram {
                    self.backend
                        .queue_notify(q_idx, &mut self.queues, ram_view.as_mut_slice())
                } else {
                    false
                };
                if raised_irq {
                    self.interrupt_status |= 1;
                    if let Some(notify) = &self.irq_notifier {
                        notify();
                    }
                }
            }
            0x064 => self.interrupt_status &= !val,
            0x070 => {
                if val == 0 {
                    self.status = 0;
                    self.interrupt_status = 0;
                    for q in &mut self.queues {
                        q.ready = false;
                        q.last_avail_idx = 0;
                    }
                } else {
                    self.status = val;
                }
            }
            0x080 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & !0xFFFF_FFFF) | (val as u64);
                }
            }
            0x084 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & 0xFFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x090 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.avail_addr = (q.avail_addr & !0xFFFF_FFFF) | (val as u64);
                }
            }
            0x094 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.avail_addr = (q.avail_addr & 0xFFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x0A0 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.used_addr = (q.used_addr & !0xFFFF_FFFF) | (val as u64);
                }
            }
            0x0A4 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.used_addr = (q.used_addr & 0xFFFF_FFFF) | ((val as u64) << 32);
                }
            }
            _ => {}
        }
    }
}

impl<B: VirtioBackend + Send> MmioDevice for VirtioMmio<B> {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= 0x100 {
            self.backend.config_read(offset - 0x100, data);
            return;
        }
        if data.len() == 4 {
            data.copy_from_slice(&self.read_u32(offset).to_le_bytes());
        } else {
            data.fill(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= 0x100 {
            self.backend.config_write(offset - 0x100, data);
            return;
        }
        if data.len() == 4 {
            let val = u32::from_le_bytes(data.try_into().unwrap());
            self.write_u32(offset, val);
        }
    }

    fn poll(&mut self) {
        if (self.status & VIRTIO_STATUS_DRIVER_OK) == 0 {
            return;
        }
        let raise_irq = if let Some(mut ram_view) = self.ram {
            let ram = ram_view.as_mut_slice();
            self.backend.poll(&mut self.queues, ram)
        } else {
            false
        };
        if raise_irq {
            self.interrupt_status |= 1;
            if let Some(cb) = &self.irq_notifier {
                cb();
            }
        }
    }
}
