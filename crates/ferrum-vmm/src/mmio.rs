/// Trait implemented by memory-mapped I/O devices (e.g., VirtIO-MMIO).
pub trait MmioDevice: Send {
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]);
    fn poll(&mut self) {}
}

struct MmioRegion {
    base: u64,
    size: u64,
    device: Box<dyn MmioDevice + Send>,
}

/// Routes guest physical MMIO reads and writes to registered devices.
#[derive(Default)]
pub struct MmioBus {
    regions: Vec<MmioRegion>,
}

impl MmioBus {
    pub fn new() -> Self {
        Self {
            regions: Vec::new(),
        }
    }

    pub fn register(&mut self, base: u64, size: u64, device: Box<dyn MmioDevice + Send>) {
        self.regions.push(MmioRegion { base, size, device });
    }

    pub fn read(&mut self, gpa: u64, data: &mut [u8]) -> bool {
        for r in &mut self.regions {
            if gpa >= r.base && gpa + (data.len() as u64) <= r.base + r.size {
                r.device.read(gpa - r.base, data);
                return true;
            }
        }
        false
    }

    pub fn write(&mut self, gpa: u64, data: &[u8]) -> bool {
        for r in &mut self.regions {
            if gpa >= r.base && gpa + (data.len() as u64) <= r.base + r.size {
                r.device.write(gpa - r.base, data);
                return true;
            }
        }
        false
    }

    pub fn poll(&mut self) {
        for r in &mut self.regions {
            r.device.poll();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RegDevice(u32);

    impl MmioDevice for RegDevice {
        fn read(&mut self, offset: u64, data: &mut [u8]) {
            if offset == 0 && data.len() == 4 {
                data.copy_from_slice(&self.0.to_le_bytes());
            } else {
                data.fill(0xFF);
            }
        }

        fn write(&mut self, offset: u64, data: &[u8]) {
            if offset == 0 && data.len() == 4 {
                self.0 = u32::from_le_bytes(data.try_into().unwrap());
            }
        }
    }

    #[test]
    fn mmio_bus_routes_reads_and_writes() {
        let mut bus = MmioBus::new();
        bus.register(0xD000_0000, 0x1000, Box::new(RegDevice(0xCAFE_BABE)));

        let mut buf = [0u8; 4];
        assert!(bus.read(0xD000_0000, &mut buf));
        assert_eq!(u32::from_le_bytes(buf), 0xCAFE_BABE);

        assert!(bus.write(0xD000_0000, &0x1234_5678u32.to_le_bytes()));
        assert!(bus.read(0xD000_0000, &mut buf));
        assert_eq!(u32::from_le_bytes(buf), 0x1234_5678);

        assert!(!bus.read(0xE000_0000, &mut buf));
    }
}
