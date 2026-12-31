//! Linux bzImage boot protocol (x86): header parsing, boot plan and
//! zero-page (boot_params) construction.
//!
//! References: Documentation/arch/x86/boot.rst in the Linux kernel tree.
//! The VMM loads the protected-mode kernel at 0x100000, places boot_params
//! and the command line in low memory, the initrd near the top of RAM, and
//! enters the kernel in 32-bit protected mode with RSI = boot_params.

pub const KERNEL_LOAD_ADDR: u64 = 0x0010_0000; // 1 MiB, code32_start default
pub const BOOT_PARAMS_ADDR: u64 = 0x0001_0000;
pub const CMDLINE_ADDR: u64 = 0x0002_0000;
pub const GDT_ADDR: u64 = 0x0000_0500;
pub const STACK_ADDR: u64 = 0x0008_F000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BzImageHeader {
    pub setup_sects: u8,
    pub syssize_paras: u32,
    pub version: u16,
    pub loadflags: u8,
    pub code32_start: u32,
    pub initrd_addr_max: u32,
    pub kernel_alignment: u32,
    pub relocatable: bool,
    pub xloadflags: u16,
    pub cmdline_size: u32,
    pub payload_offset: u32,
    pub payload_length: u32,
    pub pref_address: u64,
    pub init_size: u32,
}

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn u64le(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

impl BzImageHeader {
    pub fn parse(b: &[u8]) -> Result<BzImageHeader, String> {
        if b.len() < 0x270 {
            return Err(format!("bzImage too small: {} bytes", b.len()));
        }
        if u16le(b, 0x1FE) != 0xAA55 {
            return Err("bzImage boot_flag != 0xAA55".into());
        }
        if &b[0x202..0x206] != b"HdrS" {
            return Err("bzImage header magic 'HdrS' missing".into());
        }
        let version = u16le(b, 0x206);
        if version < 0x0206 {
            return Err(format!("boot protocol {version:#06x} too old (need >= 2.06)"));
        }
        Ok(BzImageHeader {
            setup_sects: b[0x1F1],
            syssize_paras: u32le(b, 0x1F4),
            version,
            loadflags: b[0x211],
            code32_start: u32le(b, 0x214),
            initrd_addr_max: u32le(b, 0x22C),
            kernel_alignment: u32le(b, 0x230),
            relocatable: b[0x234] != 0,
            xloadflags: u16le(b, 0x236),
            cmdline_size: u32le(b, 0x238),
            payload_offset: u32le(b, 0x248),
            payload_length: u32le(b, 0x24C),
            pref_address: u64le(b, 0x258),
            init_size: u32le(b, 0x260),
        })
    }

    /// Offset of the protected-mode kernel inside the bzImage file.
    pub fn pm_offset(&self) -> usize {
        (self.setup_sects as usize + 1) * 512
    }

    pub fn describe(&self) -> String {
        format!(
            "boot protocol {}.{:02}, setup {} sectors, syssize {} KiB, \
             code32_start {:#x}, initrd_addr_max {:#x}, alignment {:#x}, \
             relocatable={}, xloadflags {:#06x}, cmdline_size {}, \
             payload {}+{} bytes, pref_address {:#x}, init_size {} KiB",
            self.version >> 8,
            self.version & 0xff,
            self.setup_sects,
            self.syssize_paras as u64 * 16 / 1024,
            self.code32_start,
            self.initrd_addr_max,
            self.kernel_alignment,
            self.relocatable,
            self.xloadflags,
            self.cmdline_size,
            self.payload_offset,
            self.payload_length,
            self.pref_address,
            self.init_size / 1024,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlan {
    pub kernel_addr: u64,
    pub boot_params_addr: u64,
    pub cmdline_addr: u64,
    pub initrd_addr: u64,
    pub initrd_size: u64,
    pub gdt_addr: u64,
    pub stack_addr: u64,
    pub entry_rip: u64,
}

pub fn plan(
    header: &BzImageHeader,
    ram_bytes: u64,
    kernel_file_len: u64,
    initrd_len: u64,
    cmdline: &str,
) -> Result<BootPlan, String> {
    if cmdline.len() + 1 > header.cmdline_size as usize {
        return Err(format!(
            "cmdline {} bytes exceeds kernel cmdline_size {}",
            cmdline.len() + 1,
            header.cmdline_size
        ));
    }
    let pm_len = kernel_file_len
        .checked_sub(header.pm_offset() as u64)
        .ok_or("kernel file shorter than its setup part")?;
    // Load at the kernel's preferred address when it fits: ranchu
    // pref_address is 0x1000000 and its decompressor expects room for
    // init_size there; loading at 1 MiB hung silently on real KVM.
    let kernel_addr = if header.pref_address >= KERNEL_LOAD_ADDR
        && header.pref_address + pm_len.max(header.init_size as u64) <= ram_bytes
    {
        header.pref_address
    } else {
        KERNEL_LOAD_ADDR
    };
    if kernel_addr + pm_len.max(header.init_size as u64) > ram_bytes {
        return Err("guest RAM too small for kernel image".into());
    }
    // initrd: as high as possible, page aligned, below initrd_addr_max.
    let top = ram_bytes.min(header.initrd_addr_max as u64 + 1);
    let initrd_addr = if initrd_len == 0 {
        0
    } else {
        let addr = top
            .checked_sub(initrd_len)
            .ok_or("guest RAM too small for initrd")?
            & !0xFFF;
        if addr < kernel_addr + pm_len.max(header.init_size as u64) {
            return Err("initrd would overlap the kernel".into());
        }
        addr
    };
    Ok(BootPlan {
        kernel_addr,
        boot_params_addr: BOOT_PARAMS_ADDR,
        cmdline_addr: CMDLINE_ADDR,
        initrd_addr,
        initrd_size: initrd_len,
        gdt_addr: GDT_ADDR,
        stack_addr: STACK_ADDR,
        entry_rip: kernel_addr,
    })
}

/// GDT used at kernel entry: null, 32-bit code, 32-bit data, 16-bit code,
/// 16-bit data. Selectors: code32=0x08, data32=0x10.
pub fn gdt_entries() -> [u64; 5] {
    [
        0x0000_0000_0000_0000,
        0x00CF_9A00_0000_FFFF, // code32, base 0, limit 4 GiB, G=1 D=1
        0x00CF_9200_0000_FFFF, // data32
        0x000F_9A00_0000_FFFF, // code16
        0x000F_9200_0000_FFFF, // data16
    ]
}

fn put_u8(page: &mut [u8], off: usize, v: u8) {
    page[off] = v;
}
fn put_u32(page: &mut [u8], off: usize, v: u32) {
    page[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(page: &mut [u8], off: usize, v: u64) {
    page[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Build the 4 KiB zero page: copy the setup header from the bzImage, fill
/// loader fields and a minimal e820 map (low RAM, reserved hole, high RAM).
pub fn build_zero_page(
    bzimage_head: &[u8],
    header: &BzImageHeader,
    plan: &BootPlan,
    ram_bytes: u64,
) -> [u8; 4096] {
    let mut page = [0u8; 4096];
    // Setup header: file offsets 0x1F1..0x270 map to the same zero-page
    // offsets.
    let end = 0x270.min(bzimage_head.len());
    page[0x1F1..end].copy_from_slice(&bzimage_head[0x1F1..end]);

    put_u8(&mut page, 0x210, 0xFF); // type_of_loader: undefined/bootloader id
    put_u8(&mut page, 0x211, header.loadflags | 0x01); // LOADED_HIGH
    put_u32(&mut page, 0x214, plan.kernel_addr as u32); // code32_start
    put_u32(&mut page, 0x218, plan.initrd_addr as u32); // ramdisk_image
    put_u32(&mut page, 0x21C, plan.initrd_size as u32); // ramdisk_size
    put_u32(&mut page, 0x228, plan.cmdline_addr as u32); // cmd_line_ptr

    // e820: low RAM, reserved hole, high RAM up to the MMIO hole
    // (0xE0000000..4 GiB reserved for APIC/PCI BARs), RAM above 4 GiB.
    let mmio_hole = 0xE000_0000u64;
    let mut entries: Vec<(u64, u64, u32)> = vec![
        (0, 0x9_FC00, 1),
        (0x9_FC00, 0x10_0000 - 0x9_FC00, 2),
    ];
    if ram_bytes > 0x10_0000 {
        let high_end = ram_bytes.min(mmio_hole);
        if high_end > 0x10_0000 {
            entries.push((0x10_0000, high_end - 0x10_0000, 1));
        }
    }
    if ram_bytes > mmio_hole {
        entries.push((mmio_hole, 0x1_0000_0000 - mmio_hole, 2));
    }
    if ram_bytes > 0x1_0000_0000 {
        entries.push((0x1_0000_0000, ram_bytes - 0x1_0000_0000, 1));
    }
    put_u8(&mut page, 0x1E8, entries.len() as u8); // e820_entries
    for (i, (addr, len, ty)) in entries.iter().enumerate() {
        let off = 0x2D0 + i * 20;
        put_u64(&mut page, off, *addr);
        put_u64(&mut page, off + 8, *len);
        put_u32(&mut page, off + 16, *ty);
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_bzimage() -> Vec<u8> {
        let mut b = vec![0u8; 0x270 + 100_000];
        b[0x1F1] = 31; // setup_sects
        b[0x1FE] = 0x55;
        b[0x1FF] = 0xAA;
        b[0x202..0x206].copy_from_slice(b"HdrS");
        b[0x206..0x208].copy_from_slice(&0x020Du16.to_le_bytes());
        b[0x211] = 0x01;
        b[0x214..0x218].copy_from_slice(&0x10_0000u32.to_le_bytes());
        b[0x22C..0x230].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        b[0x230..0x234].copy_from_slice(&0x20_0000u32.to_le_bytes());
        b[0x234] = 1;
        b[0x238..0x23C].copy_from_slice(&2048u32.to_le_bytes());
        b[0x260..0x264].copy_from_slice(&(8 * 1024 * 1024u32).to_le_bytes());
        b
    }

    #[test]
    fn parse_and_plan() {
        let img = fake_bzimage();
        let h = BzImageHeader::parse(&img).unwrap();
        assert_eq!(h.version, 0x020D);
        assert_eq!(h.pm_offset(), 32 * 512);
        let p = plan(&h, 2 * 1024 * 1024 * 1024, img.len() as u64, 10 * 1024 * 1024, "console=ttyS0").unwrap();
        assert_eq!(p.kernel_addr, 0x10_0000);
        assert!(p.initrd_addr > p.kernel_addr);
        assert_eq!(p.initrd_addr & 0xFFF, 0);
        assert!(plan(&h, 64 * 1024 * 1024, img.len() as u64, 0, &"x".repeat(3000)).is_err());
    }

    #[test]
    fn zero_page_layout() {
        let img = fake_bzimage();
        let h = BzImageHeader::parse(&img).unwrap();
        let ram = 2u64 * 1024 * 1024 * 1024;
        let p = plan(&h, ram, img.len() as u64, 1024 * 1024, "console=ttyS0").unwrap();
        let page = build_zero_page(&img, &h, &p, ram);
        assert_eq!(&page[0x202..0x206], b"HdrS");
        assert!(page[0x1E8] >= 3); // e820 entries
        assert_eq!(u32le(&page, 0x228), CMDLINE_ADDR as u32);
        assert_eq!(u32le(&page, 0x218), p.initrd_addr as u32);
        // third e820 entry: 1 MiB .. RAM usable
        assert_eq!(u64le(&page, 0x2D0 + 40), 0x10_0000);
        assert_eq!(u64le(&page, 0x2D0 + 48), ram - 0x10_0000);
    }

    #[test]
    fn rejects_non_bzimage() {
        assert!(BzImageHeader::parse(&[0u8; 4096]).is_err());
        assert!(BzImageHeader::parse(b"ANDROID!").is_err());
    }
}
