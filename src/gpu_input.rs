//! Modern virtio-pci transport (virtio 1.x capabilities over MMIO BAR)
//! plus virtio-gpu 2D scanout and virtio-input device models.
//!
//! This is a device model, not a GPU: virtio-gpu here does 2D resources
//! and scanout into a host framebuffer. It does NOT provide OpenGL ES /
//! Vulkan acceleration (that is gfxstream/virgl territory in the Google
//! emulator image) — Clash of Clans will need that path later.

use crate::virtio::{InputEvent, VirtQueue};
use std::collections::{HashMap, VecDeque};

pub const GPU_IRQ: u32 = 12;
pub const INPUT_IRQ: u32 = 5;

const BAR_SIZE: u32 = 0x1_0000; // 64 KiB MMIO
const COMMON_OFF: u32 = 0x0000;
const NOTIFY_OFF: u32 = 0x1000;
const ISR_OFF: u32 = 0x2000;
const DEVICE_CFG_OFF: u32 = 0x3000;
const NOTIFY_MULTIPLIER: u32 = 4;

const VIRTIO_F_VERSION_1: u64 = 1 << 32;

#[derive(Default, Clone)]
struct QueueState {
    size: u16,
    enable: bool,
    desc: u64,
    avail: u64,
    used: u64,
    queue: Option<VirtQueue>,
}

impl QueueState {
    fn sync(&mut self) {
        if self.enable && self.desc != 0 {
            let mut q = VirtQueue::new(self.size.max(1), self.desc);
            q.avail_addr = self.avail;
            q.used_addr = self.used;
            // Preserve progress if the queue already existed.
            if let Some(old) = &self.queue {
                q.last_avail_idx = old.last_avail_idx;
            }
            self.queue = Some(q);
        }
    }
}

// ---------------------------------------------------------------------------
// virtio-gpu 2D
// ---------------------------------------------------------------------------

const GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
const GPU_CMD_SET_SCANOUT: u32 = 0x0103;
const GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
const GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const GPU_RESP_OK_NODATA: u32 = 0x1100;
const GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
// 3D / capset commands (virtio-gpu)
const GPU_CMD_CTX_CREATE: u32 = 0x0200;
const GPU_CMD_CTX_DESTROY: u32 = 0x0201;
const GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const GPU_CMD_SUBMIT_3D: u32 = 0x0207;
const GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
const GPU_CMD_GET_CAPSET: u32 = 0x0109;
const GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
const GPU_RESP_OK_CAPSET: u32 = 0x1103;
const GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x010A;
const GPU_CMD_SET_SCANOUT_BLOB: u32 = 0x010B;
const GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
const GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;
const GPU_RESP_OK_MAP_INFO: u32 = 0x1104;

/// Host renderer interface: where a real gfxstream/virglrenderer backend
/// plugs in. The stub below records submissions; a real backend would
/// execute them on host OpenGL ES/Vulkan and fill capset features.
pub trait GpuRenderer {
    fn name(&self) -> &'static str;
    fn submit_3d(&mut self, ctx_id: u32, data: &[u8]) -> Result<(), String>;
    fn create_blob(&mut self, resource_id: u32, size: u64) -> Result<(), String>;
}

pub struct StubRenderer {
    pub submissions: u64,
    pub blobs: u64,
}

impl GpuRenderer for StubRenderer {
    fn name(&self) -> &'static str {
        "stub (no host GL/Vulkan renderer)"
    }
    fn submit_3d(&mut self, _ctx_id: u32, _data: &[u8]) -> Result<(), String> {
        self.submissions += 1;
        Ok(())
    }
    fn create_blob(&mut self, _resource_id: u32, _size: u64) -> Result<(), String> {
        self.blobs += 1;
        Ok(())
    }
}
/// VIRTIO_GPU_CAPSET_GFXSTREAM_VULKAN
pub const CAPSET_GFXSTREAM_VULKAN: u32 = 3;
const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;

#[derive(Clone)]
struct GpuResource {
    width: u32,
    height: u32,
    format: u32,
    backing_addr: u64,
    backing_len: u32,
}

pub struct GpuState {
    pub width: u32,
    pub height: u32,
    resources: HashMap<u32, GpuResource>,
    pub scanout_resource: Option<u32>,
    pub framebuffer: Vec<u32>,
    pub flush_count: u64,
    pub capset_3d: bool,
    pub contexts: std::collections::HashSet<u32>,
    pub submit_3d_count: u64,
    pub submit_3d_bytes: u64,
    pub blobs: HashMap<u32, u64>,
    pub renderer: StubRenderer,
}

impl GpuState {
    fn new(width: u32, height: u32) -> GpuState {
        GpuState {
            width,
            height,
            resources: HashMap::new(),
            scanout_resource: None,
            framebuffer: vec![0; (width * height) as usize],
            flush_count: 0,
            capset_3d: false,
            contexts: std::collections::HashSet::new(),
            submit_3d_count: 0,
            submit_3d_bytes: 0,
            blobs: HashMap::new(),
            renderer: StubRenderer {
                submissions: 0,
                blobs: 0,
            },
        }
    }

    pub fn framebuffer_checksum(&self) -> u64 {
        self.framebuffer
            .iter()
            .fold(0u64, |a, &p| a.wrapping_add(p as u64))
    }
}

// ---------------------------------------------------------------------------
// virtio-input
// ---------------------------------------------------------------------------

pub struct InputState {
    pub name: String,
    select: u8,
    subsel: u8,
    pending: VecDeque<InputEvent>,
    pub delivered: u64,
}

impl InputState {
    fn new() -> InputState {
        InputState {
            name: "android-rust-emu touch".to_string(),
            select: 0,
            subsel: 0,
            pending: VecDeque::new(),
            delivered: 0,
        }
    }

    fn config_data(&self) -> Vec<u8> {
        match (self.select, self.subsel) {
            (0x01, _) => self.name.as_bytes().to_vec(), // ID_NAME
            (0x02, _) => b"ARE-0001".to_vec(),          // ID_SERIAL
            (0x03, _) => {
                // ID_DEVIDS: bustype, vendor, product, version (u16 each)
                let mut v = Vec::new();
                for x in [0x06u16, 0x1AF4, 0x0012, 0x0001] {
                    v.extend_from_slice(&x.to_le_bytes());
                }
                v
            }
            (0x10, _) => vec![0b10], // PROP_BITS: INPUT_PROP_DIRECT
            (0x11, ty) => {
                // EV_BITS per event type
                match ty {
                    0 => vec![0x01],       // EV_SYN
                    1 => vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x04], // BTN_TOUCH=330
                    3 => {
                        // EV_ABS: ABS_X/Y + ABS_MT_POSITION_X/Y (53/54), tracking id 57
                        let mut v = vec![0u8; 8];
                        v[0] = 0x03;
                        v[6] = (1 << (53 - 48)) | (1 << (54 - 48));
                        v[7] = 1 << (57 - 56);
                        v
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }
}

pub enum ModernKind {
    Gpu(GpuState),
    Input(InputState),
    Vsock(VsockState),
}

/// virtio-vsock: config guest_cid, queues RX/TX/event. Packet header
/// parsing only for now (host CID 2 services not implemented).
pub struct VsockState {
    pub guest_cid: u64,
    pub packets: u64,
    pub bytes: u64,
}

/// One modern virtio-pci device (GPU or input).
pub struct ModernDevice {
    pub device_id: u16,
    pub subsystem_id: u16,
    pub class_code: u32,
    pub irq: u32,
    bar: u32,
    bar_sizing: bool,
    command: u16,
    device_features: u64,
    driver_features: u64,
    device_feature_select: u32,
    driver_feature_select: u32,
    status: u8,
    isr: u8,
    queue_select: u16,
    queues: Vec<QueueState>,
    pub kind: ModernKind,
}

impl ModernDevice {
    pub fn new_gpu(width: u32, height: u32) -> ModernDevice {
        ModernDevice {
            device_id: 0x1050, // transitional virtio-gpu
            subsystem_id: 16,
            class_code: 0x0300_00, // VGA compatible controller
            irq: GPU_IRQ,
            bar: 0xE100_0000,
            bar_sizing: false,
            command: 0x2,
            device_features: VIRTIO_F_VERSION_1,
            driver_features: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            status: 0,
            isr: 0,
            queue_select: 0,
            queues: vec![QueueState::default(), QueueState::default()],
            kind: ModernKind::Gpu(GpuState::new(width, height)),
        }
    }

    pub fn new_input() -> ModernDevice {
        ModernDevice {
            device_id: 0x1052, // transitional virtio-input
            subsystem_id: 18,
            class_code: 0x0900_00, // input device
            irq: INPUT_IRQ,
            bar: 0xE101_0000,
            bar_sizing: false,
            command: 0x2,
            device_features: VIRTIO_F_VERSION_1,
            driver_features: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            status: 0,
            isr: 0,
            queue_select: 0,
            queues: vec![QueueState::default(), QueueState::default()],
            kind: ModernKind::Input(InputState::new()),
        }
    }

    /// Advertise the gfxstream capset plumbing. NOTE: no host GL/Vulkan
    /// renderer is attached yet, so SUBMIT_3D is parsed and fenced but
    /// not executed on a GPU.
    pub fn enable_capset_3d(&mut self) {
        self.device_features |= VIRTIO_GPU_F_VIRGL;
        if let ModernKind::Gpu(gpu) = &mut self.kind {
            gpu.capset_3d = true;
        }
    }

    pub fn new_vsock() -> ModernDevice {
        ModernDevice {
            device_id: 0x1053, // transitional virtio-vsock
            subsystem_id: 19,
            class_code: 0xFF00_00,
            irq: crate::pci::VSOCK_IRQ,
            bar: 0xE102_0000,
            bar_sizing: false,
            command: 0x2,
            device_features: VIRTIO_F_VERSION_1,
            driver_features: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            status: 0,
            isr: 0,
            queue_select: 0,
            queues: vec![
                QueueState::default(),
                QueueState::default(),
                QueueState::default(),
            ],
            kind: ModernKind::Vsock(VsockState {
                guest_cid: 3,
                packets: 0,
                bytes: 0,
            }),
        }
    }

    pub fn isr_pending(&self) -> bool {
        self.isr != 0
    }

    pub fn mmio_base(&self) -> Option<u32> {
        if self.command & 0x2 != 0 && self.bar != 0 {
            Some(self.bar & !(BAR_SIZE - 1))
        } else {
            None
        }
    }

    pub fn handles_mmio(&self, addr: u64) -> bool {
        self.mmio_base()
            .map(|base| addr >= base as u64 && addr < base as u64 + BAR_SIZE as u64)
            .unwrap_or(false)
    }

    // PCI config space, including virtio capabilities at 0x40..
    pub fn config_read(&self, offset: u8) -> u32 {
        match offset {
            0x00 => ((self.device_id as u32) << 16) | 0x1AF4,
            0x04 => 0x0010_0000 | self.command as u32, // status: capabilities
            0x08 => self.class_code,
            0x10 => {
                if self.bar_sizing {
                    !(BAR_SIZE - 1)
                } else {
                    self.bar
                }
            }
            0x2C => ((self.subsystem_id as u32) << 16) | 0x1AF4,
            0x34 => 0x40, // capabilities pointer
            0x3C => (1 << 8) | self.irq,
            0x40..=0x7F => self.capability_read(offset),
            _ => 0,
        }
    }

    fn capability_read(&self, offset: u8) -> u32 {
        // Four vendor-specific capabilities, each:
        //   id=9, next, len, cfg_type, bar, padding[3], offset u32, length u32
        // notify cap has an extra notify_off_multiplier u32.
        let caps: [(u8, u8, u8, u32, u32); 4] = [
            // (start, next, cfg_type, bar offset, length)
            (0x40, 0x50, 1, COMMON_OFF, 0x1000),       // common
            (0x50, 0x64, 2, NOTIFY_OFF, 0x1000),       // notify
            (0x64, 0x74, 3, ISR_OFF, 0x1000),          // ISR
            (0x74, 0x00, 4, DEVICE_CFG_OFF, 0x1000),   // device
        ];
        for (start, next, cfg_type, bar_off, len) in caps {
            let cap_len: u8 = if cfg_type == 2 { 20 } else { 16 };
            if offset >= start && offset < start + cap_len {
                let rel = offset - start;
                let mut bytes = [0u8; 20];
                bytes[0] = 9; // vendor-specific
                bytes[1] = next;
                bytes[2] = cap_len;
                bytes[3] = cfg_type;
                bytes[4] = 0; // BAR 0
                bytes[8..12].copy_from_slice(&bar_off.to_le_bytes());
                bytes[12..16].copy_from_slice(&len.to_le_bytes());
                if cfg_type == 2 {
                    bytes[16..20].copy_from_slice(&NOTIFY_MULTIPLIER.to_le_bytes());
                }
                let mut v = [0u8; 4];
                v.copy_from_slice(&bytes[rel as usize..rel as usize + 4]);
                return u32::from_le_bytes(v);
            }
        }
        0
    }

    pub fn config_write(&mut self, offset: u8, value: u32) {
        match offset {
            0x04 => self.command = (value & 0xFFFF) as u16,
            0x10 => {
                if value == 0xFFFF_FFFF {
                    self.bar_sizing = true;
                } else {
                    self.bar_sizing = false;
                    self.bar = value & !(BAR_SIZE - 1);
                }
            }
            _ => {}
        }
    }

    fn queue_mut(&mut self) -> &mut QueueState {
        let idx = (self.queue_select as usize).min(self.queues.len() - 1);
        &mut self.queues[idx]
    }

    pub fn mmio_read(&mut self, offset: u32, size: usize) -> u32 {
        let v: u32 = if offset < NOTIFY_OFF {
            // common configuration
            match offset {
                0x00 => {
                    if self.device_feature_select == 0 {
                        self.device_features as u32
                    } else {
                        (self.device_features >> 32) as u32
                    }
                }
                0x08 => {
                    if self.driver_feature_select == 0 {
                        self.driver_features as u32
                    } else {
                        (self.driver_features >> 32) as u32
                    }
                }
                0x10 => 0xFFFF, // msix_config: none
                0x12 => self.queues.len() as u32,
                0x14 => self.status as u32,
                0x15 => 0, // config_generation
                0x16 => self.queue_select as u32,
                0x18 => 128, // queue_size max
                0x1A => 0xFFFF,
                0x1C => self.queue_mut().enable as u32,
                0x1E => self.queue_select as u32, // queue_notify_off
                0x20 => self.queue_mut().desc as u32,
                0x24 => (self.queue_mut().desc >> 32) as u32,
                0x28 => self.queue_mut().avail as u32,
                0x2C => (self.queue_mut().avail >> 32) as u32,
                0x30 => self.queue_mut().used as u32,
                0x34 => (self.queue_mut().used >> 32) as u32,
                _ => 0,
            }
        } else if offset < ISR_OFF {
            0
        } else if offset < DEVICE_CFG_OFF {
            let isr = self.isr;
            self.isr = 0;
            isr as u32
        } else {
            self.device_cfg_read(offset - DEVICE_CFG_OFF)
        };
        match size {
            1 => v & 0xFF,
            2 => v & 0xFFFF,
            _ => v,
        }
    }

    fn device_cfg_read(&mut self, offset: u32) -> u32 {
        match &self.kind {
            ModernKind::Gpu(gpu) => match offset {
                0x00 => 0, // events_read
                0x08 => 1, // num_scanouts
                0x0C => gpu.capset_3d as u32, // num_capsets
                _ => 0,
            },
            ModernKind::Vsock(vsock) => match offset {
                0x00 => vsock.guest_cid as u32,
                0x04 => (vsock.guest_cid >> 32) as u32,
                _ => 0,
            },
            ModernKind::Input(input) => {
                let data = input.config_data();
                let mut bytes = [0u8; 136];
                bytes[0] = input.select;
                bytes[1] = input.subsel;
                bytes[2] = data.len().min(128) as u8;
                bytes[8..8 + data.len().min(128)]
                    .copy_from_slice(&data[..data.len().min(128)]);
                if (offset as usize) + 4 <= bytes.len() {
                    u32::from_le_bytes(
                        bytes[offset as usize..offset as usize + 4]
                            .try_into()
                            .unwrap(),
                    )
                } else {
                    0
                }
            }
        }
    }

    /// Returns true if an IRQ should be raised.
    pub fn mmio_write(&mut self, offset: u32, value: u32, mem: &mut [u8]) -> bool {
        if offset < NOTIFY_OFF {
            match offset {
                0x04 => self.device_feature_select = value,
                0x0C => self.driver_feature_select = value,
                0x08 => {
                    if self.driver_feature_select == 0 {
                        self.driver_features =
                            (self.driver_features & !0xFFFF_FFFF) | value as u64;
                    } else {
                        self.driver_features =
                            (self.driver_features & 0xFFFF_FFFF) | ((value as u64) << 32);
                    }
                    self.driver_features &= self.device_features;
                }
                0x14 => {
                    self.status = value as u8;
                    if self.status == 0 {
                        self.driver_features = 0;
                        self.isr = 0;
                        for q in &mut self.queues {
                            *q = QueueState::default();
                        }
                    }
                }
                0x16 => self.queue_select = value as u16,
                0x18 => self.queue_mut().size = value as u16,
                0x1C => {
                    self.queue_mut().enable = value != 0;
                    self.queue_mut().sync();
                }
                0x20 => {
                    let q = self.queue_mut();
                    q.desc = (q.desc & !0xFFFF_FFFF) | value as u64;
                }
                0x24 => {
                    let q = self.queue_mut();
                    q.desc = (q.desc & 0xFFFF_FFFF) | ((value as u64) << 32);
                }
                0x28 => {
                    let q = self.queue_mut();
                    q.avail = (q.avail & !0xFFFF_FFFF) | value as u64;
                }
                0x2C => {
                    let q = self.queue_mut();
                    q.avail = (q.avail & 0xFFFF_FFFF) | ((value as u64) << 32);
                }
                0x30 => {
                    let q = self.queue_mut();
                    q.used = (q.used & !0xFFFF_FFFF) | value as u64;
                }
                0x34 => {
                    let q = self.queue_mut();
                    q.used = (q.used & 0xFFFF_FFFF) | ((value as u64) << 32);
                }
                _ => {}
            }
            false
        } else if offset < ISR_OFF {
            // notify: offset encodes queue index * multiplier
            let queue_idx = ((offset - NOTIFY_OFF) / NOTIFY_MULTIPLIER) as usize;
            self.process_queue(queue_idx, mem)
        } else if offset >= DEVICE_CFG_OFF {
            if let ModernKind::Input(input) = &mut self.kind {
                match offset - DEVICE_CFG_OFF {
                    0 => input.select = value as u8,
                    1 => input.subsel = value as u8,
                    _ => {}
                }
            }
            false
        } else {
            false
        }
    }

    fn process_queue(&mut self, queue_idx: usize, mem: &mut [u8]) -> bool {
        if queue_idx >= self.queues.len() {
            return false;
        }
        self.queues[queue_idx].sync();
        let Some(mut queue) = self.queues[queue_idx].queue.take() else {
            return false;
        };
        let mut handled = false;
        match &mut self.kind {
            ModernKind::Gpu(gpu) => {
                if queue_idx == 0 {
                    while let Some((head, chain)) = queue.pop_chain(mem) {
                        let written = gpu_handle(gpu, mem, &chain);
                        queue.push_used(mem, head, written);
                        handled = true;
                    }
                }
            }
            ModernKind::Vsock(vsock) => {
                if queue_idx == 1 {
                    while let Some((head, chain)) = queue.pop_chain(mem) {
                        let total: u32 = chain.iter().map(|d| d.len).sum();
                        vsock.packets += 1;
                        vsock.bytes += total as u64;
                        queue.push_used(mem, head, 0);
                        handled = true;
                    }
                }
            }
            ModernKind::Input(input) => {
                if queue_idx == 0 {
                    // Fill posted event buffers from pending events.
                    while !input.pending.is_empty() {
                        let Some((head, chain)) = queue.pop_chain(mem) else {
                            break;
                        };
                        let ev = input.pending.pop_front().unwrap();
                        let mut written = 0u32;
                        for d in &chain {
                            if d.len >= 8 {
                                let a = d.addr as usize;
                                mem[a..a + 2].copy_from_slice(&ev.ty.to_le_bytes());
                                mem[a + 2..a + 4].copy_from_slice(&ev.code.to_le_bytes());
                                mem[a + 4..a + 8]
                                    .copy_from_slice(&(ev.value as u32).to_le_bytes());
                                written = 8;
                                break;
                            }
                        }
                        queue.push_used(mem, head, written);
                        input.delivered += 1;
                        handled = true;
                    }
                }
            }
        }
        self.queues[queue_idx].queue = Some(queue);
        if handled {
            self.isr |= 0x1;
        }
        handled
    }

    /// Queue input events (touch/mouse/key) for the guest; returns true
    /// if they were delivered into posted buffers immediately.
    pub fn inject_input(&mut self, events: &[InputEvent], mem: &mut [u8]) -> bool {
        if let ModernKind::Input(input) = &mut self.kind {
            input.pending.extend(events.iter().copied());
        }
        self.process_queue(0, mem)
    }
}

fn rd32(mem: &[u8], addr: u64) -> u32 {
    let a = addr as usize;
    u32::from_le_bytes(mem[a..a + 4].try_into().unwrap())
}

fn gpu_handle(
    gpu: &mut GpuState,
    mem: &mut [u8],
    chain: &[crate::virtio::Descriptor],
) -> u32 {
    if chain.len() < 2 {
        return 0;
    }
    let req = chain[0];
    let resp = *chain.last().unwrap();
    if req.len < 24 || resp.len < 24 {
        return 0;
    }
    let cmd = rd32(mem, req.addr);
    let mut resp_type = GPU_RESP_OK_NODATA;
    let mut resp_len = 24u32;

    match cmd {
        GPU_CMD_GET_DISPLAY_INFO => {
            resp_type = GPU_RESP_OK_DISPLAY_INFO;
            // One enabled scanout at the configured resolution.
            let a = resp.addr as usize + 24;
            if resp.len >= 24 + 24 {
                mem[a + 8..a + 12].copy_from_slice(&gpu.width.to_le_bytes());
                mem[a + 12..a + 16].copy_from_slice(&gpu.height.to_le_bytes());
                mem[a + 16..a + 20].copy_from_slice(&1u32.to_le_bytes());
                resp_len = 24 + 16 * 24;
            }
        }
        GPU_CMD_RESOURCE_CREATE_2D if req.len >= 40 => {
            let id = rd32(mem, req.addr + 24);
            gpu.resources.insert(
                id,
                GpuResource {
                    format: rd32(mem, req.addr + 28),
                    width: rd32(mem, req.addr + 32),
                    height: rd32(mem, req.addr + 36),
                    backing_addr: 0,
                    backing_len: 0,
                },
            );
        }
        GPU_CMD_RESOURCE_ATTACH_BACKING if req.len >= 40 => {
            let id = rd32(mem, req.addr + 24);
            let nr = rd32(mem, req.addr + 28);
            if nr >= 1 {
                if let Some(r) = gpu.resources.get_mut(&id) {
                    r.backing_addr = u64::from_le_bytes(
                        mem[req.addr as usize + 32..req.addr as usize + 40]
                            .try_into()
                            .unwrap(),
                    );
                    r.backing_len = rd32(mem, req.addr + 40);
                }
            }
        }
        GPU_CMD_SET_SCANOUT if req.len >= 48 => {
            let resource_id = rd32(mem, req.addr + 44);
            gpu.scanout_resource = if resource_id == 0 {
                None
            } else {
                Some(resource_id)
            };
        }
        GPU_CMD_TRANSFER_TO_HOST_2D if req.len >= 56 => {
            let resource_id = rd32(mem, req.addr + 48);
            if let Some(r) = gpu.resources.get(&resource_id).cloned() {
                let pixels = (r.width * r.height) as usize;
                let src = r.backing_addr as usize;
                if src + pixels * 4 <= mem.len() && pixels <= gpu.framebuffer.len() {
                    for i in 0..pixels {
                        gpu.framebuffer[i] = u32::from_le_bytes(
                            mem[src + i * 4..src + i * 4 + 4].try_into().unwrap(),
                        );
                    }
                }
            }
        }
        GPU_CMD_RESOURCE_FLUSH => {
            gpu.flush_count += 1;
        }
        GPU_CMD_RESOURCE_UNREF if req.len >= 28 => {
            let id = rd32(mem, req.addr + 24);
            gpu.resources.remove(&id);
        }
        GPU_CMD_RESOURCE_DETACH_BACKING => {}
        GPU_CMD_GET_CAPSET_INFO if gpu.capset_3d && req.len >= 28 => {
            let index = rd32(mem, req.addr + 24);
            if index == 0 {
                resp_type = GPU_RESP_OK_CAPSET_INFO;
                let a = resp.addr as usize + 24;
                if resp.len >= 40 {
                    mem[a..a + 4].copy_from_slice(&CAPSET_GFXSTREAM_VULKAN.to_le_bytes());
                    mem[a + 4..a + 8].copy_from_slice(&1u32.to_le_bytes()); // max version
                    mem[a + 8..a + 12].copy_from_slice(&256u32.to_le_bytes()); // max size
                    resp_len = 40;
                }
            } else {
                resp_type = GPU_RESP_ERR_UNSPEC;
            }
        }
        GPU_CMD_GET_CAPSET if gpu.capset_3d && req.len >= 32 => {
            let capset_id = rd32(mem, req.addr + 24);
            if capset_id == CAPSET_GFXSTREAM_VULKAN {
                resp_type = GPU_RESP_OK_CAPSET;
                // Minimal gfxstream-vulkan capset blob: wire format
                // version + Vulkan version fields, rest zero. A real
                // renderer must fill physical-device features/limits.
                let a = resp.addr as usize + 24;
                if resp.len >= 24 + 16 {
                    mem[a..a + 4].copy_from_slice(&1u32.to_le_bytes());
                    mem[a + 4..a + 8].copy_from_slice(&0x0040_3000u32.to_le_bytes()); // Vulkan 1.3
                    resp_len = 24 + 256;
                }
            } else {
                resp_type = GPU_RESP_ERR_UNSPEC;
            }
        }
        GPU_CMD_CTX_CREATE if gpu.capset_3d => {
            let ctx_id = rd32(mem, req.addr + 16);
            gpu.contexts.insert(ctx_id);
        }
        GPU_CMD_CTX_DESTROY if gpu.capset_3d => {
            let ctx_id = rd32(mem, req.addr + 16);
            gpu.contexts.remove(&ctx_id);
        }
        GPU_CMD_CTX_ATTACH_RESOURCE | GPU_CMD_CTX_DETACH_RESOURCE if gpu.capset_3d => {}
        GPU_CMD_RESOURCE_CREATE_3D if gpu.capset_3d && req.len >= 60 => {
            let id = rd32(mem, req.addr + 24);
            gpu.resources.insert(
                id,
                GpuResource {
                    format: rd32(mem, req.addr + 32),
                    width: rd32(mem, req.addr + 40),
                    height: rd32(mem, req.addr + 44),
                    backing_addr: 0,
                    backing_len: 0,
                },
            );
        }
        GPU_CMD_TRANSFER_TO_HOST_3D | GPU_CMD_TRANSFER_FROM_HOST_3D if gpu.capset_3d => {}
        GPU_CMD_SUBMIT_3D if gpu.capset_3d && req.len >= 32 => {
            let size = rd32(mem, req.addr + 24) as u64;
            let ctx_id = rd32(mem, req.addr + 16);
            let data_start = req.addr as usize + 32;
            let data_end = (data_start + size as usize).min(mem.len());
            let data: Vec<u8> = mem[data_start..data_end].to_vec();
            if gpu.renderer.submit_3d(ctx_id, &data).is_err() {
                resp_type = GPU_RESP_ERR_UNSPEC;
            }
            gpu.submit_3d_count += 1;
            gpu.submit_3d_bytes += size;
            // Stub renderer: parsed and fenced, not executed on a GPU.
        }
        GPU_CMD_RESOURCE_CREATE_BLOB if gpu.capset_3d && req.len >= 56 => {
            let id = rd32(mem, req.addr + 24);
            let size = u64::from_le_bytes(
                mem[req.addr as usize + 48..req.addr as usize + 56]
                    .try_into()
                    .unwrap(),
            );
            if gpu.renderer.create_blob(id, size).is_ok() {
                gpu.blobs.insert(id, size);
            } else {
                resp_type = GPU_RESP_ERR_UNSPEC;
            }
        }
        GPU_CMD_SET_SCANOUT_BLOB if gpu.capset_3d && req.len >= 64 => {
            let resource_id = rd32(mem, req.addr + 56);
            gpu.scanout_resource = if resource_id == 0 {
                None
            } else {
                Some(resource_id)
            };
        }
        GPU_CMD_RESOURCE_MAP_BLOB if gpu.capset_3d && req.len >= 32 => {
            resp_type = GPU_RESP_OK_MAP_INFO;
            resp_len = 28; // hdr + map_info u32 (cached)
        }
        GPU_CMD_RESOURCE_UNMAP_BLOB if gpu.capset_3d => {}
        _ => resp_type = GPU_RESP_ERR_UNSPEC,
    }

    let a = resp.addr as usize;
    mem[a..a + 4].copy_from_slice(&resp_type.to_le_bytes());
    resp_len.min(resp.len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_device(dev: &mut ModernDevice, mem: &mut [u8], bar: u32) {
        // BAR sizing + assign + memory enable, like a kernel driver.
        dev.config_write(0x10, 0xFFFF_FFFF);
        assert_eq!(dev.config_read(0x10), !(BAR_SIZE - 1));
        dev.config_write(0x10, bar);
        dev.config_write(0x04, 0x2);
        assert_eq!(dev.mmio_base(), Some(bar));
        // Capabilities walk: 0x34 -> 0x40 common, then notify/isr/device.
        assert_eq!(dev.config_read(0x34) & 0xFF, 0x40);
        let cap0 = dev.config_read(0x40);
        assert_eq!(cap0 & 0xFF, 9);
        assert_eq!((cap0 >> 8) & 0xFF, 0x50);
        assert_eq!((cap0 >> 24) & 0xFF, 1); // cfg_type common
        // Feature negotiation: VERSION_1.
        dev.mmio_write(0x04, 1, mem); // device_feature_select = 1
        assert_eq!(dev.mmio_read(0x00, 4), 1); // bit 32
        dev.mmio_write(0x0C, 1, mem);
        dev.mmio_write(0x08, 1, mem);
        dev.mmio_write(0x14, 1 | 2 | 8, mem); // ACK|DRIVER|FEATURES_OK
    }

    fn setup_queue(dev: &mut ModernDevice, mem: &mut [u8], idx: u16, addr: u64) {
        dev.mmio_write(0x16, idx as u32, mem);
        assert_eq!(dev.mmio_read(0x18, 2), 128);
        dev.mmio_write(0x18, 128, mem);
        let q = VirtQueue::new(128, addr);
        dev.mmio_write(0x20, addr as u32, mem);
        dev.mmio_write(0x24, (addr >> 32) as u32, mem);
        dev.mmio_write(0x28, q.avail_addr as u32, mem);
        dev.mmio_write(0x2C, (q.avail_addr >> 32) as u32, mem);
        dev.mmio_write(0x30, q.used_addr as u32, mem);
        dev.mmio_write(0x34, (q.used_addr >> 32) as u32, mem);
        dev.mmio_write(0x1C, 1, mem); // queue_enable
    }

    fn put_desc(mem: &mut [u8], q: &VirtQueue, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let b = (q.desc_addr + idx as u64 * 16) as usize;
        mem[b..b + 8].copy_from_slice(&addr.to_le_bytes());
        mem[b + 8..b + 12].copy_from_slice(&len.to_le_bytes());
        mem[b + 12..b + 14].copy_from_slice(&flags.to_le_bytes());
        mem[b + 14..b + 16].copy_from_slice(&next.to_le_bytes());
    }

    #[test]
    fn gpu_driver_sequence_scanout() {
        let mut mem = vec![0u8; 4 * 1024 * 1024];
        let mut dev = ModernDevice::new_gpu(1080, 2400);
        assert_eq!(dev.config_read(0x00), 0x1050_1AF4);
        setup_device(&mut dev, &mut mem, 0xFEB0_0000);
        setup_queue(&mut dev, &mut mem, 0, 0x1_0000);
        dev.mmio_write(0x14, 1 | 2 | 8 | 4, &mut mem); // + DRIVER_OK
        assert_eq!(dev.mmio_read(DEVICE_CFG_OFF + 0x08, 4), 1); // num_scanouts

        let q = VirtQueue::new(128, 0x1_0000);
        let mut avail = 0u16;
        let mut run_cmd = |dev: &mut ModernDevice, mem: &mut [u8], req: &[u8], resp_len: u32| -> Vec<u8> {
            let req_addr = 0x2_0000u64;
            let resp_addr = 0x2_1000u64;
            mem[req_addr as usize..req_addr as usize + req.len()].copy_from_slice(req);
            put_desc(mem, &q, 0, req_addr, req.len() as u32, 1, 1);
            put_desc(mem, &q, 1, resp_addr, resp_len, 2, 0);
            avail += 1;
            mem[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
                .copy_from_slice(&avail.to_le_bytes());
            mem[q.avail_addr as usize + 4 + (avail as usize - 1) * 2
                ..q.avail_addr as usize + 6 + (avail as usize - 1) * 2]
                .copy_from_slice(&0u16.to_le_bytes());
            assert!(dev.mmio_write(NOTIFY_OFF, 0, mem));
            assert_eq!(dev.mmio_read(ISR_OFF, 1), 1);
            mem[resp_addr as usize..resp_addr as usize + resp_len as usize].to_vec()
        };

        // GET_DISPLAY_INFO
        let mut req = vec![0u8; 24];
        req[0..4].copy_from_slice(&GPU_CMD_GET_DISPLAY_INFO.to_le_bytes());
        let resp = run_cmd(&mut dev, &mut mem, &req, 408);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_DISPLAY_INFO);
        assert_eq!(rd32(&resp, 24 + 8), 1080);
        assert_eq!(rd32(&resp, 24 + 12), 2400);

        // RESOURCE_CREATE_2D id=1, format B8G8R8A8(1), 4x2
        let mut req = vec![0u8; 40];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_CREATE_2D.to_le_bytes());
        req[24..28].copy_from_slice(&1u32.to_le_bytes());
        req[28..32].copy_from_slice(&1u32.to_le_bytes());
        req[32..36].copy_from_slice(&4u32.to_le_bytes());
        req[36..40].copy_from_slice(&2u32.to_le_bytes());
        let resp = run_cmd(&mut dev, &mut mem, &req, 24);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_NODATA);

        // Paint backing at 0x30000, attach, set scanout, transfer, flush.
        for i in 0..8u32 {
            mem[0x3_0000 + i as usize * 4..0x3_0004 + i as usize * 4]
                .copy_from_slice(&(0xFF00_0000 + i).to_le_bytes());
        }
        let mut req = vec![0u8; 48];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        req[24..28].copy_from_slice(&1u32.to_le_bytes());
        req[28..32].copy_from_slice(&1u32.to_le_bytes());
        req[32..40].copy_from_slice(&0x3_0000u64.to_le_bytes());
        req[40..44].copy_from_slice(&32u32.to_le_bytes());
        run_cmd(&mut dev, &mut mem, &req, 24);

        let mut req = vec![0u8; 48];
        req[0..4].copy_from_slice(&GPU_CMD_SET_SCANOUT.to_le_bytes());
        req[32..36].copy_from_slice(&4u32.to_le_bytes());
        req[36..40].copy_from_slice(&2u32.to_le_bytes());
        req[44..48].copy_from_slice(&1u32.to_le_bytes());
        run_cmd(&mut dev, &mut mem, &req, 24);

        let mut req = vec![0u8; 56];
        req[0..4].copy_from_slice(&GPU_CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        req[32..36].copy_from_slice(&4u32.to_le_bytes());
        req[36..40].copy_from_slice(&2u32.to_le_bytes());
        req[48..52].copy_from_slice(&1u32.to_le_bytes());
        run_cmd(&mut dev, &mut mem, &req, 24);

        let mut req = vec![0u8; 48];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_FLUSH.to_le_bytes());
        req[40..44].copy_from_slice(&1u32.to_le_bytes());
        run_cmd(&mut dev, &mut mem, &req, 24);

        if let ModernKind::Gpu(gpu) = &dev.kind {
            assert_eq!(gpu.scanout_resource, Some(1));
            assert_eq!(gpu.flush_count, 1);
            assert_eq!(gpu.framebuffer[0], 0xFF00_0000);
            assert_eq!(gpu.framebuffer[7], 0xFF00_0007);
        } else {
            panic!("expected gpu");
        }
    }

    #[test]
    fn input_driver_sequence_touch() {
        let mut mem = vec![0u8; 1024 * 1024];
        let mut dev = ModernDevice::new_input();
        assert_eq!(dev.config_read(0x00), 0x1052_1AF4);
        setup_device(&mut dev, &mut mem, 0xFEB1_0000);
        setup_queue(&mut dev, &mut mem, 0, 0x1_0000);
        dev.mmio_write(0x14, 1 | 2 | 8 | 4, &mut mem);

        // Config: ID_NAME
        dev.mmio_write(DEVICE_CFG_OFF, 0x01, &mut mem);
        dev.mmio_write(DEVICE_CFG_OFF + 1, 0, &mut mem);
        let size = dev.mmio_read(DEVICE_CFG_OFF + 2, 1);
        assert_eq!(size as usize, "android-rust-emu touch".len());
        // EV_BITS for EV_ABS includes MT position
        dev.mmio_write(DEVICE_CFG_OFF, 0x11, &mut mem);
        dev.mmio_write(DEVICE_CFG_OFF + 1, 3, &mut mem);
        assert!(dev.mmio_read(DEVICE_CFG_OFF + 2, 1) >= 7);

        // Post 4 event buffers, inject a touch down.
        let q = VirtQueue::new(128, 0x1_0000);
        for i in 0..4u16 {
            put_desc(&mut mem, &q, i, 0x2_0000 + i as u64 * 16, 8, 2, 0);
            mem[q.avail_addr as usize + 4 + i as usize * 2
                ..q.avail_addr as usize + 6 + i as usize * 2]
                .copy_from_slice(&i.to_le_bytes());
        }
        mem[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
            .copy_from_slice(&4u16.to_le_bytes());
        let events = [
            InputEvent { ty: 3, code: 53, value: 540 },
            InputEvent { ty: 3, code: 54, value: 1200 },
            InputEvent { ty: 1, code: 330, value: 1 },
            InputEvent { ty: 0, code: 0, value: 0 },
        ];
        assert!(dev.inject_input(&events, &mut mem));
        assert_eq!(dev.mmio_read(ISR_OFF, 1), 1);
        // First event buffer: ABS_MT_POSITION_X = 540
        assert_eq!(u16::from_le_bytes(mem[0x2_0000..0x2_0002].try_into().unwrap()), 3);
        assert_eq!(u16::from_le_bytes(mem[0x2_0002..0x2_0004].try_into().unwrap()), 53);
        assert_eq!(rd32(&mem, 0x2_0004), 540);
        let used = u16::from_le_bytes([
            mem[q.used_addr as usize + 2],
            mem[q.used_addr as usize + 3],
        ]);
        assert_eq!(used, 4);
    }
    #[test]
    fn gpu_capset_gfxstream_sequence() {
        let mut mem = vec![0u8; 1024 * 1024];
        let mut dev = ModernDevice::new_gpu(1080, 2400);
        dev.enable_capset_3d();
        setup_device(&mut dev, &mut mem, 0xFEB0_0000);
        setup_queue(&mut dev, &mut mem, 0, 0x1_0000);
        dev.mmio_write(0x14, 1 | 2 | 8 | 4, &mut mem);
        assert_eq!(dev.mmio_read(DEVICE_CFG_OFF + 0x0C, 4), 1); // num_capsets
        // VIRGL feature bit advertised
        dev.mmio_write(0x04, 0, &mut mem);
        assert_eq!(dev.mmio_read(0x00, 4) & 1, 1);

        let q = VirtQueue::new(128, 0x1_0000);
        let mut avail = 0u16;
        let mut run = |dev: &mut ModernDevice, mem: &mut [u8], req: &[u8], resp_len: u32| -> Vec<u8> {
            let req_addr = 0x2_0000u64;
            let resp_addr = 0x2_1000u64;
            mem[req_addr as usize..req_addr as usize + req.len()].copy_from_slice(req);
            put_desc(mem, &q, 0, req_addr, req.len() as u32, 1, 1);
            put_desc(mem, &q, 1, resp_addr, resp_len, 2, 0);
            avail += 1;
            mem[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
                .copy_from_slice(&avail.to_le_bytes());
            mem[q.avail_addr as usize + 4 + (avail as usize - 1) * 2
                ..q.avail_addr as usize + 6 + (avail as usize - 1) * 2]
                .copy_from_slice(&0u16.to_le_bytes());
            assert!(dev.mmio_write(NOTIFY_OFF, 0, mem));
            mem[resp_addr as usize..resp_addr as usize + resp_len as usize].to_vec()
        };

        // GET_CAPSET_INFO index 0 -> gfxstream vulkan
        let mut req = vec![0u8; 28];
        req[0..4].copy_from_slice(&GPU_CMD_GET_CAPSET_INFO.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 40);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_CAPSET_INFO);
        assert_eq!(rd32(&resp, 24), CAPSET_GFXSTREAM_VULKAN);

        // GET_CAPSET
        let mut req = vec![0u8; 32];
        req[0..4].copy_from_slice(&GPU_CMD_GET_CAPSET.to_le_bytes());
        req[24..28].copy_from_slice(&CAPSET_GFXSTREAM_VULKAN.to_le_bytes());
        req[28..32].copy_from_slice(&1u32.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 24 + 256);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_CAPSET);

        // CTX_CREATE ctx 7, RESOURCE_CREATE_3D, SUBMIT_3D, CTX_DESTROY
        let mut req = vec![0u8; 96];
        req[0..4].copy_from_slice(&GPU_CMD_CTX_CREATE.to_le_bytes());
        req[16..20].copy_from_slice(&7u32.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 24);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_NODATA);

        let mut req = vec![0u8; 60];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_CREATE_3D.to_le_bytes());
        req[24..28].copy_from_slice(&42u32.to_le_bytes());
        req[40..44].copy_from_slice(&1080u32.to_le_bytes());
        req[44..48].copy_from_slice(&2400u32.to_le_bytes());
        run(&mut dev, &mut mem, &req, 24);

        let mut req = vec![0u8; 32 + 64];
        req[0..4].copy_from_slice(&GPU_CMD_SUBMIT_3D.to_le_bytes());
        req[16..20].copy_from_slice(&7u32.to_le_bytes());
        req[24..28].copy_from_slice(&64u32.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 24);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_NODATA);

        let mut req = vec![0u8; 24];
        req[0..4].copy_from_slice(&GPU_CMD_CTX_DESTROY.to_le_bytes());
        req[16..20].copy_from_slice(&7u32.to_le_bytes());
        run(&mut dev, &mut mem, &req, 24);

        // Blob resource lifecycle
        let mut req = vec![0u8; 56];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_CREATE_BLOB.to_le_bytes());
        req[24..28].copy_from_slice(&99u32.to_le_bytes());
        req[48..56].copy_from_slice(&1048576u64.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 24);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_NODATA);
        let mut req = vec![0u8; 64];
        req[0..4].copy_from_slice(&GPU_CMD_SET_SCANOUT_BLOB.to_le_bytes());
        req[56..60].copy_from_slice(&99u32.to_le_bytes());
        run(&mut dev, &mut mem, &req, 24);
        let mut req = vec![0u8; 32];
        req[0..4].copy_from_slice(&GPU_CMD_RESOURCE_MAP_BLOB.to_le_bytes());
        req[24..28].copy_from_slice(&99u32.to_le_bytes());
        let resp = run(&mut dev, &mut mem, &req, 28);
        assert_eq!(rd32(&resp, 0), GPU_RESP_OK_MAP_INFO);

        if let ModernKind::Gpu(gpu) = &dev.kind {
            assert!(gpu.contexts.is_empty());
            assert_eq!(gpu.submit_3d_count, 1);
            assert_eq!(gpu.submit_3d_bytes, 64);
            assert_eq!(gpu.blobs.get(&99), Some(&1048576));
            assert_eq!(gpu.scanout_resource, Some(99));
            assert_eq!(gpu.renderer.submissions, 1);
            assert_eq!(gpu.renderer.blobs, 1);
        } else {
            panic!("expected gpu");
        }
    }

}
