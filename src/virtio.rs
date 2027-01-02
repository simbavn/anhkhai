//! Virtqueue + virtio-blk device model (split virtqueue, legacy layout),
//! plus a minimal input-event queue for touch/mouse/keyboard.
//!
//! The transport binding (virtio-pci config space / BARs) is the next
//! step; the queue and block-request processing here is transport
//! agnostic and unit-tested against synthetic guest memory.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

fn rd16(mem: &[u8], addr: u64) -> u16 {
    u16::from_le_bytes([mem[addr as usize], mem[addr as usize + 1]])
}
fn rd32(mem: &[u8], addr: u64) -> u32 {
    let a = addr as usize;
    u32::from_le_bytes([mem[a], mem[a + 1], mem[a + 2], mem[a + 3]])
}
fn rd64(mem: &[u8], addr: u64) -> u64 {
    let a = addr as usize;
    let mut v = [0u8; 8];
    v.copy_from_slice(&mem[a..a + 8]);
    u64::from_le_bytes(v)
}
fn wr16(mem: &mut [u8], addr: u64, v: u16) {
    mem[addr as usize..addr as usize + 2].copy_from_slice(&v.to_le_bytes());
}
fn wr32(mem: &mut [u8], addr: u64, v: u32) {
    mem[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
}

/// Split virtqueue layout in guest memory:
///   desc table: queue_size * 16 bytes at `desc_addr`
///   avail ring: flags u16, idx u16, ring[queue_size] u16, used_event u16
///   used ring:  flags u16, idx u16, ring[queue_size] {id u32, len u32}
#[derive(Debug, Clone, Copy)]
pub struct VirtQueue {
    pub size: u16,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub last_avail_idx: u16,
}

impl VirtQueue {
    pub fn new(size: u16, desc_addr: u64) -> VirtQueue {
        // Standard legacy layout: avail right after descriptors (2-byte
        // aligned), used page-aligned after avail.
        let avail_addr = desc_addr + size as u64 * 16;
        let used_addr = (avail_addr + 6 + size as u64 * 2 + 4095) & !4095;
        VirtQueue {
            size,
            desc_addr,
            avail_addr,
            used_addr,
            last_avail_idx: 0,
        }
    }

    fn descriptor(&self, mem: &[u8], idx: u16) -> Descriptor {
        let base = self.desc_addr + idx as u64 * 16;
        Descriptor {
            addr: rd64(mem, base),
            len: rd32(mem, base + 8),
            flags: rd16(mem, base + 12),
            next: rd16(mem, base + 14),
        }
    }

    /// Pop the next available descriptor chain, if any.
    pub fn pop_chain(&mut self, mem: &[u8]) -> Option<(u16, Vec<Descriptor>)> {
        let avail_idx = rd16(mem, self.avail_addr + 2);
        if avail_idx == self.last_avail_idx {
            return None;
        }
        let slot = self.last_avail_idx % self.size;
        let head = rd16(mem, self.avail_addr + 4 + slot as u64 * 2);
        self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
        let mut chain = Vec::new();
        let mut idx = head;
        loop {
            let d = self.descriptor(mem, idx);
            chain.push(d);
            if d.flags & VIRTQ_DESC_F_NEXT == 0 || chain.len() > self.size as usize {
                break;
            }
            idx = d.next;
        }
        Some((head, chain))
    }

    pub fn push_used(&self, mem: &mut [u8], head: u16, written: u32) {
        let used_idx = rd16(mem, self.used_addr + 2);
        let slot = used_idx % self.size;
        let elem = self.used_addr + 4 + slot as u64 * 8;
        wr32(mem, elem, head as u32);
        wr32(mem, elem + 4, written);
        wr16(mem, self.used_addr + 2, used_idx.wrapping_add(1));
    }
}

// ---------------------------------------------------------------------------
// virtio-blk
// ---------------------------------------------------------------------------

pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

pub struct VirtioBlk {
    backing: File,
    pub capacity_sectors: u64,
    pub queue: VirtQueue,
    pub requests: u64,
    pub slot: u8,
}

impl VirtioBlk {
    pub fn open(path: &std::path::Path, queue: VirtQueue) -> io::Result<VirtioBlk> {
        let backing = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let len = backing.metadata()?.len();
        Ok(VirtioBlk {
            backing,
            capacity_sectors: len / 512,
            queue,
            requests: 0,
            slot: 0,
        })
    }

    /// Process every pending request. Returns number handled.
    pub fn process(&mut self, mem: &mut [u8]) -> usize {
        let mut handled = 0;
        while let Some((head, chain)) = self.queue.pop_chain(mem) {
            let written = self.handle_one(mem, &chain);
            self.queue.push_used(mem, head, written);
            handled += 1;
            self.requests += 1;
        }
        handled
    }

    fn handle_one(&mut self, mem: &mut [u8], chain: &[Descriptor]) -> u32 {
        if chain.len() < 2 {
            return 0;
        }
        let header = chain[0];
        if header.len < 16 {
            return 0;
        }
        let ty = rd32(mem, header.addr);
        let sector = rd64(mem, header.addr + 8);
        let status_desc = *chain.last().unwrap();
        let data_descs = &chain[1..chain.len() - 1];
        let mut status = VIRTIO_BLK_S_OK;
        let mut written: u32 = 1; // status byte

        match ty {
            VIRTIO_BLK_T_IN => {
                let mut offset = sector * 512;
                for d in data_descs {
                    if self.backing.seek(SeekFrom::Start(offset)).is_err() {
                        status = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    let start = d.addr as usize;
                    let buf = &mut mem[start..start + d.len as usize];
                    match self.backing.read_exact(buf) {
                        Ok(()) => {
                            written += d.len;
                            offset += d.len as u64;
                        }
                        Err(_) => {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                    }
                }
            }
            VIRTIO_BLK_T_OUT => {
                let mut offset = sector * 512;
                for d in data_descs {
                    if self.backing.seek(SeekFrom::Start(offset)).is_err() {
                        status = VIRTIO_BLK_S_IOERR;
                        break;
                    }
                    let start = d.addr as usize;
                    let buf = mem[start..start + d.len as usize].to_vec();
                    match self.backing.write_all(&buf) {
                        Ok(()) => offset += d.len as u64,
                        Err(_) => {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                    }
                }
            }
            VIRTIO_BLK_T_FLUSH => {
                if self.backing.sync_data().is_err() {
                    status = VIRTIO_BLK_S_IOERR;
                }
            }
            VIRTIO_BLK_T_GET_ID => {
                if let Some(d) = data_descs.first() {
                    let id = b"android-rust-emu\0";
                    let n = (d.len as usize).min(id.len());
                    mem[d.addr as usize..d.addr as usize + n].copy_from_slice(&id[..n]);
                    written += n as u32;
                }
            }
            _ => status = VIRTIO_BLK_S_UNSUPP,
        }
        if status_desc.len >= 1 {
            mem[status_desc.addr as usize] = status;
        }
        let total_len: u32 = data_descs.iter().map(|d| d.len).sum();
        eprintln!(
            "[blk-req] slot={} type={} sector={} len={} status={}",
            self.slot, ty, sector, total_len, status
        );
        written
    }
}

// ---------------------------------------------------------------------------
// Minimal input: evdev-style events queued for a future virtio-input device
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub ty: u16,   // EV_KEY=1, EV_ABS=3, EV_SYN=0
    pub code: u16, // BTN_TOUCH=330, ABS_X=0, ABS_Y=1, ABS_MT_POSITION_X=53...
    pub value: i32,
}

#[derive(Debug, Default)]
pub struct InputQueue {
    events: std::collections::VecDeque<InputEvent>,
}

impl InputQueue {
    pub fn touch(&mut self, x: i32, y: i32, down: bool) {
        self.events.push_back(InputEvent { ty: 3, code: 53, value: x }); // ABS_MT_POSITION_X
        self.events.push_back(InputEvent { ty: 3, code: 54, value: y }); // ABS_MT_POSITION_Y
        self.events.push_back(InputEvent {
            ty: 1,
            code: 330, // BTN_TOUCH
            value: down as i32,
        });
        self.events.push_back(InputEvent { ty: 0, code: 0, value: 0 }); // SYN_REPORT
    }
    pub fn drain(&mut self) -> Vec<InputEvent> {
        self.events.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_desc(mem: &mut [u8], q: &VirtQueue, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let base = (q.desc_addr + idx as u64 * 16) as usize;
        mem[base..base + 8].copy_from_slice(&addr.to_le_bytes());
        mem[base + 8..base + 12].copy_from_slice(&len.to_le_bytes());
        mem[base + 12..base + 14].copy_from_slice(&flags.to_le_bytes());
        mem[base + 14..base + 16].copy_from_slice(&next.to_le_bytes());
    }

    #[test]
    fn virtio_blk_read_write_roundtrip() {
        let dir = std::env::temp_dir();
        let path = dir.join("android-rust-emu-blk-test.img");
        std::fs::write(&path, vec![0u8; 1024 * 1024]).unwrap();

        let mut mem = vec![0u8; 64 * 1024];
        let queue = VirtQueue::new(8, 0x1000);
        let mut blk = VirtioBlk::open(&path, queue).unwrap();
        assert_eq!(blk.capacity_sectors, 2048);

        // Request 1: write "ANDROID" at sector 2.
        let hdr = 0x4000u64;
        let data = 0x4100u64;
        let status = 0x4200u64;
        mem[hdr as usize..hdr as usize + 4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        mem[hdr as usize + 8..hdr as usize + 16].copy_from_slice(&2u64.to_le_bytes());
        mem[data as usize..data as usize + 7].copy_from_slice(b"ANDROID");
        put_desc(&mut mem, &queue, 0, hdr, 16, VIRTQ_DESC_F_NEXT, 1);
        put_desc(&mut mem, &queue, 1, data, 512, VIRTQ_DESC_F_NEXT, 2);
        put_desc(&mut mem, &queue, 2, status, 1, VIRTQ_DESC_F_WRITE, 0);
        // avail ring: idx=1, ring[0]=0
        wr16(&mut mem, queue.avail_addr + 2, 1);
        wr16(&mut mem, queue.avail_addr + 4, 0);
        assert_eq!(blk.process(&mut mem), 1);
        assert_eq!(mem[status as usize], VIRTIO_BLK_S_OK);

        // Request 2: read sector 2 back into a fresh buffer.
        let data2 = 0x4300u64;
        mem[hdr as usize..hdr as usize + 4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        put_desc(&mut mem, &queue, 1, data2, 512, VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE, 2);
        wr16(&mut mem, queue.avail_addr + 2, 2);
        wr16(&mut mem, queue.avail_addr + 4 + 2, 0);
        assert_eq!(blk.process(&mut mem), 1);
        assert_eq!(&mem[data2 as usize..data2 as usize + 7], b"ANDROID");
        assert_eq!(mem[status as usize], VIRTIO_BLK_S_OK);
        // used ring advanced twice
        assert_eq!(rd16(&mem, queue.used_addr + 2), 2);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn input_touch_events() {
        let mut q = InputQueue::default();
        q.touch(540, 1200, true);
        let ev = q.drain();
        assert_eq!(ev.len(), 4);
        assert_eq!(ev[0].value, 540);
        assert_eq!(ev[2].code, 330);
        assert_eq!(ev[3].ty, 0);
    }
}

// ---------------------------------------------------------------------------
// virtio-net (legacy): queue 0 = RX, queue 1 = TX. Each buffer starts with
// a 10-byte virtio_net_hdr. Backend is loopback for now (TX packets are
// delivered back into RX buffers); a TAP/user-net backend plugs in at
// `process_tx`/`inject_rx` later. Clash of Clans needs real networking,
// so this is transport preparation, not yet internet access.
// ---------------------------------------------------------------------------

pub const VIRTIO_NET_HDR_LEN: usize = 10;

pub struct VirtioNet {
    pub mac: [u8; 6],
    pub backend: Option<Box<crate::usernet::UserNet>>,
    pub rx_queue: VirtQueue,
    pub tx_queue: VirtQueue,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub dropped: u64,
}

impl VirtioNet {
    pub fn new() -> VirtioNet {
        VirtioNet {
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56], // locally administered
            backend: None,
            rx_queue: VirtQueue::new(128, 0),
            tx_queue: VirtQueue::new(128, 0),
            tx_packets: 0,
            rx_packets: 0,
            dropped: 0,
        }
    }

    /// Drain TX queue, returning Ethernet frames (header stripped).
    pub fn process_tx(&mut self, mem: &mut [u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while let Some((head, chain)) = self.tx_queue.pop_chain(mem) {
            let mut frame = Vec::new();
            for d in &chain {
                let start = d.addr as usize;
                frame.extend_from_slice(&mem[start..start + d.len as usize]);
            }
            if frame.len() > VIRTIO_NET_HDR_LEN {
                frames.push(frame[VIRTIO_NET_HDR_LEN..].to_vec());
                self.tx_packets += 1;
            }
            self.tx_queue.push_used(mem, head, 0);
        }
        frames
    }

    /// Deliver one Ethernet frame into a posted RX buffer. False if the
    /// guest has not posted any RX buffer (packet dropped, counted).
    pub fn inject_rx(&mut self, mem: &mut [u8], frame: &[u8]) -> bool {
        let Some((head, chain)) = self.rx_queue.pop_chain(mem) else {
            self.dropped += 1;
            return false;
        };
        let total = VIRTIO_NET_HDR_LEN + frame.len();
        let mut written = 0usize;
        let mut src: Vec<u8> = vec![0u8; VIRTIO_NET_HDR_LEN];
        src.extend_from_slice(frame);
        for d in &chain {
            if written >= total {
                break;
            }
            let n = (d.len as usize).min(total - written);
            let start = d.addr as usize;
            mem[start..start + n].copy_from_slice(&src[written..written + n]);
            written += n;
        }
        self.rx_queue.push_used(mem, head, written as u32);
        self.rx_packets += 1;
        true
    }

    /// Process TX frames through the backend: user-net NAT when enabled,
    /// otherwise loopback (TX frames come straight back as RX).
    pub fn process_backend(&mut self, mem: &mut [u8]) -> usize {
        let frames = self.process_tx(mem);
        let mut delivered = 0;
        for f in &frames {
            let replies = match &mut self.backend {
                Some(backend) => backend.handle_frame(f),
                None => vec![f.clone()],
            };
            for reply in &replies {
                if self.inject_rx(mem, reply) {
                    delivered += 1;
                }
            }
        }
        delivered
    }

    pub fn enable_user_net(&mut self) {
        self.backend = Some(Box::new(crate::usernet::UserNet::new(self.mac)));
    }
}

impl Default for VirtioNet {
    fn default() -> Self {
        Self::new()
    }
}
