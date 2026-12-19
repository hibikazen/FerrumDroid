use std::time::Instant;

use crate::acpi::PM_TMR_PORT;

const PM_TMR_FREQ_HZ: u128 = 3_579_545;

/// Minimal x86 PIT (0x40..0x43) + CMOS RTC (0x70..0x71) + ACPI PM Timer (0x608) emulation.
pub struct PitRtc {
    start: Instant,
    cmos_index: u8,
    pit_ch2_gate: u8,
    pit_reload: u16,
    pit_latch: Option<(u16, bool)>,
}

impl Default for PitRtc {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            cmos_index: 0,
            pit_ch2_gate: 0x20,
            pit_reload: 0xFFFF,
            pit_latch: None,
        }
    }
}

impl PitRtc {
    pub fn is_port(port: u16) -> bool {
        (0x40..=0x43).contains(&port)
            || port == 0x61
            || (0x70..=0x71).contains(&port)
            || port == PM_TMR_PORT
    }

    pub fn read_pm_timer(&self) -> u32 {
        let nanos = self.start.elapsed().as_nanos();
        ((nanos * PM_TMR_FREQ_HZ) / 1_000_000_000) as u32
    }

    pub fn read_port(&mut self, port: u16) -> u8 {
        match port {
            0x40..=0x42 => {
                if let Some((val, high)) = self.pit_latch {
                    if !high {
                        self.pit_latch = Some((val, true));
                        (val & 0xFF) as u8
                    } else {
                        self.pit_latch = None;
                        (val >> 8) as u8
                    }
                } else {
                    let ticks = (self.start.elapsed().as_micros() as u64 * 1193) / 1000;
                    let cnt = self.pit_reload.wrapping_sub((ticks & 0xFFFF) as u16);
                    (cnt & 0xFF) as u8
                }
            }
            0x61 => {
                // Toggle bit 5 (refresh) + bit 5 OUT2 state so Linux PIT calibration loop finishes
                self.pit_ch2_gate ^= 0x10;
                self.pit_ch2_gate | 0x20
            }
            0x71 => match self.cmos_index & 0x7F {
                0x00 => 0x00, // Seconds
                0x02 => 0x00, // Minutes
                0x04 => 0x12, // Hours (12)
                0x07 => 0x19, // Day
                0x08 => 0x12, // Month
                0x09 => 0x26, // Year
                0x0A => 0x26, // Status Register A (not updating)
                0x0B => 0x02, // Status Register B (24h, BCD)
                _ => 0x00,
            },
            _ => 0xFF,
        }
    }

    pub fn write_port(&mut self, port: u16, val: u8) {
        match port {
            0x40..=0x42 => {
                self.pit_reload = ((self.pit_reload & 0xFF) << 8) | (val as u16);
            }
            0x43 => {
                if (val & 0x30) == 0 {
                    let ticks = (self.start.elapsed().as_micros() as u64 * 1193) / 1000;
                    let cnt = self.pit_reload.wrapping_sub((ticks & 0xFFFF) as u16);
                    self.pit_latch = Some((cnt, false));
                }
            }
            0x61 => self.pit_ch2_gate = val & 0x03,
            0x70 => self.cmos_index = val,
            _ => {}
        }
    }
}
