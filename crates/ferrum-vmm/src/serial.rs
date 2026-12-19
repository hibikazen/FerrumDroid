use std::io::Write;

/// Minimal 16550 UART (COM1) emulation for guest serial console output.
pub struct SerialConsole<W: Write> {
    sink: W,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
}

impl<W: Write> SerialConsole<W> {
    pub fn new(sink: W) -> Self {
        Self {
            sink,
            ier: 0,
            lcr: 0,
            mcr: 0,
            scr: 0,
        }
    }

    pub fn is_com1_port(port: u16) -> bool {
        (0x3F8..=0x3FF).contains(&port)
    }

    pub fn write_port(&mut self, port: u16, value: u8) {
        match port {
            0x3F8 => {
                // THR (Transmitter Holding Register) when DLAB == 0
                if (self.lcr & 0x80) == 0 {
                    let _ = self.sink.write_all(&[value]);
                    let _ = self.sink.flush();
                }
            }
            0x3F9 => {
                if (self.lcr & 0x80) == 0 {
                    self.ier = value;
                }
            }
            0x3FB => self.lcr = value,
            0x3FC => self.mcr = value,
            0x3FF => self.scr = value,
            _ => {}
        }
    }

    pub fn read_port(&self, port: u16) -> u8 {
        match port {
            0x3F8 => 0x00,
            0x3F9 => self.ier,
            0x3FA => 0x01, // No interrupt pending
            0x3FB => self.lcr,
            0x3FC => self.mcr,
            0x3FD => 0x60, // LSR: THR empty + Transmitter empty
            0x3FE => 0xB0, // MSR: Carrier Detect | DSR | CTS
            0x3FF => self.scr,
            _ => 0xFF,
        }
    }

    pub fn into_inner(self) -> W {
        self.sink
    }
}
