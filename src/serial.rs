//! Minimal 16550A UART model (COM1, I/O ports 0x3F8..0x3FF, IRQ 4).
//! Enough for a Linux/Android kernel serial console: THR output, RBR
//! input queue, LSR/IIR/IER/MCR/LCR/FCR/SCR registers, divisor latch.

use std::collections::VecDeque;

pub const COM1_BASE: u16 = 0x3F8;
pub const COM1_IRQ: u32 = 4;

#[derive(Debug, Default)]
pub struct Serial16550 {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    input: VecDeque<u8>,
    pub output: Vec<u8>,
}

impl Serial16550 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_input(&mut self, bytes: &[u8]) {
        self.input.extend(bytes.iter().copied());
    }

    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    /// True when an interrupt should be raised (received data available
    /// and IER bit 0 set, or THR empty and IER bit 1 set).
    pub fn irq_pending(&self) -> bool {
        (self.ier & 0x01 != 0 && !self.input.is_empty()) || (self.ier & 0x02 != 0)
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port - COM1_BASE {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    self.input.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR: bit0 = no interrupt pending; 0x04 = RX data, 0x02 = THR empty
                if self.ier & 0x01 != 0 && !self.input.is_empty() {
                    0x04 | 0xC0
                } else if self.ier & 0x02 != 0 {
                    0x02 | 0xC0
                } else {
                    0x01 | 0xC0
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                // LSR: THRE|TEMT always set; DR when input queued.
                0x60 | if self.input.is_empty() { 0 } else { 0x01 }
            }
            6 => 0x30, // MSR: CTS|DSR asserted
            7 => self.scr,
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, port: u16, val: u8) {
        match port - COM1_BASE {
            0 => {
                if self.dlab() {
                    self.dll = val;
                } else {
                    self.output.push(val);
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = val;
                } else {
                    self.ier = val & 0x0F;
                }
            }
            2 => {} // FCR: FIFO control, accepted and ignored
            3 => self.lcr = val,
            4 => self.mcr = val,
            7 => self.scr = val,
            _ => {}
        }
    }

    pub fn handles(&self, port: u16) -> bool {
        (COM1_BASE..COM1_BASE + 8).contains(&port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_output_and_input() {
        let mut s = Serial16550::new();
        s.write(0x3F9, 0x01); // IER: RX interrupt enable
        for &b in b"hello\n" {
            s.write(0x3F8, b);
        }
        assert_eq!(s.output, b"hello\n");
        assert_eq!(s.read(0x3FD) & 0x01, 0); // no RX data
        s.push_input(b"OK");
        assert!(s.irq_pending());
        assert_eq!(s.read(0x3FA) & 0x0F, 0x04); // IIR: RX
        assert_eq!(s.read(0x3FD) & 0x01, 1); // LSR DR
        assert_eq!(s.read(0x3F8), b'O');
        assert_eq!(s.read(0x3F8), b'K');
    }

    #[test]
    fn divisor_latch() {
        let mut s = Serial16550::new();
        s.write(0x3FB, 0x80); // DLAB
        s.write(0x3F8, 0x01); // DLL = 1 (115200)
        s.write(0x3F9, 0x00); // DLM
        s.write(0x3FB, 0x03); // 8N1, DLAB off
        assert_eq!(s.read(0x3FB), 0x03);
        s.write(0x3F8, b'X');
        assert_eq!(s.output, b"X");
    }
}
