//! android-rust-emu — MVP of an ultra-light Android emulator in Rust.
//!
//! What this MVP actually is (honest scope):
//!   * A zero-dependency Rust VMM core: VM configuration, guest RAM
//!     allocation via mmap, a framebuffer allocation, Android/kernel image
//!     format probing, and host KVM probing.
//!   * When /dev/kvm exists: creates a real KVM VM, maps guest RAM into it,
//!     creates a vCPU and runs a tiny real-mode payload, handling IO/HLT
//!     exits. This is the same skeleton a Linux/Android kernel boot hangs
//!     off (bzImage loading, ACPI/MP tables, virtio devices come next).
//!   * When /dev/kvm does not exist: runs the same payload through a tiny
//!     built-in interpreter for a 4-opcode x86 subset, clearly labelled as
//!     a pipeline smoke test — NOT Android, NOT a full CPU emulator.
//!
//! What it is not yet: it does not boot Android. See README.md for the
//! remaining work (kernel boot protocol, PCI/virtio-blk/gpu/net, ACPI).

use std::env;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

mod acpi;
mod bzimage;
mod gpu_input;
mod pci;
mod serial;
mod usernet;
mod virtio;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Config {
    ram_mib: u64,
    cpus: u32,
    width: u32,
    height: u32,
    image: Option<PathBuf>,
    kernel: Option<PathBuf>,
    initrd: Option<PathBuf>,
    disks: Vec<PathBuf>,
    cmdline: String,
    net: bool,
    net_user: bool,
    gpu: bool,
    gpu_3d: bool,
    ranchu_devices: bool,
    input: bool,
    boot: bool,
    probe_only: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            ram_mib: 2048,
            cpus: 2,
            width: 1080,
            height: 2400,
            image: None,
            kernel: None,
            initrd: None,
            disks: Vec::new(),
            cmdline: "console=ttyS0 earlyprintk=serial reboot=t panic=-1".to_string(),
            net: false,
            net_user: false,
            gpu: false,
            gpu_3d: false,
            ranchu_devices: false,
            input: false,
            boot: false,
            probe_only: false,
        }
    }
}

impl Config {
    fn parse(args: &[String]) -> Result<Config, String> {
        let mut cfg = Config::default();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            let mut next = |name: &str| -> Result<String, String> {
                i += 1;
                args.get(i)
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value"))
            };
            match a.as_str() {
                "--ram-mib" => cfg.ram_mib = next("--ram-mib")?.parse().map_err(|_| "bad --ram-mib")?,
                "--cpus" => cfg.cpus = next("--cpus")?.parse().map_err(|_| "bad --cpus")?,
                "--width" => cfg.width = next("--width")?.parse().map_err(|_| "bad --width")?,
                "--height" => cfg.height = next("--height")?.parse().map_err(|_| "bad --height")?,
                "--image" => cfg.image = Some(PathBuf::from(next("--image")?)),
                "--kernel" => cfg.kernel = Some(PathBuf::from(next("--kernel")?)),
                "--initrd" => cfg.initrd = Some(PathBuf::from(next("--initrd")?)),
                "--disk" => cfg.disks.push(PathBuf::from(next("--disk")?)),
                "--cmdline" => cfg.cmdline = next("--cmdline")?,
                "--net" => cfg.net = true,
                "--net-user" => {
                    cfg.net = true;
                    cfg.net_user = true;
                }
                "--gpu" => cfg.gpu = true,
                "--gpu-3d" => {
                    cfg.gpu = true;
                    cfg.gpu_3d = true;
                }
                "--input" => cfg.input = true,
                "--ranchu-devices" => cfg.ranchu_devices = true,
                "--boot" => cfg.boot = true,
                "--probe" => cfg.probe_only = true,
                "--help" | "-h" => return Err("help".to_string()),
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), String> {
        if !(128..=65536).contains(&self.ram_mib) {
            return Err("--ram-mib must be between 128 and 65536".into());
        }
        if !(1..=32).contains(&self.cpus) {
            return Err("--cpus must be between 1 and 32".into());
        }
        if !(320..=7680).contains(&self.width) || !(320..=7680).contains(&self.height) {
            return Err("--width/--height must be between 320 and 7680".into());
        }
        Ok(())
    }

    fn ram_bytes(&self) -> u64 {
        self.ram_mib * 1024 * 1024
    }
    fn framebuffer_bytes(&self) -> u64 {
        self.width as u64 * self.height as u64 * 4 // RGBA8888
    }
}

const HELP: &str = "\
android-rust-emu — ultra-light Rust VMM core for Android guests (MVP)

USAGE:
    android-rust-emu [OPTIONS]

OPTIONS:
    --ram-mib <MiB>   Guest RAM in MiB        (default 2048, 128..=65536)
    --cpus <N>        Virtual CPUs            (default 2, 1..=32)
    --width <PX>      Display width           (default 1080)
    --height <PX>     Display height          (default 2400)
    --image <PATH>    Android system/disk image to probe (boot/sparse/ext4/qcow2)
    --kernel <PATH>   Kernel image to probe (bzImage)
    --initrd <PATH>   Initrd/initramfs for --boot
    --disk <PATH>     Disk image for virtio-blk (repeatable: system,
                      vendor, userdata, encryptionkey...)
    --cmdline <STR>   Kernel command line for --boot
    --net             Add virtio-net PCI device (slot 7, IRQ 10, loopback)
    --net-user        virtio-net with user-net NAT backend (DHCP/DNS/UDP/TCP)
    --gpu             Add virtio-gpu 2D PCI device (slot 8, IRQ 12, scanout)
    --gpu-3d          Also advertise gfxstream capset plumbing (no renderer)
    --input           Add virtio-input PCI device (slot 9, IRQ 5, touch)
    --ranchu-devices  Add virtio-rng/console/vsock (first-stage modules)
    --boot            Load kernel+initrd per bzImage protocol; run it when
                      /dev/kvm exists, otherwise prepare+verify and stop
    --probe           Only probe host KVM + images, do not run the payload
    -h, --help        This help
";

// ---------------------------------------------------------------------------
// Guest memory: one anonymous mmap, exactly like a real VMM would hand to KVM
// ---------------------------------------------------------------------------

mod ffi {
    use std::os::unix::io::RawFd;
    extern "C" {
        pub fn mmap(
            addr: *mut u8,
            len: usize,
            prot: i32,
            flags: i32,
            fd: RawFd,
            offset: i64,
        ) -> *mut u8;
        pub fn munmap(addr: *mut u8, len: usize) -> i32;
        pub fn ioctl(fd: RawFd, request: u64, ...) -> i32;
    }
    pub const PROT_READ: i32 = 1;
    pub const PROT_WRITE: i32 = 2;
    pub const MAP_SHARED: i32 = 1;
    pub const MAP_PRIVATE: i32 = 2;
    pub const MAP_ANONYMOUS: i32 = 0x20;
}

struct GuestMemory {
    ptr: *mut u8,
    len: usize,
}

impl GuestMemory {
    fn new(len: usize) -> io::Result<GuestMemory> {
        let ptr = unsafe {
            ffi::mmap(
                std::ptr::null_mut(),
                len,
                ffi::PROT_READ | ffi::PROT_WRITE,
                ffi::MAP_PRIVATE | ffi::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr.is_null() || ptr as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(GuestMemory { ptr, len })
    }

    fn write(&mut self, guest_addr: usize, bytes: &[u8]) -> Result<(), String> {
        if guest_addr + bytes.len() > self.len {
            return Err(format!(
                "write at {guest_addr:#x} (+{} bytes) exceeds guest RAM ({} bytes)",
                bytes.len(),
                self.len
            ));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(guest_addr), bytes.len());
        }
        Ok(())
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    fn checksum(&self) -> u64 {
        // FNV-1a over the first and last page: cheap proof the mapping works
        // without touching (and faulting in) every page of a large guest RAM.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let page = 4096usize.min(self.len);
        for i in 0..page {
            hash ^= unsafe { *self.ptr.add(i) } as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for i in self.len - page..self.len {
            hash ^= unsafe { *self.ptr.add(i) } as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        unsafe { ffi::munmap(self.ptr, self.len) };
    }
}

// ---------------------------------------------------------------------------
// Image probing: recognise what the user handed us before pretending to boot it
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum ImageKind {
    AndroidBoot,
    AndroidSparse,
    Ext4,
    Qcow2,
    BzImage,
    Elf,
    Unknown,
}

impl ImageKind {
    fn label(&self) -> &'static str {
        match self {
            ImageKind::AndroidBoot => "Android boot image (ANDROID!)",
            ImageKind::AndroidSparse => "Android sparse image (simg)",
            ImageKind::Ext4 => "ext4 filesystem image",
            ImageKind::Qcow2 => "qcow2 disk image",
            ImageKind::BzImage => "Linux bzImage kernel",
            ImageKind::Elf => "ELF binary/kernel",
            ImageKind::Unknown => "unknown format",
        }
    }
}

fn classify(head: &[u8]) -> ImageKind {
    if head.starts_with(b"ANDROID!") {
        return ImageKind::AndroidBoot;
    }
    if head.len() >= 4 && head[0..4] == [0x3a, 0xff, 0x26, 0xed] {
        return ImageKind::AndroidSparse; // sparse magic 0xed26ff3a, little-endian
    }
    if head.starts_with(b"QFI\xfb") {
        return ImageKind::Qcow2;
    }
    if head.starts_with(b"\x7fELF") {
        return ImageKind::Elf;
    }
    if head.len() > 0x206 && &head[0x202..0x206] == b"HdrS" {
        return ImageKind::BzImage;
    }
    if head.len() > 1082 && head[1080] == 0x53 && head[1081] == 0xef {
        return ImageKind::Ext4; // superblock magic 0xEF53 at offset 1080
    }
    ImageKind::Unknown
}

fn probe_image(path: &PathBuf) -> Result<(u64, ImageKind), String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = vec![0u8; 8192];
    let n = f.read(&mut head).map_err(|e| e.to_string())?;
    head.truncate(n);
    Ok((size, classify(&head)))
}

// ---------------------------------------------------------------------------
// KVM: direct ioctls, no crates. Constants from linux/kvm.h (x86_64).
// ---------------------------------------------------------------------------

mod kvm {
    use super::ffi;
    use std::fs::OpenOptions;
    use std::io;
    use std::os::unix::io::{AsRawFd, RawFd};

    const KVM_GET_API_VERSION: u64 = 0xAE00;
    const KVM_CREATE_VM: u64 = 0xAE01;
    const KVM_CHECK_EXTENSION: u64 = 0xAE03;
    const KVM_GET_VCPU_MMAP_SIZE: u64 = 0xAE04;
    const KVM_CREATE_VCPU: u64 = 0xAE41;
    const KVM_SET_USER_MEMORY_REGION: u64 = 0x4020_AE46;
    const KVM_RUN: u64 = 0xAE80;

    const KVM_CAP_USER_MEMORY: i32 = 3;
    const KVM_SET_TSS_ADDR: u64 = 0xAE47;
    const KVM_CREATE_IRQCHIP: u64 = 0xAE60;
    const KVM_IRQ_LINE: u64 = 0x4008_AE61;
    const KVM_CREATE_PIT2: u64 = 0x4040_AE77;
    const KVM_GET_REGS: u64 = 0x8090_AE81;
    const KVM_SET_REGS: u64 = 0x4090_AE82;
    const KVM_GET_SREGS: u64 = 0x8138_AE83;
    const KVM_SET_SREGS: u64 = 0x4138_AE84;
    const KVM_GET_SUPPORTED_CPUID: u64 = 0xC008_AE05;
    const KVM_SET_CPUID2: u64 = 0x4008_AE90;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Segment {
        base: u64,
        limit: u32,
        selector: u16,
        type_: u8,
        present: u8,
        dpl: u8,
        db: u8,
        s: u8,
        l: u8,
        g: u8,
        avl: u8,
        padding: u8,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Dtable {
        base: u64,
        limit: u16,
        padding: [u16; 3],
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Sregs {
        cs: Segment,
        ds: Segment,
        es: Segment,
        fs: Segment,
        gs: Segment,
        ss: Segment,
        tr: Segment,
        ldt: Segment,
        gdt: Dtable,
        idt: Dtable,
        cr0: u64,
        cr2: u64,
        cr3: u64,
        cr4: u64,
        cr8: u64,
        efer: u64,
        apic_base: u64,
        interrupt_bitmap: [u64; 4],
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Regs {
        rax: u64,
        rbx: u64,
        rcx: u64,
        rdx: u64,
        rsi: u64,
        rdi: u64,
        rsp: u64,
        rbp: u64,
        r8: u64,
        r9: u64,
        r10: u64,
        r11: u64,
        r12: u64,
        r13: u64,
        r14: u64,
        r15: u64,
        rip: u64,
        rflags: u64,
    }

    #[repr(C)]
    struct IrqLevel {
        irq: u32,
        level: u32,
    }

    fn flat_segment(selector: u16, type_: u8) -> Segment {
        Segment {
            base: 0,
            limit: 0xFFFF_FFFF,
            selector,
            type_,
            present: 1,
            dpl: 0,
            db: 1,
            s: 1,
            l: 0,
            g: 1,
            avl: 0,
            padding: 0,
        }
    }

    pub struct Kvm {
        fd: std::fs::File,
        pub api_version: i32,
        pub vcpu_mmap_size: usize,
    }

    #[repr(C)]
    struct MemoryRegion {
        slot: u32,
        flags: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        userspace_addr: u64,
    }

    pub enum Exit {
        Io { port: u16, data: Vec<u8> },
        Hlt,
        Shutdown,
        Other(u32),
    }

    impl Kvm {
        pub fn open() -> io::Result<Kvm> {
            let fd = OpenOptions::new().read(true).write(true).open("/dev/kvm")?;
            let api = unsafe { ffi::ioctl(fd.as_raw_fd(), KVM_GET_API_VERSION, 0) };
            if api < 0 {
                return Err(io::Error::last_os_error());
            }
            let cap = unsafe {
                ffi::ioctl(fd.as_raw_fd(), KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY)
            };
            if cap <= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "KVM_CAP_USER_MEMORY not supported",
                ));
            }
            let mmap_size = unsafe { ffi::ioctl(fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0) };
            if mmap_size <= 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Kvm {
                fd,
                api_version: api,
                vcpu_mmap_size: mmap_size as usize,
            })
        }

        fn raw(&self) -> RawFd {
            self.fd.as_raw_fd()
        }

        /// Create a VM, map `mem` at guest physical 0, create vCPU 0 and run
        /// it until HLT/shutdown (handling IO exits on the way). The payload
        /// must already be written into guest memory at the reset vector
        /// 0xFFFF0, which is where a fresh x86 vCPU starts executing.
        pub fn run_payload(&self, mem_ptr: *mut u8, mem_len: usize) -> io::Result<Vec<Exit>> {
            let vm_fd = unsafe { ffi::ioctl(self.raw(), KVM_CREATE_VM, 0) };
            if vm_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let region = MemoryRegion {
                slot: 0,
                flags: 0,
                guest_phys_addr: 0,
                memory_size: mem_len as u64,
                userspace_addr: mem_ptr as u64,
            };
            let rc = unsafe {
                ffi::ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region as *const _)
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            let vcpu_fd = unsafe { ffi::ioctl(vm_fd, KVM_CREATE_VCPU, 0) };
            if vcpu_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let run = unsafe {
                ffi::mmap(
                    std::ptr::null_mut(),
                    self.vcpu_mmap_size,
                    ffi::PROT_READ | ffi::PROT_WRITE,
                    ffi::MAP_SHARED,
                    vcpu_fd,
                    0,
                )
            };
            if run.is_null() || run as isize == -1 {
                return Err(io::Error::last_os_error());
            }

            let mut exits = Vec::new();
            for _ in 0..1000 {
                let rc = unsafe { ffi::ioctl(vcpu_fd, KVM_RUN, 0) };
                if rc < 0 {
                    let e = io::Error::last_os_error();
                    unsafe { ffi::munmap(run, self.vcpu_mmap_size) };
                    return Err(e);
                }
                // struct kvm_run: exit_reason at offset 8, union at offset 32.
                let reason = unsafe { std::ptr::read_unaligned(run.add(8) as *const u32) };
                match reason {
                    2 => {
                        // KVM_EXIT_IO: direction u8, size u8, port u16,
                        // count u32, data_offset u64 — from union offset 32.
                        let io = unsafe { run.add(32) };
                        let size = unsafe { *io.add(1) } as usize;
                        let port = unsafe { std::ptr::read_unaligned(io.add(2) as *const u16) };
                        let count =
                            unsafe { std::ptr::read_unaligned(io.add(4) as *const u32) } as usize;
                        let data_off =
                            unsafe { std::ptr::read_unaligned(io.add(8) as *const u64) } as usize;
                        let data = unsafe {
                            std::slice::from_raw_parts(run.add(data_off), size * count).to_vec()
                        };
                        exits.push(Exit::Io { port, data });
                    }
                    5 => {
                        exits.push(Exit::Hlt);
                        break;
                    }
                    8 => {
                        exits.push(Exit::Shutdown);
                        break;
                    }
                    other => {
                        exits.push(Exit::Other(other));
                        break;
                    }
                }
            }
            unsafe { ffi::munmap(run, self.vcpu_mmap_size) };
            Ok(exits)
        }

        /// Boot a bzImage kernel already loaded into guest memory per the
        /// plan (kernel at 1 MiB, boot_params/cmdline/GDT in low memory).
        /// Creates the in-kernel irqchip + PIT, sets up 32-bit protected
        /// mode entry state, and runs the BSP handling serial (COM1) and
        /// debug-console IO exits. Returns the serial console output.
        ///
        /// NOTE: written against linux/kvm.h; needs a host with /dev/kvm
        /// to verify (the development environment has none).
        pub fn boot_kernel(
            &self,
            mem_ptr: *mut u8,
            mem_len: usize,
            plan: &crate::bzimage::BootPlan,
            serial: &mut crate::serial::Serial16550,
            pci_bus: &mut crate::pci::PciBus,
        ) -> io::Result<String> {
            let vm_fd = unsafe { ffi::ioctl(self.raw(), KVM_CREATE_VM, 0) };
            if vm_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // TSS address must be in a reserved 3-page area below 4 GiB.
            if unsafe { ffi::ioctl(vm_fd, KVM_SET_TSS_ADDR, 0xFFF_BD000usize) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { ffi::ioctl(vm_fd, KVM_CREATE_IRQCHIP, 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let pit_config = [0u32; 16];
            if unsafe { ffi::ioctl(vm_fd, KVM_CREATE_PIT2, pit_config.as_ptr()) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // Split RAM around the MMIO hole (0xE0000000..4 GiB): a
            // single 0..4 GiB region shadows the in-kernel IOAPIC/LAPIC
            // MMIO, so the kernel read IOAPIC version 0 / GSI 0-0 and
            // every PCI INT A had no IRQ (virtio-pci probe -5).
            let hole_start = 0xE000_0000u64;
            let hole_end = 0x1_0000_0000u64;
            let mem_len_u = mem_len as u64;
            let low_len = mem_len_u.min(hole_start);
            let region = MemoryRegion {
                slot: 0,
                flags: 0,
                guest_phys_addr: 0,
                memory_size: low_len,
                userspace_addr: mem_ptr as u64,
            };
            if unsafe { ffi::ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region as *const _) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if mem_len_u > hole_start {
                // RAM above the hole lives at guest phys 4 GiB+.
                let high_len = mem_len_u - hole_start;
                let region = MemoryRegion {
                    slot: 1,
                    flags: 0,
                    guest_phys_addr: hole_end,
                    memory_size: high_len,
                    userspace_addr: mem_ptr as u64 + hole_start,
                };
                if unsafe {
                    ffi::ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region as *const _)
                } < 0
                {
                    return Err(io::Error::last_os_error());
                }
                eprintln!(
                    "[kvm] RAM split: 0..{low_len:#x} + {hole_end:#x}..{:#x}, MMIO hole unmapped",
                    hole_end + high_len
                );
            }
            let vcpu_fd = unsafe { ffi::ioctl(vm_fd, KVM_CREATE_VCPU, 0) };
            if vcpu_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // Give the guest the host-supported CPUID; without it the
            // kernel can stall in early CPU setup with no serial output.
            {
                let mut cpuid_buf = vec![0u8; 8 + 256 * 40];
                cpuid_buf[0..4].copy_from_slice(&256u32.to_le_bytes());
                if unsafe {
                    ffi::ioctl(
                        self.raw(),
                        KVM_GET_SUPPORTED_CPUID,
                        cpuid_buf.as_mut_ptr(),
                    )
                } >= 0
                {
                    let _ = unsafe {
                        ffi::ioctl(vcpu_fd, KVM_SET_CPUID2, cpuid_buf.as_ptr())
                    };
                    eprintln!("[kvm] CPUID set from host-supported set");
                }
            }

            // Special registers: flat 32-bit protected mode, paging off.
            let mut sregs = Sregs::default();
            if unsafe { ffi::ioctl(vcpu_fd, KVM_GET_SREGS, &mut sregs as *mut _) } < 0 {
                return Err(io::Error::last_os_error());
            }
            sregs.cs = flat_segment(0x08, 0x0B); // code, exec/read, accessed
            sregs.ds = flat_segment(0x10, 0x03); // data, read/write, accessed
            sregs.es = flat_segment(0x10, 0x03);
            sregs.ss = flat_segment(0x10, 0x03);
            sregs.fs = flat_segment(0x00, 0x03);
            sregs.gs = flat_segment(0x00, 0x03);
            sregs.gdt = Dtable {
                base: plan.gdt_addr,
                limit: 5 * 8 - 1,
                padding: [0; 3],
            };
            sregs.idt = Dtable::default();
            sregs.cr0 = 0x11; // PE | ET, paging off (kernel enables it)
            sregs.cr3 = 0;
            sregs.cr4 = 0;
            sregs.efer = 0;
            if unsafe { ffi::ioctl(vcpu_fd, KVM_SET_SREGS, &sregs as *const _) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut regs = Regs::default();
            if unsafe { ffi::ioctl(vcpu_fd, KVM_GET_REGS, &mut regs as *mut _) } < 0 {
                return Err(io::Error::last_os_error());
            }
            regs = Regs::default();
            regs.rip = plan.entry_rip;
            regs.rsi = plan.boot_params_addr; // boot protocol: RSI = zero page
            regs.rsp = plan.stack_addr;
            regs.rbp = 0;
            regs.rflags = 0x2;
            if unsafe { ffi::ioctl(vcpu_fd, KVM_SET_REGS, &regs as *const _) } < 0 {
                return Err(io::Error::last_os_error());
            }

            let run = unsafe {
                ffi::mmap(
                    std::ptr::null_mut(),
                    self.vcpu_mmap_size,
                    ffi::PROT_READ | ffi::PROT_WRITE,
                    ffi::MAP_SHARED,
                    vcpu_fd,
                    0,
                )
            };
            if run.is_null() || run as isize == -1 {
                return Err(io::Error::last_os_error());
            }

            let mut printed = 0usize;
            let exit_count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            {
                let exit_count = exit_count.clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    eprintln!(
                        "[kvm] heartbeat: {} exits so far",
                        exit_count.load(std::sync::atomic::Ordering::Relaxed)
                    );
                });
            }
            let mut first_io_logged = 0u32;
            let mut guest_reset = false;
            let mut unknown_ports = std::collections::HashSet::new();
            let mut cmos_index: u32 = 0;
            let result = (|| -> io::Result<()> {
                for _ in 0..2_000_000u64 {
                    if unsafe { ffi::ioctl(vcpu_fd, KVM_RUN, 0) } < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let reason =
                        unsafe { std::ptr::read_unaligned(run.add(8) as *const u32) };
                    exit_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    match reason {
                        2 => {
                            // KVM_EXIT_IO
                            let io = unsafe { run.add(32) };
                            let direction = unsafe { *io };
                            let size = unsafe { *io.add(1) } as usize;
                            let port =
                                unsafe { std::ptr::read_unaligned(io.add(2) as *const u16) };
                            let count = unsafe {
                                std::ptr::read_unaligned(io.add(4) as *const u32)
                            } as usize;
                            let data_off = unsafe {
                                std::ptr::read_unaligned(io.add(8) as *const u64)
                            } as usize;
                            let guest_mem = unsafe {
                                std::slice::from_raw_parts_mut(mem_ptr, mem_len)
                            };
                            for i in 0..count {
                                let cell = unsafe { run.add(data_off + i * size) };
                                if direction == 1 {
                                    // OUT
                                    let val = match size {
                                        1 => (unsafe { *cell }) as u32,
                                        2 => (unsafe {
                                            std::ptr::read_unaligned(cell as *const u16)
                                        }) as u32,
                                        _ => unsafe {
                                            std::ptr::read_unaligned(cell as *const u32)
                                        },
                                    };
                                    if serial.handles(port) {
                                        serial.write(port, val as u8);
                                    } else if pci_bus.handles(port) {
                                        if let Some(irq_no) =
                                            pci_bus.io_write(port, val, size, guest_mem)
                                        {
                                            for level in [1u32] {
                                                let irq = IrqLevel {
                                                    irq: irq_no,
                                                    level,
                                                };
                                                unsafe {
                                                    ffi::ioctl(
                                                        vm_fd,
                                                        KVM_IRQ_LINE,
                                                        &irq as *const _,
                                                    )
                                                };
                                            }
                                        }
                                    } else if port == 0xE9 {
                                        serial.output.push(val as u8);
                                    } else if port == 0x70 {
                                        cmos_index = val & 0x7F;
                                    } else if (port == 0xCF9 && val & 0x04 != 0)
                                        || (port == 0x64 && val == 0xFE)
                                        || (port == 0x71 && cmos_index == 0x0F)
                                    {
                                        eprintln!(
                                            "[kvm] guest reset via port {port:#x} val={val:#x}"
                                        );
                                        guest_reset = true;
                                    } else if unknown_ports.insert(port) {
                                        eprintln!("[io] unknown OUT port={port:#x} val={val:#x}");
                                    }
                                } else {
                                    // IN
                                    let val: u32 = if serial.handles(port) {
                                        serial.read(port) as u32
                                    } else if pci_bus.handles(port) {
                                        pci_bus.io_read(port, size)
                                    } else {
                                        0xFFFF_FFFF
                                    };
                                    match size {
                                        1 => unsafe { *cell = val as u8 },
                                        2 => unsafe {
                                            std::ptr::write_unaligned(
                                                cell as *mut u16,
                                                val as u16,
                                            )
                                        },
                                        _ => unsafe {
                                            std::ptr::write_unaligned(cell as *mut u32, val)
                                        },
                                    }
                                }
                            }
                            if serial.irq_pending() {
                                for level in [1u32] {
                                    let irq = IrqLevel {
                                        irq: crate::serial::COM1_IRQ,
                                        level,
                                    };
                                    unsafe {
                                        ffi::ioctl(vm_fd, KVM_IRQ_LINE, &irq as *const _)
                                    };
                                }
                            }
                            if first_io_logged < 20 {
                                first_io_logged += 1;
                                eprintln!(
                                    "[io] dir={direction} port={port:#x} size={size} count={count}"
                                );
                            }
                            if guest_reset {
                                break;
                            }
                            if serial.output.len() > printed {
                                print!(
                                    "{}",
                                    String::from_utf8_lossy(&serial.output[printed..])
                                );
                                use std::io::Write;
                                let _ = std::io::stdout().flush();
                                printed = serial.output.len();
                            }
                        }
                        6 => {
                            // KVM_EXIT_MMIO: dispatch to modern virtio
                            // devices (gpu/input); report anything else.
                            let mmio = unsafe { run.add(32) };
                            let addr =
                                unsafe { std::ptr::read_unaligned(mmio as *const u64) };
                            let len = unsafe {
                                std::ptr::read_unaligned(mmio.add(16) as *const u32)
                            } as usize;
                            let is_write = unsafe { *mmio.add(20) };
                            let data = unsafe { mmio.add(8) };
                            let guest_mem = unsafe {
                                std::slice::from_raw_parts_mut(mem_ptr, mem_len)
                            };
                            if is_write != 0 {
                                let mut bytes = [0u8; 8];
                                for (i, b) in bytes.iter_mut().enumerate().take(len.min(8)) {
                                    *b = unsafe { *data.add(i) };
                                }
                                let value = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                                match pci_bus.mmio_write(addr, value, guest_mem) {
                                    Some(Some(irq_no)) => {
                                        for level in [1u32] {
                                            let irq = IrqLevel { irq: irq_no, level };
                                            unsafe {
                                                ffi::ioctl(vm_fd, KVM_IRQ_LINE, &irq as *const _)
                                            };
                                        }
                                    }
                                    Some(None) => {}
                                    None => eprintln!(
                                        "[mmio] write addr={addr:#x} len={len} (unmodelled)"
                                    ),
                                }
                            } else {
                                match pci_bus.mmio_read(addr, len) {
                                    Some(value) => {
                                        let bytes = value.to_le_bytes();
                                        for i in 0..len.min(4) {
                                            unsafe { *data.add(i) = bytes[i] };
                                        }
                                    }
                                    None => eprintln!(
                                        "[mmio] read addr={addr:#x} len={len} (unmodelled)"
                                    ),
                                }
                            }
                        }
                        5 => {
                            eprintln!("[kvm] HLT exit");
                            break;
                        }
                        8 => {
                            eprintln!("[kvm] VM exit: shutdown (guest reboot/poweroff)");
                            break;
                        }
                        other => {
                            eprintln!("[kvm] exit reason {other}");
                            break;
                        }
                    }
                    // Sync level-triggered INTx lines from ISR state.
                    for (irq_no, asserted) in pci_bus.irq_levels() {
                        let irq = IrqLevel {
                            irq: irq_no,
                            level: asserted as u32,
                        };
                        unsafe { ffi::ioctl(vm_fd, KVM_IRQ_LINE, &irq as *const _) };
                    }
                }
                Ok(())
            })();
            unsafe { ffi::munmap(run, self.vcpu_mmap_size) };
            result?;
            Ok(String::from_utf8_lossy(&serial.output).into_owned())
        }
    }
}

// ---------------------------------------------------------------------------
// Fallback smoke-test interpreter (only used when there is no /dev/kvm).
// Deliberately tiny: MOV AL,imm8 / OUT imm8,AL / NOP / JMP short / HLT.
// It proves the load-and-execute pipeline; it is NOT an x86 emulator and
// it cannot run Android.
// ---------------------------------------------------------------------------

fn run_payload_interpreted(code: &[u8]) -> Result<Vec<(u16, u8)>, String> {
    let mut pc = 0usize;
    let mut al: u8 = 0;
    let mut io_log = Vec::new();
    for _ in 0..10_000 {
        let op = *code.get(pc).ok_or("payload ran off the end")?;
        match op {
            0xB0 => {
                al = *code.get(pc + 1).ok_or("truncated MOV")?;
                pc += 2;
            }
            0xE6 => {
                let port = *code.get(pc + 1).ok_or("truncated OUT")? as u16;
                io_log.push((port, al));
                pc += 2;
            }
            0x90 => pc += 1,
            0xEB => {
                let rel = *code.get(pc + 1).ok_or("truncated JMP")? as i8;
                pc = (pc as i64 + 2 + rel as i64) as usize;
            }
            0xF4 => return Ok(io_log),
            other => return Err(format!("unsupported opcode {other:#04x} at pc={pc}")),
        }
    }
    Err("payload did not halt within 10000 steps".into())
}

/// "OK\n" to the QEMU/KVM debug-console port 0xE9, then HLT.
const PAYLOAD: &[u8] = &[
    0xB0, b'O', 0xE6, 0xE9, //
    0xB0, b'K', 0xE6, 0xE9, //
    0xB0, b'\n', 0xE6, 0xE9, //
    0xF4,
];

fn proc_mem_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            return rest.trim().trim_end_matches("kB").trim().parse().ok();
        }
    }
    None
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

fn run(cfg: &Config) -> Result<(), String> {
    println!("android-rust-emu MVP");
    println!(
        "config: RAM {} MiB | vCPUs {} | display {}x{} (framebuffer {})",
        cfg.ram_mib,
        cfg.cpus,
        cfg.width,
        cfg.height,
        human_bytes(cfg.framebuffer_bytes())
    );

    // Guest RAM
    let mut mem = GuestMemory::new(cfg.ram_bytes() as usize)
        .map_err(|e| format!("guest RAM mmap failed: {e}"))?;
    println!(
        "guest RAM: mmap {} ok (checksum {:#018x})",
        human_bytes(cfg.ram_bytes()),
        mem.checksum()
    );

    // Framebuffer: allocate and paint a gradient, checksum it. A real
    // virtio-gpu / simple-framebuffer device would scan this out.
    let mut fb = vec![0u32; (cfg.width * cfg.height) as usize];
    for (i, px) in fb.iter_mut().enumerate() {
        let x = (i as u32 % cfg.width) * 255 / cfg.width.max(1);
        let y = (i as u32 / cfg.width) * 255 / cfg.height.max(1);
        *px = 0xFF00_0000 | (x << 16) | (y << 8) | 0x40;
    }
    let fb_sum: u64 = fb.iter().fold(0u64, |a, &p| a.wrapping_add(p as u64));
    println!(
        "framebuffer: {}x{} RGBA8888 allocated+painted (sum {:#018x})",
        cfg.width, cfg.height, fb_sum
    );
    drop(fb);

    // Input model sanity: one touch down/up pair through the event queue.
    let mut input = virtio::InputQueue::default();
    input.touch(cfg.width as i32 / 2, cfg.height as i32 / 2, true);
    input.touch(cfg.width as i32 / 2, cfg.height as i32 / 2, false);
    let events = input.drain();
    println!("input: touch event queue OK ({} evdev events generated)", events.len());

    // Images
    for (label, path) in [("image", &cfg.image), ("kernel", &cfg.kernel)] {
        if let Some(p) = path {
            let (size, kind) = probe_image(p)?;
            println!("{label}: {} — {} ({})", p.display(), kind.label(), human_bytes(size));
        }
    }
    if cfg.image.is_none() && cfg.kernel.is_none() {
        println!("image/kernel: none supplied (pass --image/--kernel to probe one)");
    }

    // Disk device model sanity: open the backing file, report capacity.
    for (i, disk) in cfg.disks.iter().enumerate() {
        let (slot, irq) = disk_slot_irq(i);
        let blk = pci::VirtioPciBlk::open_at(disk, slot, irq)
            .map_err(|e| format!("cannot open disk {}: {e}", disk.display()))?;
        println!(
            "virtio-blk (PCI 00:{slot:02}.0, IRQ {irq}): {} capacity {} sectors ({})",
            disk.display(),
            blk.blk.capacity_sectors,
            human_bytes(blk.blk.capacity_sectors * 512)
        );
    }

    if cfg.boot {
        return boot(cfg, &mut mem);
    }

    // KVM probe + payload
    match kvm::Kvm::open() {
        Ok(kvm) => {
            println!(
                "KVM: /dev/kvm available, API version {}, vCPU mmap {} bytes",
                kvm.api_version, kvm.vcpu_mmap_size
            );
            if !cfg.probe_only {
                mem.write(0xF_FFF0, PAYLOAD)?;
                let exits = kvm
                    .run_payload(mem.ptr, mem.len)
                    .map_err(|e| format!("KVM run failed: {e}"))?;
                let mut out = String::new();
                let mut halted = false;
                for exit in &exits {
                    match exit {
                        kvm::Exit::Io { port, data } => {
                            if *port == 0xE9 {
                                out.push_str(&String::from_utf8_lossy(data));
                            } else {
                                println!("KVM exit: IO port {port:#x} data {data:?}");
                            }
                        }
                        kvm::Exit::Hlt => halted = true,
                        kvm::Exit::Shutdown => println!("KVM exit: shutdown"),
                        kvm::Exit::Other(r) => println!("KVM exit: reason {r}"),
                    }
                }
                println!("KVM payload output: {out:?} halted={halted}");
                if out != "OK\n" || !halted {
                    return Err("KVM payload did not produce the expected OK/HLT".into());
                }
            }
        }
        Err(e) => {
            println!("KVM: NOT available on this host ({e})");
            if !cfg.probe_only {
                println!(
                    "fallback: running payload through the built-in 4-opcode \
                     interpreter (smoke test only, not Android, not x86 emulation)"
                );
                let io_log = run_payload_interpreted(PAYLOAD)?;
                let out: String = io_log
                    .iter()
                    .filter(|(port, _)| *port == 0xE9)
                    .map(|(_, b)| *b as char)
                    .collect();
                println!("interpreter payload output: {out:?} halted=true");
                if out != "OK\n" {
                    return Err("interpreter payload output mismatch".into());
                }
            }
        }
    }

    if let (Some(rss), Some(peak)) = (proc_mem_kib("VmRSS:"), proc_mem_kib("VmHWM:")) {
        println!(
            "process RSS: {} (peak {}) — guest RAM pages are mmap'd lazily, \
             untouched pages cost no host RAM",
            human_bytes(rss * 1024),
            human_bytes(peak * 1024)
        );
    }
    println!("status: MVP core OK — Android itself is NOT booted yet (see README)");
    Ok(())
}

/// PCI slot/IRQ for the n-th --disk: system disk first, then extras.
fn disk_slot_irq(index: usize) -> (u8, u32) {
    // fstab.ranchu: /data is /dev/block/vdc (3rd virtio-blk probed) and
    // /metadata is at PCI 00:06.0, so disks take slots 1,2,3,6 in order
    // (system, vendor, userdata, encryptionkey/metadata).
    match index {
        0 => (1, pci::VIRTIO_BLK_IRQ),
        1 => (2, 6),
        2 => (3, 7),
        3 => (6, 8),
        _ => (13, 14),
    }
}

/// Simulate the exact sequence a Linux virtio-pci driver performs, against
/// the real disk image, in guest RAM scratch space (0x70000..0x73000):
/// enumerate PCI, size+assign BAR0, enable I/O, negotiate features, set up
/// queue 0, read the GPT header sector (sector 1)
/// through virtio-blk, verify 'EFI PART', check ISR/used ring. This is device
/// model evidence only — no guest kernel ran.
fn pci_driver_selftest(bus: &mut pci::PciBus, mem: &mut GuestMemory) -> Result<(), String> {
    let guest = mem.as_mut_slice();
    let cfg_write = |bus: &mut pci::PciBus, guest: &mut [u8], dev: u32, off: u32, val: u32| {
        bus.io_write(pci::PCI_CONFIG_ADDRESS, 0x8000_0000 | (dev << 11) | off, 4, guest);
        bus.io_write(pci::PCI_CONFIG_DATA, val, 4, guest);
    };
    let cfg_read = |bus: &mut pci::PciBus, guest: &mut [u8], dev: u32, off: u32| -> u32 {
        bus.io_write(pci::PCI_CONFIG_ADDRESS, 0x8000_0000 | (dev << 11) | off, 4, guest);
        bus.io_read(pci::PCI_CONFIG_DATA, 4)
    };
    let id = cfg_read(bus, guest, 1, 0);
    if id != 0x1001_1AF4 {
        return Err(format!("PCI selftest: unexpected device id {id:#010x}"));
    }
    cfg_write(bus, guest, 1, 0x10, 0xFFFF_FFFF);
    let bar_mask = cfg_read(bus, guest, 1, 0x10);
    cfg_write(bus, guest, 1, 0x10, 0xC000);
    cfg_write(bus, guest, 1, 0x04, 0x1); // I/O space enable
    let base = 0xC000u16;
    bus.io_write(base + 0x12, 0, 1, guest);
    bus.io_write(base + 0x12, 1 | 2, 1, guest);
    let features = bus.io_read(base, 4);
    bus.io_write(base + 0x04, features, 4, guest);
    let queue_size = bus.io_read(base + 0x0C, 2);
    let capacity = bus.io_read(base + 0x14, 4) as u64
        | ((bus.io_read(base + 0x18, 4) as u64) << 32);
    let queue_addr = 0x7_0000u64;
    bus.io_write(base + 0x0E, 0, 2, guest);
    bus.io_write(base + 0x08, (queue_addr / 4096) as u32, 4, guest);
    bus.io_write(base + 0x12, 1 | 2 | 4, 1, guest);

    // Descriptor chain: header / data (2048 B) / status, read sector 64.
    let q = virtio::VirtQueue::new(pci::QUEUE_SIZE, queue_addr);
    let hdr = 0x7_1000u64;
    let data = 0x7_2000u64;
    let status = 0x7_2800u64;
    guest[hdr as usize..hdr as usize + 4]
        .copy_from_slice(&virtio::VIRTIO_BLK_T_IN.to_le_bytes());
    guest[hdr as usize + 8..hdr as usize + 16].copy_from_slice(&1u64.to_le_bytes());
    for (idx, addr, len, flags, next) in [
        (0u16, hdr, 16u32, 1u16, 1u16),
        (1, data, 2048, 1 | 2, 2),
        (2, status, 1, 2, 0),
    ] {
        let b = (q.desc_addr + idx as u64 * 16) as usize;
        guest[b..b + 8].copy_from_slice(&addr.to_le_bytes());
        guest[b + 8..b + 12].copy_from_slice(&len.to_le_bytes());
        guest[b + 12..b + 14].copy_from_slice(&flags.to_le_bytes());
        guest[b + 14..b + 16].copy_from_slice(&next.to_le_bytes());
    }
    guest[q.avail_addr as usize + 2..q.avail_addr as usize + 4]
        .copy_from_slice(&1u16.to_le_bytes());
    guest[q.avail_addr as usize + 4..q.avail_addr as usize + 6]
        .copy_from_slice(&0u16.to_le_bytes());

    let irq = bus.io_write(base + 0x10, 0, 2, guest).is_some();
    let isr = bus.io_read(base + 0x13, 1);
    let used_idx = u16::from_le_bytes([
        guest[q.used_addr as usize + 2],
        guest[q.used_addr as usize + 3],
    ]);
    let magic = &guest[data as usize..data as usize + 8];
    println!(
        "virtio-pci selftest: device 1af4:1001, BAR0 mask {bar_mask:#010x} -> I/O {base:#x}, \
         features {features:#x}, queue_size {queue_size}, capacity {capacity} sectors, \
         notify IRQ={irq}, ISR={isr}, used_idx={used_idx}, status={}, \
         sector1[0..8]={:?}",
        guest[status as usize],
        String::from_utf8_lossy(magic)
    );
    if !irq || isr != 1 || used_idx != 1 || guest[status as usize] != virtio::VIRTIO_BLK_S_OK {
        return Err("virtio-pci selftest: completion signalling mismatch".into());
    }
    if magic == b"EFI PART" {
        println!("virtio-pci selftest: GPT header verified through virtio-blk");
    }
    Ok(())
}

/// Load kernel+initrd into guest RAM following the bzImage boot protocol,
/// then run it if KVM is present; otherwise stop at the exact point where
/// a hypervisor would take over, with everything prepared and verified.
fn boot(cfg: &Config, mem: &mut GuestMemory) -> Result<(), String> {
    let kernel_path = cfg
        .kernel
        .as_ref()
        .ok_or("--boot needs --kernel <bzImage>")?;
    let kernel = std::fs::read(kernel_path)
        .map_err(|e| format!("cannot read kernel {}: {e}", kernel_path.display()))?;
    let header = bzimage::BzImageHeader::parse(&kernel)?;
    println!("kernel: {} ({})", kernel_path.display(), human_bytes(kernel.len() as u64));
    println!("bzImage header: {}", header.describe());

    let initrd = match &cfg.initrd {
        Some(p) => std::fs::read(p)
            .map_err(|e| format!("cannot read initrd {}: {e}", p.display()))?,
        None => Vec::new(),
    };
    if !initrd.is_empty() {
        println!("initrd: {} ({})", cfg.initrd.as_ref().unwrap().display(), human_bytes(initrd.len() as u64));
    }

    let plan = bzimage::plan(
        &header,
        cfg.ram_bytes(),
        kernel.len() as u64,
        initrd.len() as u64,
        &cfg.cmdline,
    )?;
    println!(
        "boot plan: kernel @{:#x}, boot_params @{:#x}, cmdline @{:#x}, \
         initrd @{:#x} ({} bytes), GDT @{:#x}, stack @{:#x}, entry RIP {:#x}",
        plan.kernel_addr,
        plan.boot_params_addr,
        plan.cmdline_addr,
        plan.initrd_addr,
        plan.initrd_size,
        plan.gdt_addr,
        plan.stack_addr,
        plan.entry_rip
    );
    println!("cmdline: {:?}", cfg.cmdline);

    // Load everything into guest RAM exactly where the kernel expects it.
    let pm = &kernel[header.pm_offset()..];
    mem.write(plan.kernel_addr as usize, pm)?;
    if !initrd.is_empty() {
        mem.write(plan.initrd_addr as usize, &initrd)?;
    }
    let mut cmdline_bytes = cfg.cmdline.as_bytes().to_vec();
    cmdline_bytes.push(0);
    mem.write(plan.cmdline_addr as usize, &cmdline_bytes)?;
    let zero_page = bzimage::build_zero_page(&kernel, &header, &plan, cfg.ram_bytes());
    mem.write(plan.boot_params_addr as usize, &zero_page)?;
    let mut gdt_bytes = Vec::new();
    for entry in bzimage::gdt_entries() {
        gdt_bytes.extend_from_slice(&entry.to_le_bytes());
    }
    mem.write(plan.gdt_addr as usize, &gdt_bytes)?;

    // Verify what landed in guest RAM (first bytes of each piece).
    let slice = mem.as_mut_slice();
    let check = |name: &str, addr: u64, expected: &[u8]| -> Result<(), String> {
        let got = &slice[addr as usize..addr as usize + expected.len()];
        if got != expected {
            return Err(format!("guest RAM verification failed for {name}"));
        }
        println!("loaded+verified: {name} @ {addr:#x} ({} bytes checked)", expected.len());
        Ok(())
    };
    check("kernel protected-mode image", plan.kernel_addr, &pm[..64.min(pm.len())])?;
    check("boot_params zero page", plan.boot_params_addr, &zero_page[..512])?;
    check("cmdline", plan.cmdline_addr, &cmdline_bytes)?;
    if !initrd.is_empty() {
        check("initrd", plan.initrd_addr, &initrd[..64.min(initrd.len())])?;
    }
    check("GDT", plan.gdt_addr, &gdt_bytes)?;

    // ACPI + MP tables in the reserved area the kernel scans.
    for (addr, name, table) in acpi::all_tables(cfg.cpus) {
        mem.write(addr as usize, &table)?;
        let slice = mem.as_mut_slice();
        if &slice[addr as usize..addr as usize + table.len()] != table.as_slice() {
            return Err(format!("guest RAM verification failed for {name} table"));
        }
        println!("loaded+verified: {name} table @ {addr:#x} ({} bytes)", table.len());
    }

    let mut serial = serial::Serial16550::new();
    let mut blks = Vec::new();
    for (i, disk) in cfg.disks.iter().enumerate() {
        let (slot, irq) = disk_slot_irq(i);
        let b = pci::VirtioPciBlk::open_at(disk, slot, irq)
            .map_err(|e| format!("cannot open disk {}: {e}", disk.display()))?;
        println!(
            "virtio-blk PCI 00:{slot:02}.0 IRQ {irq}: {} ({} sectors)",
            disk.display(),
            b.blk.capacity_sectors
        );
        blks.push(b);
    }
    let mut pci_bus = pci::PciBus::new(blks);
    if cfg.gpu {
        let mut gpu = gpu_input::ModernDevice::new_gpu(cfg.width, cfg.height);
        if cfg.gpu_3d {
            gpu.enable_capset_3d();
        }
        pci_bus = pci_bus.with_gpu(gpu);
        println!(
            "virtio-gpu PCI 00:08.0 IRQ {}: {}x{} 2D scanout{}",
            gpu_input::GPU_IRQ,
            cfg.width,
            cfg.height,
            if cfg.gpu_3d {
                " + gfxstream capset plumbing (no host renderer)"
            } else {
                " (no GL/Vulkan accel)"
            }
        );
    }
    if cfg.input {
        pci_bus = pci_bus.with_input(gpu_input::ModernDevice::new_input());
        println!(
            "virtio-input PCI 00:09.0 IRQ {}: touch/mouse/key event queue",
            gpu_input::INPUT_IRQ
        );
    }
    if cfg.ranchu_devices {
        pci_bus = pci_bus
            .with_rng(pci::VirtioPciRng::new())
            .with_console(pci::VirtioPciConsole::new())
            .with_vsock(gpu_input::ModernDevice::new_vsock());
        println!(
            "virtio-rng PCI 00:10.0 IRQ {}, virtio-console PCI 00:11.0 IRQ {},              virtio-vsock PCI 00:12.0 IRQ {} (guest CID 3)",
            pci::RNG_IRQ,
            pci::CONSOLE_IRQ,
            pci::VSOCK_IRQ
        );
    }
    if cfg.net {
        let mut net = pci::VirtioPciNet::new();
        if cfg.net_user {
            net.net.enable_user_net();
        }
        pci_bus = pci_bus.with_net(net);
        println!(
            "virtio-net PCI 00:07.0 IRQ {}: MAC 52:54:00:12:34:56 ({} backend)",
            pci::VIRTIO_NET_IRQ,
            if cfg.net_user {
                "user-net NAT 10.0.2.15/24 gw 10.0.2.2 dns 10.0.2.3"
            } else {
                "loopback"
            }
        );
    }
    match kvm::Kvm::open() {
        Ok(kvm) => {
            println!(
                "KVM: /dev/kvm available, API version {} — booting kernel",
                kvm.api_version
            );
            let output = kvm
                .boot_kernel(mem.ptr, mem.len, &plan, &mut serial, &mut pci_bus)
                .map_err(|e| format!("KVM boot failed: {e}"))?;
            println!("--- serial console ({} bytes) ---", output.len());
            if output.is_empty() {
                return Err(
                    "kernel produced no serial output; check cmdline console=ttyS0"
                        .into(),
                );
            }
            Ok(())
        }
        Err(e) => {
            println!("KVM: NOT available on this host ({e})");
            if !cfg.disks.is_empty() {
                pci_driver_selftest(&mut pci_bus, mem)?;
            }
            println!(
                "STOP POINT: kernel, initrd, boot_params, cmdline and GDT are \
                 loaded and verified in guest RAM; the next step is creating \
                 the KVM VM/vCPU and entering the kernel at {:#x} with \
                 RSI={:#x}, which requires /dev/kvm. Android has NOT booted \
                 in this environment.",
                plan.entry_rip, plan.boot_params_addr
            );
            if let (Some(rss), Some(peak)) =
                (proc_mem_kib("VmRSS:"), proc_mem_kib("VmHWM:"))
            {
                println!(
                    "process RSS: {} (peak {})",
                    human_bytes(rss * 1024),
                    human_bytes(peak * 1024)
                );
            }
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match Config::parse(&args) {
        Ok(cfg) => match run(&cfg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) if e == "help" => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{HELP}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_validation() {
        let cfg = Config::parse(&[]).unwrap();
        assert_eq!(cfg.ram_mib, 2048);
        assert_eq!(cfg.cpus, 2);
        assert!(Config::parse(&["--ram-mib".into(), "64".into()]).is_err());
        assert!(Config::parse(&["--cpus".into(), "0".into()]).is_err());
        let cfg = Config::parse(&[
            "--ram-mib".into(),
            "4096".into(),
            "--cpus".into(),
            "4".into(),
            "--width".into(),
            "720".into(),
            "--height".into(),
            "1280".into(),
        ])
        .unwrap();
        assert_eq!(cfg.framebuffer_bytes(), 720 * 1280 * 4);
    }

    #[test]
    fn classify_images() {
        assert_eq!(classify(b"ANDROID!rest"), ImageKind::AndroidBoot);
        assert_eq!(classify(&[0x3a, 0xff, 0x26, 0xed, 0, 0]), ImageKind::AndroidSparse);
        assert_eq!(classify(b"QFI\xfb\0\0"), ImageKind::Qcow2);
        assert_eq!(classify(b"\x7fELF...."), ImageKind::Elf);
        let mut bz = vec![0u8; 0x210];
        bz[0x202..0x206].copy_from_slice(b"HdrS");
        assert_eq!(classify(&bz), ImageKind::BzImage);
        let mut ext = vec![0u8; 2048];
        ext[1080] = 0x53;
        ext[1081] = 0xef;
        assert_eq!(classify(&ext), ImageKind::Ext4);
        assert_eq!(classify(b"hello"), ImageKind::Unknown);
    }

    #[test]
    fn guest_memory_write_and_bounds() {
        let mut mem = GuestMemory::new(1024 * 1024).unwrap();
        mem.write(0x1000, PAYLOAD).unwrap();
        assert!(mem.write(1024 * 1024 - 2, PAYLOAD).is_err());
        let _ = mem.checksum();
    }

    #[test]
    fn interpreter_runs_payload() {
        let io = run_payload_interpreted(PAYLOAD).unwrap();
        let out: String = io.iter().map(|(_, b)| *b as char).collect();
        assert_eq!(out, "OK\n");
        assert!(run_payload_interpreted(&[0xFF]).is_err());
    }
}
