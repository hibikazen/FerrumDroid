/// Minimal dual 8259A PIC (0x20..0x21, 0xA0..0xA1) stub for x86 ISA IRQ initialization.
#[derive(Default)]
pub struct Pic8259 {
    imr_master: u8,
    imr_slave: u8,
    isr_read_master: bool,
    isr_read_slave: bool,
}

impl Pic8259 {
    pub fn is_port(port: u16) -> bool {
        matches!(port, 0x20 | 0x21 | 0xA0 | 0xA1 | 0x4D0 | 0x4D1)
    }

    pub fn read_port(&self, port: u16) -> u8 {
        match port {
            0x20 => if self.isr_read_master { 0 } else { 0 },
            0x21 => self.imr_master,
            0xA0 => if self.isr_read_slave { 0 } else { 0 },
            0xA1 => self.imr_slave,
            0x4D0 | 0x4D1 => 0, // ELCR (Edge/Level Control Register)
            _ => 0xFF,
        }
    }

    pub fn write_port(&mut self, port: u16, val: u8) {
        match port {
            0x20 => {
                if val == 0x0B {
                    self.isr_read_master = true;
                } else if val == 0x0A {
                    self.isr_read_master = false;
                }
            }
            0x21 => self.imr_master = val,
            0xA0 => {
                if val == 0x0B {
                    self.isr_read_slave = true;
                } else if val == 0x0A {
                    self.isr_read_slave = false;
                }
            }
            0xA1 => self.imr_slave = val,
            _ => {}
        }
    }
}
