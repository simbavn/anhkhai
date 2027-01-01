//! Minimal ACPI + Intel MP tables for the guest, generated in Rust.
//!
//! Layout in guest RAM (all inside the reserved 0xE0000..0x100000 area
//! that the kernel scans for the RSDP):
//!   0xE0000 RSDP        0xE1000 XSDT      0xE2000 FADT
//!   0xE3000 MADT        0xE4000 DSDT      0xE8000 MP config table
//!   0xF0000 MP floating pointer
//!
//! DSDT declares the PCI host bridge (PNP0A03) with a _PRT that routes
//! slot 1 INTA (virtio-blk) to GSI 11, matching the interrupt line in
//! the device's PCI config space and the KVM_IRQ_LINE we pulse.

pub const RSDP_ADDR: u64 = 0xE_0000;
pub const XSDT_ADDR: u64 = 0xE_1000;
pub const FADT_ADDR: u64 = 0xE_2000;
pub const MADT_ADDR: u64 = 0xE_3000;
pub const DSDT_ADDR: u64 = 0xE_4000;
pub const MP_CONFIG_ADDR: u64 = 0xE_8000;
pub const MP_FLOAT_ADDR: u64 = 0xF_0000;

pub const LAPIC_ADDR: u32 = 0xFEE0_0000;
pub const IOAPIC_ADDR: u32 = 0xFEC0_0000;
pub const VIRTIO_BLK_GSI: u32 = 11;

fn checksum(bytes: &[u8]) -> u8 {
    (0u8).wrapping_sub(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)))
}

fn sdt_header(signature: &[u8; 4], length: u32, revision: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(36);
    h.extend_from_slice(signature);
    h.extend_from_slice(&length.to_le_bytes());
    h.push(revision);
    h.push(0); // checksum placeholder
    h.extend_from_slice(b"RUSTVM"); // OEMID
    h.extend_from_slice(b"ANDRDEMU"); // OEM table id
    h.extend_from_slice(&1u32.to_le_bytes()); // OEM revision
    h.extend_from_slice(b"RUST"); // creator id
    h.extend_from_slice(&1u32.to_le_bytes()); // creator revision
    h
}

fn finish_table(mut table: Vec<u8>) -> Vec<u8> {
    table[9] = 0;
    table[9] = checksum(&table);
    table
}

pub fn build_rsdp() -> Vec<u8> {
    let mut r = Vec::with_capacity(36);
    r.extend_from_slice(b"RSD PTR ");
    r.push(0); // checksum (first 20 bytes)
    r.extend_from_slice(b"RUSTVM"); // OEMID
    r.push(2); // revision: ACPI 2.0+
    r.extend_from_slice(&0u32.to_le_bytes()); // RSDT address (unused, use XSDT)
    r.extend_from_slice(&36u32.to_le_bytes()); // length
    r.extend_from_slice(&XSDT_ADDR.to_le_bytes()); // XSDT address
    r.push(0); // extended checksum placeholder
    r.extend_from_slice(&[0, 0, 0]); // reserved
    r[8] = checksum(&r[..20]);
    r[32] = checksum(&r);
    r
}

pub fn build_xsdt() -> Vec<u8> {
    let entries = [FADT_ADDR, MADT_ADDR];
    let length = 36 + entries.len() as u32 * 8;
    let mut t = sdt_header(b"XSDT", length, 1);
    for e in entries {
        t.extend_from_slice(&e.to_le_bytes());
    }
    finish_table(t)
}

pub fn build_fadt() -> Vec<u8> {
    // FADT revision 6, 276 bytes. Only fields a minimal guest needs:
    // DSDT pointer (32-bit at 40, 64-bit X_DSDT at 140), preferred PM
    // profile, SCI interrupt, PM timer block, flags (reset + HW-reduced
    // left off so the kernel uses the legacy path we model).
    let mut t = sdt_header(b"FACP", 276, 6);
    t.resize(276, 0);
    let put32 = |t: &mut Vec<u8>, off: usize, v: u32| {
        t[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    let put64 = |t: &mut Vec<u8>, off: usize, v: u64| {
        t[off..off + 8].copy_from_slice(&v.to_le_bytes());
    };
    put32(&mut t, 36, 0); // FIRMWARE_CTRL
    put32(&mut t, 40, DSDT_ADDR as u32); // DSDT
    t[45] = 1; // preferred PM profile: desktop
    put32(&mut t, 46, 9); // SCI_INT (u16 at 46) — value fits
    // HW-reduced ACPI: no SMI_CMD / ACPI_ENABLE handshake, no PM1
    // blocks; kernel enables ACPI interpreter directly for _PRT/_CRS.
    put32(&mut t, 48, 0); // SMI_CMD unused
    t[52] = 0; // ACPI_ENABLE unused
    t[53] = 0; // ACPI_DISABLE unused
    put32(&mut t, 76, 0x408); // PM_TMR_BLK
    t[91] = 4; // PM_TMR_LEN
    put32(&mut t, 112, 0x0010_0001); // flags: WBINVD | HW_REDUCED_ACPI (bit 20)
    put64(&mut t, 140, DSDT_ADDR); // X_DSDT
    // X_PM_TMR_BLK generic address structure at 208: system I/O, 32-bit
    t[208] = 1; // address space: system I/O
    t[209] = 32; // bit width
    put64(&mut t, 212, 0x408);
    finish_table(t)
}

pub fn build_madt(cpus: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes()); // flags: PCAT_COMPAT
    for id in 0..cpus.max(1) {
        // Processor Local APIC entry
        body.push(0); // type
        body.push(8); // length
        body.push(id as u8); // ACPI processor id
        body.push(id as u8); // APIC id
        body.extend_from_slice(&1u32.to_le_bytes()); // enabled
    }
    // I/O APIC entry
    body.push(1);
    body.push(12);
    body.push(0); // IOAPIC id
    body.push(0); // reserved
    body.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // GSI base
    // Interrupt source override: IRQ0 (timer) -> GSI2, active high, edge
    body.push(2);
    body.push(10);
    body.push(0); // bus ISA
    body.push(0); // source IRQ0
    body.extend_from_slice(&2u32.to_le_bytes()); // GSI 2
    body.extend_from_slice(&0u16.to_le_bytes()); // flags: conforming
    // Local APIC NMI: LINT1, active high
    body.push(4);
    body.push(6);
    body.push(0xFF); // all processors
    body.extend_from_slice(&5u16.to_le_bytes()); // flags: active high
    body.push(1); // LINT1

    let length = 36 + body.len() as u32;
    let mut t = sdt_header(b"APIC", length, 5);
    t.extend_from_slice(&body);
    finish_table(t)
}

// --- Minimal AML for the DSDT ---------------------------------------------
// Scope(\_SB) { Device(PCI0) { Name(_HID,"PNP0A03") Name(_ADR,0)
//   Name(_PRT, Package(){ Package(){0x0001FFFF,0,0,11} }) } }

fn aml_pkg_len(len: usize) -> Vec<u8> {
    // AML PkgLength: top 2 bits of first byte = follow-byte count,
    // low 4 bits = least significant nibble of the length, each
    // follow byte carries the next 8 bits.
    if len < 64 {
        vec![len as u8]
    } else if len < 4096 {
        vec![0x40 | (len as u8 & 0x0F), (len >> 4) as u8]
    } else if len < 1_048_576 {
        vec![
            0x80 | (len as u8 & 0x0F),
            (len >> 4) as u8,
            (len >> 12) as u8,
        ]
    } else {
        vec![
            0xC0 | (len as u8 & 0x0F),
            (len >> 4) as u8,
            (len >> 12) as u8,
            (len >> 20) as u8,
        ]
    }
}

fn aml_package(elements: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![elements.len() as u8]; // NumElements
    for e in elements {
        body.extend_from_slice(e);
    }
    let mut out = vec![0x12]; // PackageOp
    out.extend_from_slice(&aml_pkg_len(body.len() + aml_pkg_len(body.len() + 1).len()));
    out.extend_from_slice(&body);
    out
}

fn aml_int(v: u64) -> Vec<u8> {
    match v {
        0 => vec![0x00],       // ZeroOp
        1 => vec![0x01],       // OneOp
        0xFF => vec![0xFF],    // OnesOp
        v if v <= 0xFF => vec![0x0A, v as u8],
        v if v <= 0xFFFF => {
            let mut o = vec![0x0B];
            o.extend_from_slice(&(v as u16).to_le_bytes());
            o
        }
        v if v <= 0xFFFF_FFFF => {
            let mut o = vec![0x0C];
            o.extend_from_slice(&(v as u32).to_le_bytes());
            o
        }
        v => {
            let mut o = vec![0x0E];
            o.extend_from_slice(&v.to_le_bytes());
            o
        }
    }
}

fn aml_name(name: &[u8; 4], value: &[u8]) -> Vec<u8> {
    let mut o = vec![0x08]; // NameOp
    o.extend_from_slice(name);
    o.extend_from_slice(value);
    o
}

fn aml_string(s: &str) -> Vec<u8> {
    let mut o = vec![0x0D];
    o.extend_from_slice(s.as_bytes());
    o.push(0);
    o
}

fn aml_buffer(data: &[u8]) -> Vec<u8> {
    let mut body = aml_int(data.len() as u64);
    body.extend_from_slice(data);
    let mut out = vec![0x11]; // BufferOp
    out.extend_from_slice(&aml_pkg_len(body.len() + aml_pkg_len(body.len() + 1).len()));
    out.extend_from_slice(&body);
    out
}

fn crs_resources() -> Vec<u8> {
    let mut r = Vec::new();
    // WordBusNumber: bus 0..0
    r.push(0x88);
    r.extend_from_slice(&13u16.to_le_bytes());
    r.push(2); // resource type: bus number
    r.push(0x0C); // general flags: min/max fixed
    r.push(0); // type-specific flags (missing byte broke _CRS parse)
    r.extend_from_slice(&0u16.to_le_bytes()); // granularity
    r.extend_from_slice(&0u16.to_le_bytes()); // min bus
    r.extend_from_slice(&0u16.to_le_bytes()); // max bus
    r.extend_from_slice(&0u16.to_le_bytes()); // translation
    r.extend_from_slice(&1u16.to_le_bytes()); // length
    // DWordIO: 0x1000..0xFFFF (legacy virtio I/O BARs live at 0xC000+)
    r.push(0x87);
    r.extend_from_slice(&23u16.to_le_bytes());
    r.push(1); // resource type: I/O
    r.push(0x0C);
    r.push(0x03); // type-specific: whole range decode
    r.extend_from_slice(&0u32.to_le_bytes());
    r.extend_from_slice(&0x1000u32.to_le_bytes());
    r.extend_from_slice(&0xFFFFu32.to_le_bytes());
    r.extend_from_slice(&0u32.to_le_bytes());
    r.extend_from_slice(&0xF000u32.to_le_bytes());
    // DWordMemory: 0xE0000000..0xEFFFFFFF, avoiding IOAPIC/LAPIC/TSS
    r.push(0x87);
    r.extend_from_slice(&23u16.to_le_bytes());
    r.push(0); // resource type: memory
    r.push(0x0C);
    r.push(0x01); // type-specific: writable
    r.extend_from_slice(&0u32.to_le_bytes());
    r.extend_from_slice(&0xE000_0000u32.to_le_bytes());
    r.extend_from_slice(&0xEFFF_FFFFu32.to_le_bytes());
    r.extend_from_slice(&0u32.to_le_bytes());
    r.extend_from_slice(&0x1000_0000u32.to_le_bytes());
    // End tag
    r.push(0x79);
    r.push(0);
    r
}

fn aml_method(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    // MethodOp, PkgLength, NameString, MethodFlags(0 args), body
    let mut inner = Vec::new();
    inner.extend_from_slice(name);
    inner.push(0);
    inner.extend_from_slice(body);
    let mut out = vec![0x14];
    out.extend_from_slice(&aml_pkg_len(inner.len() + aml_pkg_len(inner.len() + 1).len()));
    out.extend_from_slice(&inner);
    out
}

fn aml_return(value: &[u8]) -> Vec<u8> {
    let mut o = vec![0xA4];
    o.extend_from_slice(value);
    o
}

pub fn build_dsdt() -> Vec<u8> {
    // _PRT: one route — PCI slot 1 (address 0x0001FFFF), pin INTA (0),
    // no link device (0), GSI 11.
    let route = |slot: u64, gsi: u32| {
        aml_package(&[
            aml_int((slot << 16) | 0xFFFF),
            aml_int(0),
            aml_int(0),
            aml_int(gsi as u64),
        ])
    };
    // slot 1 virtio-blk -> GSI 11, slot 2 virtio-net -> GSI 10
    let prt = aml_package(&[route(1, VIRTIO_BLK_GSI), route(2, 6), route(3, 7), route(6, 8), route(7, 10), route(8, 12), route(9, 5), route(10, 15), route(11, 3), route(12, 14)]);

    let mut device_body = Vec::new();
    device_body.extend_from_slice(b"PCI0");
    device_body.extend_from_slice(&aml_name(b"_HID", &aml_string("PNP0A03")));
    device_body.extend_from_slice(&aml_name(b"_CID", &aml_string("PNP0A08")));
    device_body.extend_from_slice(&aml_method(b"_STA", &aml_return(&aml_int(0x0F))));
    device_body.extend_from_slice(&aml_name(b"_ADR", &aml_int(0)));
    device_body.extend_from_slice(&aml_name(b"_BBN", &aml_int(0)));
    device_body.extend_from_slice(&aml_name(b"_SEG", &aml_int(0)));
    device_body.extend_from_slice(&aml_name(b"_CRS", &aml_buffer(&crs_resources())));
    device_body.extend_from_slice(&aml_method(b"_PRT", &aml_return(&prt)));

    let mut device = vec![0x5B, 0x82]; // DeviceOp (ext)
    device.extend_from_slice(&aml_pkg_len(
        device_body.len() + aml_pkg_len(device_body.len() + 1).len(),
    ));
    device.extend_from_slice(&device_body);

    let mut scope_body = vec![0x5C]; // root prefix '\'
    scope_body.extend_from_slice(b"_SB_");
    scope_body.extend_from_slice(&device);

    let mut aml = vec![0x10]; // ScopeOp
    aml.extend_from_slice(&aml_pkg_len(
        scope_body.len() + aml_pkg_len(scope_body.len() + 1).len(),
    ));
    aml.extend_from_slice(&scope_body);

    let length = 36 + aml.len() as u32;
    let mut t = sdt_header(b"DSDT", length, 2);
    t.extend_from_slice(&aml);
    finish_table(t)
}

// --- Intel MP table ---------------------------------------------------------

pub fn build_mp_float() -> Vec<u8> {
    let mut t = Vec::with_capacity(16);
    t.extend_from_slice(b"_MP_");
    t.extend_from_slice(&(MP_CONFIG_ADDR as u32).to_le_bytes());
    t.push(1); // length in 16-byte units
    t.push(4); // spec revision 1.4
    t.push(0); // checksum placeholder
    t.push(0); // feature byte 1: config table present
    t.extend_from_slice(&[0, 0, 0, 0]); // feature bytes 2-5
    t[10] = checksum(&t);
    t
}

pub fn build_mp_config(cpus: u32) -> Vec<u8> {
    let mut entries = Vec::new();
    let mut count = 0u16;
    for id in 0..cpus.max(1) {
        // Processor entry (20 bytes)
        entries.push(0); // type
        entries.push(id as u8); // LAPIC id
        entries.push(0x14); // LAPIC version
        entries.push(if id == 0 { 0x03 } else { 0x01 }); // enabled | BSP
        entries.extend_from_slice(&0x0006_0F00u32.to_le_bytes()); // signature
        entries.extend_from_slice(&0x0000_0BFFu32.to_le_bytes()); // feature flags
        entries.extend_from_slice(&[0; 8]);
        count += 1;
    }
    // Bus entries: 0 = PCI, 1 = ISA
    for (id, name) in [(0u8, b"PCI   "), (1u8, b"ISA   ")] {
        entries.push(1);
        entries.push(id);
        entries.extend_from_slice(name);
        count += 1;
    }
    // IOAPIC entry
    entries.push(2);
    entries.push(0); // id
    entries.push(0x11); // version
    entries.push(1); // enabled
    entries.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());
    count += 1;
    // I/O interrupt assignment: PCI slot 1 INTA -> IOAPIC pin 11.
    // source bus IRQ: bits 0-1 pin, bits 2-6 device.
    entries.push(3);
    entries.push(0); // INT
    entries.extend_from_slice(&0x000Fu16.to_le_bytes()); // PCI INTx: active low, level
    entries.push(0); // source bus PCI
    entries.push((1 << 2) | 0); // device 1, INTA
    entries.push(0); // dest IOAPIC id
    entries.push(VIRTIO_BLK_GSI as u8); // dest pin
    count += 1;
    // PCI slot 3 INTA -> pin 12 (virtio-gpu), slot 4 INTA -> pin 5 (virtio-input)
    for (slot, pin) in [(2u8, 6u8), (3, 7), (6, 8), (7, 10), (8, 12), (9, 5), (10, 15), (11, 3), (12, 14)] {
        entries.push(3);
        entries.push(0);
        entries.extend_from_slice(&0x000Fu16.to_le_bytes());
        entries.push(0);
        entries.push(slot << 2);
        entries.push(0);
        entries.push(pin);
        count += 1;
    }
    // I/O interrupt assignment: ISA IRQ0 timer -> pin 2
    entries.push(3);
    entries.push(0);
    entries.extend_from_slice(&0u16.to_le_bytes());
    entries.push(1); // ISA
    entries.push(0); // IRQ0
    entries.push(0);
    entries.push(2);
    count += 1;
    // Local interrupt assignments: ExtINT on LINT0, NMI on LINT1
    for (ty, lint) in [(3u8, 0u8), (1u8, 1u8)] {
        entries.push(4);
        entries.push(ty);
        entries.extend_from_slice(&0x000Du16.to_le_bytes());
        entries.push(1); // ISA
        entries.push(0);
        entries.push(0xFF); // all LAPICs
        entries.push(lint);
        count += 1;
    }

    let base_len = 44 + entries.len();
    let mut t = Vec::with_capacity(base_len);
    t.extend_from_slice(b"PCMP");
    t.extend_from_slice(&(base_len as u16).to_le_bytes());
    t.push(4); // spec revision 1.4
    t.push(0); // checksum placeholder
    t.extend_from_slice(b"RUSTVM  "); // OEM id (8)
    t.extend_from_slice(b"ANDRDEMU    "); // product id (12)
    t.extend_from_slice(&0u32.to_le_bytes()); // OEM table pointer
    t.extend_from_slice(&0u16.to_le_bytes()); // OEM table size
    t.extend_from_slice(&count.to_le_bytes()); // entry count
    t.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    t.extend_from_slice(&0u16.to_le_bytes()); // extended table length
    t.push(0); // extended checksum
    t.push(0); // reserved
    t.extend_from_slice(&entries);
    t[7] = checksum(&t);
    t
}

/// All tables with their guest addresses, ready to load into guest RAM.
pub fn all_tables(cpus: u32) -> Vec<(u64, &'static str, Vec<u8>)> {
    vec![
        (RSDP_ADDR, "RSDP", build_rsdp()),
        (XSDT_ADDR, "XSDT", build_xsdt()),
        (FADT_ADDR, "FADT", build_fadt()),
        (MADT_ADDR, "MADT", build_madt(cpus)),
        (DSDT_ADDR, "DSDT", build_dsdt()),
        (MP_CONFIG_ADDR, "MP config", build_mp_config(cpus)),
        (MP_FLOAT_ADDR, "MP float", build_mp_float()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum_zero(b: &[u8]) -> bool {
        b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0
    }

    #[test]
    fn table_checksums_and_signatures() {
        for (addr, name, table) in all_tables(2) {
            assert!(addr >= 0xE_0000 && addr < 0x10_0000, "{name} addr");
            match name {
                "RSDP" => {
                    assert_eq!(&table[..8], b"RSD PTR ");
                    assert!(sum_zero(&table[..20]));
                    assert!(sum_zero(&table));
                    assert_eq!(table[15], 2);
                }
                "MP float" => {
                    assert_eq!(&table[..4], b"_MP_");
                    assert_eq!(table.len(), 16);
                    assert!(sum_zero(&table));
                }
                "MP config" => {
                    assert_eq!(&table[..4], b"PCMP");
                    assert!(sum_zero(&table));
                }
                _ => {
                    assert!(sum_zero(&table), "{name} checksum");
                    let len = u32::from_le_bytes(table[4..8].try_into().unwrap());
                    assert_eq!(len as usize, table.len(), "{name} length");
                }
            }
        }
    }

    #[test]
    fn xsdt_points_at_fadt_and_madt() {
        let xsdt = build_xsdt();
        let e0 = u64::from_le_bytes(xsdt[36..44].try_into().unwrap());
        let e1 = u64::from_le_bytes(xsdt[44..52].try_into().unwrap());
        assert_eq!(e0, FADT_ADDR);
        assert_eq!(e1, MADT_ADDR);
        let fadt = build_fadt();
        let dsdt = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
        assert_eq!(dsdt, DSDT_ADDR);
    }

    #[test]
    fn madt_entries() {
        let madt = build_madt(2);
        assert_eq!(&madt[..4], b"APIC");
        assert_eq!(
            u32::from_le_bytes(madt[36..40].try_into().unwrap()),
            LAPIC_ADDR
        );
        // Walk entries after the 44-byte MADT header area.
        let mut i = 44;
        let mut types = Vec::new();
        while i + 2 <= madt.len() {
            types.push(madt[i]);
            i += madt[i + 1] as usize;
        }
        assert_eq!(i, madt.len());
        assert_eq!(types, vec![0, 0, 1, 2, 4]); // 2x LAPIC, IOAPIC, override, NMI
    }

    #[test]
    fn dsdt_declares_pci_bridge_and_prt() {
        let dsdt = build_dsdt();
        assert_eq!(&dsdt[..4], b"DSDT");
        let body = &dsdt[36..];
        for needle in [&b"PNP0A03"[..], b"_PRT", b"PCI0", b"_SB_"] {
            assert!(
                body.windows(needle.len()).any(|w| w == needle),
                "DSDT missing {:?}",
                String::from_utf8_lossy(needle)
            );
        }
        // GSI 11 appears as a byte-constant in the _PRT route package.
        assert!(body.windows(2).any(|w| w == [0x0A, 11]));
    }

    #[test]
    fn mp_config_irq_routing() {
        let mp = build_mp_config(2);
        let count = u16::from_le_bytes(mp[34..36].try_into().unwrap());
        assert_eq!(count, 18);
        // Find the PCI interrupt assignment: type 3, source bus 0, pin 11.
        let mut found = false;
        let mut i = 44;
        while i < mp.len() {
            let ty = mp[i];
            let len = match ty {
                0 => 20,
                _ => 8,
            };
            if ty == 3 && mp[i + 4] == 0 && mp[i + 7] == VIRTIO_BLK_GSI as u8 {
                assert_eq!(mp[i + 5], 1 << 2); // device 1 INTA
                found = true;
            }
            i += len;
        }
        assert!(found);
    }
}
