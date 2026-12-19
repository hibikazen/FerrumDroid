use std::sync::{Arc, Mutex};

use crate::mmio::MmioDevice;

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
pub const IOAPIC_NUM_PINS: usize = 24;

#[derive(Clone)]
pub struct IoApicState {
    ioregsel: u32,
    redtbl: [u64; IOAPIC_NUM_PINS],
}

impl Default for IoApicState {
    fn default() -> Self {
        Self {
            ioregsel: 0,
            // Masked by default (bit 16 = 1)
            redtbl: [1 << 16; IOAPIC_NUM_PINS],
        }
    }
}

impl IoApicState {
    /// Returns the unmasked interrupt vector programmed for `gsi`, if enabled.
    pub fn vector_for_gsi(&self, gsi: usize) -> Option<u32> {
        let entry = *self.redtbl.get(gsi)?;
        let masked = (entry & (1 << 16)) != 0;
        if masked {
            return None;
        }
        let vec = (entry & 0xFF) as u32;
        (vec >= 0x20).then_some(vec)
    }
}

/// Minimal x86 I/O APIC MMIO device at `0xFEC0_0000`.
pub struct IoApic {
    state: Arc<Mutex<IoApicState>>,
}

impl IoApic {
    pub fn new(state: Arc<Mutex<IoApicState>>) -> Self {
        Self { state }
    }
}

impl MmioDevice for IoApic {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if data.len() != 4 {
            data.fill(0);
            return;
        }
        let Ok(st) = self.state.lock() else {
            data.fill(0);
            return;
        };
        let val = match offset {
            0x00 => st.ioregsel,
            0x10 => match st.ioregsel {
                0x00 => 0,                                         // IOAPICID
                0x01 => (((IOAPIC_NUM_PINS as u32) - 1) << 16) | 0x11, // IOAPICVER
                0x02 => 0,                                         // IOAPICARB
                r @ 0x10..=0x3F => {
                    let pin = ((r - 0x10) / 2) as usize;
                    let entry = st.redtbl.get(pin).copied().unwrap_or(0);
                    if (r & 1) == 0 {
                        entry as u32
                    } else {
                        (entry >> 32) as u32
                    }
                }
                _ => 0,
            },
            _ => 0,
        };
        data.copy_from_slice(&val.to_le_bytes());
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.len() != 4 {
            return;
        }
        let val = u32::from_le_bytes(data.try_into().unwrap());
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        match offset {
            0x00 => st.ioregsel = val,
            0x10 => {
                if let r @ 0x10..=0x3F = st.ioregsel {
                    let pin = ((r - 0x10) / 2) as usize;
                    if let Some(entry) = st.redtbl.get_mut(pin) {
                        if (r & 1) == 0 {
                            *entry = (*entry & !0xFFFF_FFFF) | (val as u64);
                        } else {
                            *entry = (*entry & 0xFFFF_FFFF) | ((val as u64) << 32);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioapic_reads_version_and_programs_rte() {
        let state = Arc::new(Mutex::new(IoApicState::default()));
        let mut dev = IoApic::new(state.clone());

        // Read IOAPICVER (reg 0x01)
        dev.write(0x00, &1u32.to_le_bytes());
        let mut buf = [0u8; 4];
        dev.read(0x10, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), (23 << 16) | 0x11);

        // Program GSI 5 (reg 0x1A) to unmasked vector 0x35
        dev.write(0x00, &0x1Au32.to_le_bytes());
        dev.write(0x10, &0x35u32.to_le_bytes());
        assert_eq!(state.lock().unwrap().vector_for_gsi(5), Some(0x35));
    }
}
