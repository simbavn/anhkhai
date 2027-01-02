//! Minimal PCI bus + legacy virtio-pci transport for virtio-blk.
//!
//! What a Linux guest sees:
//!   00:00.0 host bridge (8086:1237)
//!   00:01.0 virtio-blk legacy (1af4:1001, subsystem 1af4:0002), BAR0 = I/O
//!
//! Config access via mechanism #1 (ports 0xCF8 address / 0xCFC data).
//! Legacy virtio I/O register layout at BAR0:
//!   0x00 host features (ro)   0x04 guest features (rw)
//!   0x08 queue PFN (rw)       0x0C queue size (ro, u16)
//!   0x0E queue select (rw)    0x10 queue notify (wo, u16)
//!   0x12 status (rw, u8)      0x13 ISR (ro, u8, clear on read)
//!   0x14 device config: capacity sectors (u64) for virtio-blk

use crate::gpu_input::ModernDevice;
use crate::virtio::{VirtQueue, VirtioBlk, VirtioNet};
use std::path::Path;

pub const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
pub const PCI_CONFIG_DATA: u16 = 0xCFC;
pub const VIRTIO_BLK_IRQ: u32 = 11;
pub const VIRTIO_NET_IRQ: u32 = 10;
pub const NET_SLOT: u8 = 7;
pub const GPU_SLOT: u8 = 8;
pub const INPUT_SLOT: u8 = 9;
pub const RNG_SLOT: u8 = 10;
pub const RNG_IRQ: u32 = 15;
pub const CONSOLE_SLOT: u8 = 11;
pub const CONSOLE_IRQ: u32 = 3;
pub const VSOCK_SLOT: u8 = 12;
pub const VSOCK_IRQ: u32 = 14;
pub const QUEUE_SIZE: u16 = 128;
const BAR0_SIZE: u32 = 0x40; // 64 bytes of I/O space

// virtio feature bits we offer (legacy): BLK_F_SIZE_MAX=1, SEG_MAX=2,
// GEOMETRY=4, RO=5, BLK_SIZE=6, FLUSH=9. We implement flush + get-id;
// advertise FLUSH only, keep the rest honest.
const HOST_FEATURES: u32 = 1 << 9; // VIRTIO_BLK_F_FLUSH


fn slice_read(bytes: &[u8], offset: u16, size: usize) -> u32 {
    let o = offset as usize;
    let mut v = 0u32;
    for i in 0..size.min(4) {
        if o + i < bytes.len() {
            v |= (bytes[o + i] as u32) << (i * 8);
        }
    }
    v
}

pub struct VirtioPciBlk {
    pub slot: u8,
    pub irq: u32,
    pub blk: VirtioBlk,
    bar0: u32,          // I/O base, bit0 = 1 (I/O space)
    bar0_sizing: bool,  // guest wrote all-ones to probe size
    command: u16,
    guest_features: u32,
    queue_select: u16,
    queue_pfn: u32,
    status: u8,
    isr: u8,
}

impl VirtioPciBlk {
    pub fn open(path: &Path) -> std::io::Result<VirtioPciBlk> {
        Self::open_at(path, 1, VIRTIO_BLK_IRQ)
    }

    pub fn open_at(path: &Path, slot: u8, irq: u32) -> std::io::Result<VirtioPciBlk> {
        let mut blk = VirtioBlk::open(path, VirtQueue::new(QUEUE_SIZE, 0))?;
        blk.slot = slot;
        Ok(VirtioPciBlk {
            slot,
            irq,
            blk,
            bar0: 0xC000 + slot as u32 * 0x40 | 1,
            bar0_sizing: false,
            command: 0x1,
            guest_features: 0,
            queue_select: 0,
            queue_pfn: 0,
            status: 0,
            isr: 0,
        })
    }

    pub fn io_base(&self) -> Option<u16> {
        if self.command & 0x1 != 0 && self.bar0 & 0x1 != 0 {
            Some((self.bar0 & !0x3) as u16)
        } else {
            None
        }
    }

    pub fn irq_pending(&self) -> bool {
        self.isr & 0x1 != 0
    }

    fn config_read(&self, offset: u8) -> u32 {
        match offset {
            0x00 => 0x1001_1AF4, // device id | vendor id
            0x04 => (0x0010_0000) | self.command as u32, // status | command
            0x08 => 0x0100_0000, // class 01 (mass storage) subclass 00, rev 0
            0x0C => 0x0000_0000, // BIST/header type/latency/cache line
            0x10 => {
                if self.bar0_sizing {
                    (!((BAR0_SIZE - 1) as i32) as u32) | 0x1
                } else {
                    self.bar0
                }
            }
            0x2C => 0x0002_1AF4, // subsystem id (blk=2) | subsystem vendor
            0x3C => (1 << 8) | self.irq, // interrupt pin A | line
            _ => 0,
        }
    }

    fn config_write(&mut self, offset: u8, value: u32) {
        match offset {
            0x04 => self.command = (value & 0xFFFF) as u16,
            0x10 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing = true;
                } else {
                    self.bar0_sizing = false;
                    self.bar0 = (value & !(BAR0_SIZE - 1)) | 0x1;
                }
            }
            0x3C => {} // interrupt line: guest may rewrite, we keep ours
            _ => {}
        }
    }

    /// I/O port read within BAR0. `mem` is guest RAM (for queue access).
    pub fn io_read(&mut self, offset: u16, size: usize) -> u32 {
        let isr = self.isr;
        if offset == 0x13 {
            self.isr = 0;
        }
        let mut b = [0u8; 64];
        b[0x00..0x04].copy_from_slice(&HOST_FEATURES.to_le_bytes());
        b[0x04..0x08].copy_from_slice(&self.guest_features.to_le_bytes());
        b[0x08..0x0C].copy_from_slice(&self.queue_pfn.to_le_bytes());
        b[0x0C..0x0E].copy_from_slice(&QUEUE_SIZE.to_le_bytes());
        b[0x0E..0x10].copy_from_slice(&self.queue_select.to_le_bytes());
        b[0x12] = self.status;
        b[0x13] = isr;
        b[0x14..0x1C].copy_from_slice(&self.blk.capacity_sectors.to_le_bytes());
        slice_read(&b, offset, size)
    }

    /// I/O port write within BAR0. Returns true if an IRQ should be raised.
    pub fn io_write(&mut self, offset: u16, value: u32, mem: &mut [u8]) -> bool {
        match offset {
            0x04 => self.guest_features = value & HOST_FEATURES,
            0x08 => {
                self.queue_pfn = value;
                if value != 0 {
                    self.blk.queue = VirtQueue::new(QUEUE_SIZE, value as u64 * 4096);
                }
            }
            0x0E => self.queue_select = value as u16,
            0x10 => {
                // queue notify: process the (only) request queue
                if self.queue_pfn != 0 {
                    let handled = self.blk.process(mem);
                    if handled > 0 {
                        eprintln!(
                            "[blk] slot {} handled {} request(s), total {}",
                            self.slot, handled, self.blk.requests
                        );
                        self.isr |= 0x1;
                        return true;
                    }
                }
            }
            0x12 => {
                self.status = value as u8;
                if self.status == 0 {
                    // device reset
                    self.guest_features = 0;
                    self.queue_pfn = 0;
                    self.isr = 0;
                }
            }
            _ => {}
        }
        false
    }
}


/// Legacy virtio-net on PCI slot 2 (1af4:1000, subsystem 1af4:0001).
/// Config space at BAR0+0x14: MAC (6 bytes), status u16 (link up = 1).
pub struct VirtioPciNet {
    pub net: VirtioNet,
    bar0: u32,
    bar0_sizing: bool,
    command: u16,
    guest_features: u32,
    queue_select: u16,
    queue_pfns: [u32; 2],
    status: u8,
    isr: u8,
}

const NET_HOST_FEATURES: u32 = (1 << 5) | (1 << 16); // MAC | STATUS

impl VirtioPciNet {
    pub fn new() -> VirtioPciNet {
        VirtioPciNet {
            net: VirtioNet::new(),
            bar0: 0xC000 + 7 * 0x40 | 1,
            bar0_sizing: false,
            command: 0x1,
            guest_features: 0,
            queue_select: 0,
            queue_pfns: [0; 2],
            status: 0,
            isr: 0,
        }
    }

    pub fn io_base(&self) -> Option<u16> {
        if self.command & 0x1 != 0 && self.bar0 & 0x1 != 0 {
            Some((self.bar0 & !0x3) as u16)
        } else {
            None
        }
    }

    fn config_read(&self, offset: u8) -> u32 {
        match offset {
            0x00 => 0x1000_1AF4,
            0x04 => 0x0010_0000 | self.command as u32,
            0x08 => 0x0200_0000, // class 02 network, subclass 00 ethernet
            0x10 => {
                if self.bar0_sizing {
                    (!((BAR0_SIZE - 1) as i32) as u32) | 0x1
                } else {
                    self.bar0
                }
            }
            0x2C => 0x0001_1AF4,
            0x3C => (1 << 8) | VIRTIO_NET_IRQ,
            _ => 0,
        }
    }

    fn config_write(&mut self, offset: u8, value: u32) {
        match offset {
            0x04 => self.command = (value & 0xFFFF) as u16,
            0x10 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing = true;
                } else {
                    self.bar0_sizing = false;
                    self.bar0 = (value & !(BAR0_SIZE - 1)) | 0x1;
                }
            }
            _ => {}
        }
    }

    pub fn io_read(&mut self, offset: u16, size: usize) -> u32 {
        let isr = self.isr;
        if offset == 0x13 {
            self.isr = 0;
        }
        let mut b = [0u8; 64];
        b[0x00..0x04].copy_from_slice(&NET_HOST_FEATURES.to_le_bytes());
        b[0x04..0x08].copy_from_slice(&self.guest_features.to_le_bytes());
        b[0x08..0x0C]
            .copy_from_slice(&self.queue_pfns[self.queue_select.min(1) as usize].to_le_bytes());
        b[0x0C..0x0E].copy_from_slice(&QUEUE_SIZE.to_le_bytes());
        b[0x0E..0x10].copy_from_slice(&self.queue_select.to_le_bytes());
        b[0x12] = self.status;
        b[0x13] = isr;
        b[0x14..0x1A].copy_from_slice(&self.net.mac);
        b[0x1A..0x1C].copy_from_slice(&1u16.to_le_bytes());
        slice_read(&b, offset, size)
    }

    pub fn io_write(&mut self, offset: u16, value: u32, mem: &mut [u8]) -> bool {
        match offset {
            0x04 => self.guest_features = value & NET_HOST_FEATURES,
            0x08 => {
                let q = self.queue_select.min(1) as usize;
                self.queue_pfns[q] = value;
                if value != 0 {
                    let queue = VirtQueue::new(QUEUE_SIZE, value as u64 * 4096);
                    if q == 0 {
                        self.net.rx_queue = queue;
                    } else {
                        self.net.tx_queue = queue;
                    }
                }
            }
            0x0E => self.queue_select = value as u16,
            0x10 => {
                // Notify: queue 1 = TX (loopback to RX for now).
                if value == 1 && self.queue_pfns[1] != 0 {
                    let delivered = self.net.process_backend(mem);
                    if delivered > 0 || self.net.tx_packets > 0 {
                        self.isr |= 0x1;
                        return true;
                    }
                }
            }
            0x12 => {
                self.status = value as u8;
                if self.status == 0 {
                    self.guest_features = 0;
                    self.queue_pfns = [0; 2];
                    self.isr = 0;
                }
            }
            _ => {}
        }
        false
    }
}

impl Default for VirtioPciNet {
    fn default() -> Self {
        Self::new()
    }
}

/// Legacy virtio-rng (1af4:1005, subsystem 4): queue 0 filled from
/// host /dev/urandom. First-stage ramdisk loads virtio-rng.ko.
pub struct VirtioPciRng {
    bar0: u32,
    bar0_sizing: bool,
    command: u16,
    guest_features: u32,
    queue_pfn: u32,
    status: u8,
    isr: u8,
    pub bytes_served: u64,
}

impl VirtioPciRng {
    pub fn new() -> VirtioPciRng {
        VirtioPciRng {
            bar0: 0xC000 + 10 * 0x40 | 1,
            bar0_sizing: false,
            command: 0x1,
            guest_features: 0,
            queue_pfn: 0,
            status: 0,
            isr: 0,
            bytes_served: 0,
        }
    }
    pub fn io_base(&self) -> Option<u16> {
        if self.command & 0x1 != 0 && self.bar0 & 0x1 != 0 {
            Some((self.bar0 & !0x3) as u16)
        } else {
            None
        }
    }
    fn config_read(&self, offset: u8) -> u32 {
        match offset {
            0x00 => 0x1005_1AF4,
            0x04 => 0x0010_0000 | self.command as u32,
            0x08 => 0xFF00_0000,
            0x10 => {
                if self.bar0_sizing {
                    (!((BAR0_SIZE - 1) as i32) as u32) | 0x1
                } else {
                    self.bar0
                }
            }
            0x2C => 0x0004_1AF4,
            0x3C => (1 << 8) | RNG_IRQ,
            _ => 0,
        }
    }
    fn config_write(&mut self, offset: u8, value: u32) {
        match offset {
            0x04 => self.command = (value & 0xFFFF) as u16,
            0x10 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing = true;
                } else {
                    self.bar0_sizing = false;
                    self.bar0 = (value & !(BAR0_SIZE - 1)) | 0x1;
                }
            }
            _ => {}
        }
    }
    pub fn io_read(&mut self, offset: u16, size: usize) -> u32 {
        let v = match offset {
            0x08 => self.queue_pfn,
            0x0C => QUEUE_SIZE as u32,
            0x12 => self.status as u32,
            0x13 => {
                let isr = self.isr;
                self.isr = 0;
                isr as u32
            }
            _ => 0,
        };
        match size {
            1 => v & 0xFF,
            2 => v & 0xFFFF,
            _ => v,
        }
    }
    pub fn io_write(&mut self, offset: u16, value: u32, mem: &mut [u8]) -> bool {
        match offset {
            0x04 => self.guest_features = value,
            0x08 => self.queue_pfn = value,
            0x10 => {
                if self.queue_pfn != 0 {
                    let mut queue = VirtQueue::new(QUEUE_SIZE, self.queue_pfn as u64 * 4096);
                    let mut handled = false;
                    while let Some((head, chain)) = queue.pop_chain(mem) {
                        let mut written = 0u32;
                        for d in &chain {
                            let start = d.addr as usize;
                            let len = d.len as usize;
                            if start + len <= mem.len() {
                                if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                                    use std::io::Read;
                                    let _ = f.read_exact(&mut mem[start..start + len]);
                                }
                                written += d.len;
                                self.bytes_served += d.len as u64;
                            }
                        }
                        queue.push_used(mem, head, written);
                        handled = true;
                    }
                    if handled {
                        self.isr |= 1;
                        return true;
                    }
                }
            }
            0x12 => {
                self.status = value as u8;
                if self.status == 0 {
                    self.queue_pfn = 0;
                    self.isr = 0;
                }
            }
            _ => {}
        }
        false
    }
}

impl Default for VirtioPciRng {
    fn default() -> Self {
        Self::new()
    }
}

/// Legacy virtio-console (1af4:1003, subsystem 3): queue 0 RX, queue 1
/// TX, config cols/rows. TX bytes captured host-side; RX injectable.
/// First-stage ramdisk loads virtio_console.ko.
pub struct VirtioPciConsole {
    bar0: u32,
    bar0_sizing: bool,
    command: u16,
    guest_features: u32,
    queue_select: u16,
    queue_pfns: [u32; 2],
    status: u8,
    isr: u8,
    pub output: Vec<u8>,
    pub pending_input: Vec<u8>,
}

impl VirtioPciConsole {
    pub fn new() -> VirtioPciConsole {
        VirtioPciConsole {
            bar0: 0xC000 + 11 * 0x40 | 1,
            bar0_sizing: false,
            command: 0x1,
            guest_features: 0,
            queue_select: 0,
            queue_pfns: [0; 2],
            status: 0,
            isr: 0,
            output: Vec::new(),
            pending_input: Vec::new(),
        }
    }
    pub fn io_base(&self) -> Option<u16> {
        if self.command & 0x1 != 0 && self.bar0 & 0x1 != 0 {
            Some((self.bar0 & !0x3) as u16)
        } else {
            None
        }
    }
    fn config_read(&self, offset: u8) -> u32 {
        match offset {
            0x00 => 0x1003_1AF4,
            0x04 => 0x0010_0000 | self.command as u32,
            0x08 => 0x0700_0000,
            0x10 => {
                if self.bar0_sizing {
                    (!((BAR0_SIZE - 1) as i32) as u32) | 0x1
                } else {
                    self.bar0
                }
            }
            0x2C => 0x0003_1AF4,
            0x3C => (1 << 8) | CONSOLE_IRQ,
            _ => 0,
        }
    }
    fn config_write(&mut self, offset: u8, value: u32) {
        match offset {
            0x04 => self.command = (value & 0xFFFF) as u16,
            0x10 => {
                if value == 0xFFFF_FFFF {
                    self.bar0_sizing = true;
                } else {
                    self.bar0_sizing = false;
                    self.bar0 = (value & !(BAR0_SIZE - 1)) | 0x1;
                }
            }
            _ => {}
        }
    }
    pub fn io_read(&mut self, offset: u16, size: usize) -> u32 {
        let isr = self.isr;
        if offset == 0x13 {
            self.isr = 0;
        }
        let mut b = [0u8; 64];
        b[0x00..0x04].copy_from_slice(&1u32.to_le_bytes());
        b[0x04..0x08].copy_from_slice(&self.guest_features.to_le_bytes());
        b[0x08..0x0C]
            .copy_from_slice(&self.queue_pfns[self.queue_select.min(1) as usize].to_le_bytes());
        b[0x0C..0x0E].copy_from_slice(&QUEUE_SIZE.to_le_bytes());
        b[0x0E..0x10].copy_from_slice(&self.queue_select.to_le_bytes());
        b[0x12] = self.status;
        b[0x13] = isr;
        b[0x14..0x16].copy_from_slice(&80u16.to_le_bytes());
        b[0x16..0x18].copy_from_slice(&25u16.to_le_bytes());
        slice_read(&b, offset, size)
    }
    pub fn io_write(&mut self, offset: u16, value: u32, mem: &mut [u8]) -> bool {
        match offset {
            0x04 => self.guest_features = value & 1,
            0x08 => self.queue_pfns[self.queue_select.min(1) as usize] = value,
            0x0E => self.queue_select = value as u16,
            0x10 => {
                // notify queue value: 0=RX fill, 1=TX drain
                let q = (value as usize).min(1);
                if self.queue_pfns[q] == 0 {
                    return false;
                }
                let mut queue =
                    VirtQueue::new(QUEUE_SIZE, self.queue_pfns[q] as u64 * 4096);
                let mut handled = false;
                while let Some((head, chain)) = queue.pop_chain(mem) {
                    if q == 1 {
                        for d in &chain {
                            let start = d.addr as usize;
                            self.output
                                .extend_from_slice(&mem[start..start + d.len as usize]);
                        }
                        queue.push_used(mem, head, 0);
                        handled = true;
                    } else if !self.pending_input.is_empty() {
                        let mut written = 0u32;
                        for d in &chain {
                            let n = (d.len as usize).min(self.pending_input.len());
                            let start = d.addr as usize;
                            mem[start..start + n]
                                .copy_from_slice(&self.pending_input[..n]);
                            self.pending_input.drain(..n);
                            written += n as u32;
                            if self.pending_input.is_empty() {
                                break;
                            }
                        }
                        queue.push_used(mem, head, written);
                        handled = true;
                    } else {
                        break;
                    }
                }
                if handled {
                    self.isr |= 1;
                    return true;
                }
            }
            0x12 => {
                self.status = value as u8;
                if self.status == 0 {
                    self.queue_pfns = [0; 2];
                    self.isr = 0;
                }
            }
            _ => {}
        }
        false
    }
}

impl Default for VirtioPciConsole {
    fn default() -> Self {
        Self::new()
    }
}

/// PCI bus with config mechanism #1: host bridge, virtio-blk, virtio-net.
pub struct PciBus {
    config_address: u32,
    pub blks: Vec<VirtioPciBlk>,
    pub net: Option<VirtioPciNet>,
    pub gpu: Option<ModernDevice>,
    pub input: Option<ModernDevice>,
    pub vsock: Option<ModernDevice>,
    pub rng: Option<VirtioPciRng>,
    pub console: Option<VirtioPciConsole>,
}

impl PciBus {

    /// (irq, asserted) for every device, from ISR state: PCI INTx is
    /// level-triggered, asserted while ISR is nonzero.
    pub fn irq_levels(&self) -> Vec<(u32, bool)> {
        let mut v: Vec<(u32, bool)> =
            self.blks.iter().map(|b| (b.irq, b.isr != 0)).collect();
        if let Some(n) = &self.net {
            v.push((VIRTIO_NET_IRQ, n.isr != 0));
        }
        if let Some(g) = &self.gpu {
            v.push((g.irq, g.isr_pending()));
        }
        if let Some(i) = &self.input {
            v.push((i.irq, i.isr_pending()));
        }
        if let Some(vs) = &self.vsock {
            v.push((vs.irq, vs.isr_pending()));
        }
        if let Some(r) = &self.rng {
            v.push((RNG_IRQ, r.isr != 0));
        }
        if let Some(c) = &self.console {
            v.push((CONSOLE_IRQ, c.isr != 0));
        }
        v
    }
    pub fn new(blks: Vec<VirtioPciBlk>) -> PciBus {
        PciBus {
            config_address: 0,
            blks,
            net: None,
            gpu: None,
            input: None,
            vsock: None,
            rng: None,
            console: None,
        }
    }

    pub fn with_net(mut self, net: VirtioPciNet) -> PciBus {
        self.net = Some(net);
        self
    }

    pub fn with_gpu(mut self, gpu: ModernDevice) -> PciBus {
        self.gpu = Some(gpu);
        self
    }

    pub fn with_input(mut self, input: ModernDevice) -> PciBus {
        self.input = Some(input);
        self
    }

    pub fn with_vsock(mut self, vsock: ModernDevice) -> PciBus {
        self.vsock = Some(vsock);
        self
    }

    pub fn with_rng(mut self, rng: VirtioPciRng) -> PciBus {
        self.rng = Some(rng);
        self
    }

    pub fn with_console(mut self, console: VirtioPciConsole) -> PciBus {
        self.console = Some(console);
        self
    }

    /// MMIO access for modern virtio devices. Returns (value, irq).
    pub fn mmio_read(&mut self, addr: u64, size: usize) -> Option<u32> {
        for dev in [&mut self.gpu, &mut self.input, &mut self.vsock] {
            if let Some(dev) = dev {
                if dev.handles_mmio(addr) {
                    let base = dev.mmio_base().unwrap() as u64;
                    return Some(dev.mmio_read((addr - base) as u32, size));
                }
            }
        }
        None
    }

    pub fn mmio_write(
        &mut self,
        addr: u64,
        value: u32,
        mem: &mut [u8],
    ) -> Option<Option<u32>> {
        for dev in [&mut self.gpu, &mut self.input, &mut self.vsock] {
            if let Some(dev) = dev {
                if dev.handles_mmio(addr) {
                    let base = dev.mmio_base().unwrap() as u64;
                    let irq = dev
                        .mmio_write((addr - base) as u32, value, mem)
                        .then_some(dev.irq);
                    return Some(irq);
                }
            }
        }
        None
    }

    pub fn handles(&self, port: u16) -> bool {
        port == PCI_CONFIG_ADDRESS
            || (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port)
            || self.blks.iter().any(|b| {
                b.io_base()
                    .map(|base| (base..base + BAR0_SIZE as u16).contains(&port))
                    .unwrap_or(false)
            })
            || self
                .net
                .as_ref()
                .and_then(|n| n.io_base())
                .map(|base| (base..base + BAR0_SIZE as u16).contains(&port))
                .unwrap_or(false)
            || self
                .rng
                .as_ref()
                .and_then(|n| n.io_base())
                .map(|base| (base..base + BAR0_SIZE as u16).contains(&port))
                .unwrap_or(false)
            || self
                .console
                .as_ref()
                .and_then(|n| n.io_base())
                .map(|base| (base..base + BAR0_SIZE as u16).contains(&port))
                .unwrap_or(false)
    }

    fn selected(&self) -> Option<(u8, u8, u8)> {
        // (device, function, offset) when enable bit set, bus 0
        if self.config_address & 0x8000_0000 == 0 {
            return None;
        }
        let bus = ((self.config_address >> 16) & 0xFF) as u8;
        if bus != 0 {
            return None;
        }
        let device = ((self.config_address >> 11) & 0x1F) as u8;
        let function = ((self.config_address >> 8) & 0x7) as u8;
        let offset = (self.config_address & 0xFC) as u8;
        Some((device, function, offset))
    }

    pub fn io_read(&mut self, port: u16, size: usize) -> u32 {
        if port == PCI_CONFIG_ADDRESS {
            return self.config_address;
        }
        if (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port) {
            let shift = (port - PCI_CONFIG_DATA) as u32 * 8;
            let value = match self.selected() {
                Some((0, 0, offset)) => match offset {
                    0x00 => 0x1237_8086, // host bridge
                    0x08 => 0x0600_0000, // class 06 bridge, subclass 00 host
                    _ => 0,
                },
                Some((slot, 0, offset))
                    if self.blks.iter().any(|b| b.slot == slot) =>
                {
                    self.blks
                        .iter()
                        .find(|b| b.slot == slot)
                        .map(|b| b.config_read(offset))
                        .unwrap_or(0xFFFF_FFFF)
                }
                Some((NET_SLOT, 0, offset)) => self
                    .net
                    .as_ref()
                    .map(|n| n.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                Some((GPU_SLOT, 0, offset)) => self
                    .gpu
                    .as_ref()
                    .map(|d| d.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                Some((INPUT_SLOT, 0, offset)) => self
                    .input
                    .as_ref()
                    .map(|d| d.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                Some((VSOCK_SLOT, 0, offset)) => self
                    .vsock
                    .as_ref()
                    .map(|d| d.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                Some((RNG_SLOT, 0, offset)) => self
                    .rng
                    .as_ref()
                    .map(|d| d.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                Some((CONSOLE_SLOT, 0, offset)) => self
                    .console
                    .as_ref()
                    .map(|d| d.config_read(offset))
                    .unwrap_or(0xFFFF_FFFF),
                _ => 0xFFFF_FFFF,
            };
            return match size {
                1 => (value >> shift) & 0xFF,
                2 => (value >> shift) & 0xFFFF,
                _ => value,
            };
        }
        for blk in &mut self.blks {
            if let Some(base) = blk.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return blk.io_read(port - base, size);
                }
            }
        }
        if let Some(net) = &mut self.net {
            if let Some(base) = net.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return net.io_read(port - base, size);
                }
            }
        }
        if let Some(rng) = &mut self.rng {
            if let Some(base) = rng.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return rng.io_read(port - base, size);
                }
            }
        }
        if let Some(console) = &mut self.console {
            if let Some(base) = console.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return console.io_read(port - base, size);
                }
            }
        }
        0xFFFF_FFFF
    }

    /// Returns the IRQ number raised by this write, if any.
    pub fn io_write(&mut self, port: u16, value: u32, size: usize, mem: &mut [u8]) -> Option<u32> {
        if port == PCI_CONFIG_ADDRESS {
            self.config_address = value;
            return None;
        }
        if (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port) {
            if let Some((slot, 0, offset)) = self.selected() {
                if slot == GPU_SLOT || slot == INPUT_SLOT || slot == VSOCK_SLOT {
                    let dev = if slot == GPU_SLOT {
                        &mut self.gpu
                    } else if slot == INPUT_SLOT {
                        &mut self.input
                    } else {
                        &mut self.vsock
                    };
                    if let Some(dev) = dev {
                        let shift = (port - PCI_CONFIG_DATA) as u32 * 8;
                        let mask = match size {
                            1 => 0xFFu32 << shift,
                            2 => 0xFFFFu32 << shift,
                            _ => 0xFFFF_FFFF,
                        };
                        let current = dev.config_read(offset);
                        let merged = (current & !mask) | ((value << shift) & mask);
                        dev.config_write(offset, merged);
                    }
                    return None;
                }
            }
            if let Some((NET_SLOT, 0, offset)) = self.selected() {
                if let Some(net) = &mut self.net {
                    let shift = (port - PCI_CONFIG_DATA) as u32 * 8;
                    let mask = match size {
                        1 => 0xFFu32 << shift,
                        2 => 0xFFFFu32 << shift,
                        _ => 0xFFFF_FFFF,
                    };
                    let current = net.config_read(offset);
                    let merged = (current & !mask) | ((value << shift) & mask);
                    net.config_write(offset, merged);
                }
                return None;
            }
            if let Some((RNG_SLOT, 0, offset)) = self.selected() {
                if let Some(rng) = &mut self.rng {
                    rng.config_write(offset, value);
                }
                return None;
            }
            if let Some((CONSOLE_SLOT, 0, offset)) = self.selected() {
                if let Some(console) = &mut self.console {
                    console.config_write(offset, value);
                }
                return None;
            }
            if let Some((slot, 0, offset)) = self.selected() {
                if let Some(blk) = self.blks.iter_mut().find(|b| b.slot == slot) {
                    // Merge partial writes into the 32-bit register.
                    let shift = (port - PCI_CONFIG_DATA) as u32 * 8;
                    let mask = match size {
                        1 => 0xFFu32 << shift,
                        2 => 0xFFFFu32 << shift,
                        _ => 0xFFFF_FFFF,
                    };
                    let current = blk.config_read(offset);
                    let merged = (current & !mask) | ((value << shift) & mask);
                    blk.config_write(offset, merged);
                }
            }
            return None;
        }
        for blk in &mut self.blks {
            if let Some(base) = blk.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    let irq = blk.irq;
                    return blk.io_write(port - base, value, mem).then_some(irq);
                }
            }
        }
        if let Some(net) = &mut self.net {
            if let Some(base) = net.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return net.io_write(port - base, value, mem).then_some(VIRTIO_NET_IRQ);
                }
            }
        }
        if let Some(rng) = &mut self.rng {
            if let Some(base) = rng.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return rng.io_write(port - base, value, mem).then_some(RNG_IRQ);
                }
            }
        }
        if let Some(console) = &mut self.console {
            if let Some(base) = console.io_base() {
                if (base..base + BAR0_SIZE as u16).contains(&port) {
                    return console
                        .io_write(port - base, value, mem)
                        .then_some(CONSOLE_IRQ);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT};

    fn cfg_write(bus: &mut PciBus, dev: u32, off: u32, val: u32, mem: &mut [u8]) {
        bus.io_write(PCI_CONFIG_ADDRESS, 0x8000_0000 | (dev << 11) | off, 4, mem);
        bus.io_write(PCI_CONFIG_DATA, val, 4, mem);
    }
    fn cfg_read(bus: &mut PciBus, dev: u32, off: u32, mem: &mut [u8]) -> u32 {
        bus.io_write(PCI_CONFIG_ADDRESS, 0x8000_0000 | (dev << 11) | off, 4, mem);
        bus.io_read(PCI_CONFIG_DATA, 4)
    }

    #[test]
    fn kernel_driver_sequence_read_write() {
        let path = std::env::temp_dir().join("android-rust-emu-pci-test.img");
        std::fs::write(&path, vec![0u8; 4 * 1024 * 1024]).unwrap();
        let mut mem = vec![0u8; 1024 * 1024];
        let mut bus = PciBus::new(vec![VirtioPciBlk::open(&path).unwrap()]);

        // Enumerate: host bridge + virtio-blk, nothing at slot 2.
        assert_eq!(cfg_read(&mut bus, 0, 0, &mut mem), 0x1237_8086);
        assert_eq!(cfg_read(&mut bus, 1, 0, &mut mem), 0x1001_1AF4);
        assert_eq!(cfg_read(&mut bus, 2, 0, &mut mem), 0xFFFF_FFFF);
        assert_eq!(cfg_read(&mut bus, 1, 0x2C, &mut mem), 0x0002_1AF4);
        assert_eq!(cfg_read(&mut bus, 1, 0x3C, &mut mem) & 0xFF, VIRTIO_BLK_IRQ);

        // BAR0 sizing probe, then assign I/O base 0xC000 and enable I/O.
        cfg_write(&mut bus, 1, 0x10, 0xFFFF_FFFF, &mut mem);
        assert_eq!(cfg_read(&mut bus, 1, 0x10, &mut mem), 0xFFFF_FFC1);
        cfg_write(&mut bus, 1, 0x10, 0xC000, &mut mem);
        assert_eq!(cfg_read(&mut bus, 1, 0x10, &mut mem), 0xC001);
        cfg_write(&mut bus, 1, 0x04, 0x1, &mut mem); // command: I/O enable
        let base = 0xC000u16;
        assert!(bus.handles(base));

        // Virtio legacy init: reset, ACKNOWLEDGE|DRIVER, features, queue.
        bus.io_write(base + 0x12, 0, 1, &mut mem);
        bus.io_write(base + 0x12, 1 | 2, 1, &mut mem);
        let host_features = bus.io_read(base + 0x00, 4);
        assert_eq!(host_features, HOST_FEATURES);
        bus.io_write(base + 0x04, host_features, 4, &mut mem);
        assert_eq!(bus.io_read(base + 0x0C, 2), QUEUE_SIZE as u32);
        // capacity: 4 MiB / 512 = 8192 sectors
        assert_eq!(bus.io_read(base + 0x14, 4), 8192);
        let queue_addr = 0x1_0000u64;
        bus.io_write(base + 0x0E, 0, 2, &mut mem); // queue select 0
        bus.io_write(base + 0x08, (queue_addr / 4096) as u32, 4, &mut mem); // PFN
        bus.io_write(base + 0x12, 1 | 2 | 4, 1, &mut mem); // + DRIVER_OK

        // Build a write request: "COC!" at sector 4.
        let q = VirtQueue::new(QUEUE_SIZE, queue_addr);
        let hdr = 0x2_0000u64;
        let data = 0x2_1000u64;
        let status = 0x2_2000u64;
        mem[hdr as usize..hdr as usize + 4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        mem[hdr as usize + 8..hdr as usize + 16].copy_from_slice(&4u64.to_le_bytes());
        mem[data as usize..data as usize + 4].copy_from_slice(b"COC!");
        let put_desc = |mem: &mut [u8], idx: u16, addr: u64, len: u32, flags: u16, next: u16| {
            let b = (q.desc_addr + idx as u64 * 16) as usize;
            mem[b..b + 8].copy_from_slice(&addr.to_le_bytes());
            mem[b + 8..b + 12].copy_from_slice(&len.to_le_bytes());
            mem[b + 12..b + 14].copy_from_slice(&flags.to_le_bytes());
            mem[b + 14..b + 16].copy_from_slice(&next.to_le_bytes());
        };
        put_desc(&mut mem, 0, hdr, 16, 1, 1);
        put_desc(&mut mem, 1, data, 512, 1, 2);
        put_desc(&mut mem, 2, status, 1, 2, 0);
        mem[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
            .copy_from_slice(&1u16.to_le_bytes());
        mem[q.avail_addr as usize + 4..q.avail_addr as usize + 6]
            .copy_from_slice(&0u16.to_le_bytes());

        // Notify -> IRQ raised, ISR set, status OK, used ring advanced.
        assert_eq!(bus.io_write(base + 0x10, 0, 2, &mut mem), Some(VIRTIO_BLK_IRQ));
        assert_eq!(mem[status as usize], VIRTIO_BLK_S_OK);
        assert_eq!(bus.io_read(base + 0x13, 1), 1); // ISR, clears on read
        assert_eq!(bus.io_read(base + 0x13, 1), 0);
        let used_idx = u16::from_le_bytes([
            mem[q.used_addr as usize + 2],
            mem[q.used_addr as usize + 3],
        ]);
        assert_eq!(used_idx, 1);

        // Read it back through the same transport.
        mem[hdr as usize..hdr as usize + 4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        let data2 = 0x2_3000u64;
        put_desc(&mut mem, 1, data2, 512, 1 | 2, 2);
        mem[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
            .copy_from_slice(&2u16.to_le_bytes());
        mem[q.avail_addr as usize + 6..q.avail_addr as usize + 8]
            .copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(bus.io_write(base + 0x10, 0, 2, &mut mem), Some(VIRTIO_BLK_IRQ));
        assert_eq!(&mem[data2 as usize..data2 as usize + 4], b"COC!");
        assert_eq!(mem[status as usize], VIRTIO_BLK_S_OK);

        std::fs::remove_file(&path).ok();
    }
    #[test]
    fn virtio_net_driver_sequence_loopback() {
        let mut mem = vec![0u8; 1024 * 1024];
        let mut bus = PciBus::new(vec![]).with_net(VirtioPciNet::new());
        assert_eq!(cfg_read(&mut bus, NET_SLOT as u32, 0, &mut mem), 0x1000_1AF4);
        assert_eq!(cfg_read(&mut bus, NET_SLOT as u32, 0x3C, &mut mem) & 0xFF, VIRTIO_NET_IRQ);
        cfg_write(&mut bus, NET_SLOT as u32, 0x10, 0xFFFF_FFFF, &mut mem);
        assert_eq!(cfg_read(&mut bus, NET_SLOT as u32, 0x10, &mut mem), 0xFFFF_FFC1);
        cfg_write(&mut bus, NET_SLOT as u32, 0x10, 0xC100, &mut mem);
        cfg_write(&mut bus, NET_SLOT as u32, 0x04, 0x1, &mut mem);
        let base = 0xC100u16;
        bus.io_write(base + 0x12, 0, 1, &mut mem);
        bus.io_write(base + 0x12, 1 | 2, 1, &mut mem);
        let features = bus.io_read(base, 4);
        assert_eq!(features, NET_HOST_FEATURES);
        bus.io_write(base + 0x04, features, 4, &mut mem);
        // MAC + link status in device config
        assert_eq!(bus.io_read(base + 0x14, 4), 0x1200_5452);
        assert_eq!(bus.io_read(base + 0x18, 4), 0x0001_5634);
        // RX queue at 0x30000, TX queue at 0x40000
        bus.io_write(base + 0x0E, 0, 2, &mut mem);
        bus.io_write(base + 0x08, 0x30, 4, &mut mem);
        bus.io_write(base + 0x0E, 1, 2, &mut mem);
        bus.io_write(base + 0x08, 0x40, 4, &mut mem);
        bus.io_write(base + 0x12, 1 | 2 | 4, 1, &mut mem);

        let rx_q = VirtQueue::new(QUEUE_SIZE, 0x3_0000);
        let tx_q = VirtQueue::new(QUEUE_SIZE, 0x4_0000);
        let put_desc = |mem: &mut [u8], q: &VirtQueue, idx: u16, addr: u64, len: u32, flags: u16| {
            let b = (q.desc_addr + idx as u64 * 16) as usize;
            mem[b..b + 8].copy_from_slice(&addr.to_le_bytes());
            mem[b + 8..b + 12].copy_from_slice(&len.to_le_bytes());
            mem[b + 12..b + 14].copy_from_slice(&flags.to_le_bytes());
            mem[b + 14..b + 16].copy_from_slice(&0u16.to_le_bytes());
        };
        // Post one RX buffer (2048 bytes at 0x50000).
        put_desc(&mut mem, &rx_q, 0, 0x5_0000, 2048, 2);
        mem[rx_q.avail_addr as usize + 2..rx_q.avail_addr as usize + 4]
            .copy_from_slice(&1u16.to_le_bytes());
        // TX frame: 10-byte header + "PING" ethernet payload at 0x51000.
        mem[0x5_100A..0x5_100E].copy_from_slice(b"PING");
        put_desc(&mut mem, &tx_q, 0, 0x5_1000, 14, 0);
        mem[tx_q.avail_addr as usize + 2..tx_q.avail_addr as usize + 4]
            .copy_from_slice(&1u16.to_le_bytes());

        // Notify TX -> loopback delivers into RX, IRQ 10 raised.
        assert_eq!(
            bus.io_write(base + 0x10, 1, 2, &mut mem),
            Some(VIRTIO_NET_IRQ)
        );
        assert_eq!(bus.io_read(base + 0x13, 1), 1);
        assert_eq!(&mem[0x5_000A..0x5_000E], b"PING");
        let rx_used = u16::from_le_bytes([
            mem[rx_q.used_addr as usize + 2],
            mem[rx_q.used_addr as usize + 3],
        ]);
        assert_eq!(rx_used, 1);
    }

}
