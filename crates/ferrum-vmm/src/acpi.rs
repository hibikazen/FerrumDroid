use ferrum_whpx::{GuestMemory, WhpxError};

pub const RSDP_ADDR: u64 = 0x000E_0000;
pub const XSDT_ADDR: u64 = 0x000E_1000;
pub const MADT_ADDR: u64 = 0x000E_2000;
pub const FADT_ADDR: u64 = 0x000E_3000;
pub const DSDT_ADDR: u64 = 0x000E_4000;

pub const LAPIC_ADDR: u32 = 0xFEE0_0000;
pub const IOAPIC_ADDR: u32 = 0xFEC0_0000;
pub const PM_TMR_PORT: u16 = 0x608;

fn acpi_checksum(data: &[u8]) -> u8 {
    let sum: u8 = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn write_sdt_header(buf: &mut [u8], sig: &[u8; 4], len: u32, rev: u8) {
    buf[0..4].copy_from_slice(sig);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = rev;
    buf[10..16].copy_from_slice(b"FERRUM");
    buf[16..24].copy_from_slice(b"FRMDROID");
    buf[24..28].copy_from_slice(&1u32.to_le_bytes());
    buf[28..32].copy_from_slice(b"RUST");
    buf[32..36].copy_from_slice(&1u32.to_le_bytes());
}

/// Writes minimal ACPI 2.0 tables (RSDP, XSDT, MADT, FADT) into guest RAM.
pub fn setup_acpi_tables(mem: &mut GuestMemory, num_cpus: u8) -> Result<u64, WhpxError> {
    // 1. MADT (APIC)
    // Header (36) + LAPIC_ADDR (4) + Flags (4) + N * LocalApic (8) + IoApic (12) + ISO IRQ0->GSI2 (10)
    let madt_len = 44 + (num_cpus as usize) * 8 + 12 + 10;
    let mut madt = vec![0u8; madt_len];
    write_sdt_header(&mut madt, b"APIC", madt_len as u32, 3);
    madt[36..40].copy_from_slice(&LAPIC_ADDR.to_le_bytes());
    madt[40..44].copy_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT

    let mut off = 44;
    for cpu_id in 0..num_cpus {
        madt[off] = 0; // Type 0: Processor Local APIC
        madt[off + 1] = 8; // Length
        madt[off + 2] = cpu_id; // ACPI Processor ID
        madt[off + 3] = cpu_id; // APIC ID
        madt[off + 4..off + 8].copy_from_slice(&1u32.to_le_bytes()); // Enabled
        off += 8;
    }
    // Type 1: I/O APIC
    madt[off] = 1;
    madt[off + 1] = 12;
    madt[off + 2] = 0; // IOAPIC ID
    madt[off + 4..off + 8].copy_from_slice(&IOAPIC_ADDR.to_le_bytes());
    madt[off + 8..off + 12].copy_from_slice(&0u32.to_le_bytes()); // GSI base 0
    off += 12;

    // Type 2: Interrupt Source Override (IRQ 0 -> GSI 2)
    madt[off] = 2;
    madt[off + 1] = 10;
    madt[off + 2] = 0; // Bus (ISA)
    madt[off + 3] = 0; // Source IRQ 0
    madt[off + 4..off + 8].copy_from_slice(&2u32.to_le_bytes()); // Global System Interrupt 2
    madt[off + 8..off + 10].copy_from_slice(&0u16.to_le_bytes());
    madt[9] = acpi_checksum(&madt);
    mem.write_bytes(MADT_ADDR as usize, &madt)?;

    // 2. DSDT (36-byte empty AML table)
    let mut dsdt = vec![0u8; 36];
    write_sdt_header(&mut dsdt, b"DSDT", 36, 2);
    dsdt[9] = acpi_checksum(&dsdt);
    mem.write_bytes(DSDT_ADDR as usize, &dsdt)?;

    // 3. FADT (FACP) - 244 bytes (ACPI 2.0+)
    let mut fadt = vec![0u8; 244];
    write_sdt_header(&mut fadt, b"FACP", 244, 4);
    fadt[40..44].copy_from_slice(&(DSDT_ADDR as u32).to_le_bytes()); // Dsdt
    // PM_TMR_BLK (offset 76) & PM_TMR_LEN (offset 91) = 4 bytes
    fadt[76..80].copy_from_slice(&(PM_TMR_PORT as u32).to_le_bytes());
    fadt[91] = 4;
    // Hardware-reduced ACPI flag (bit 20) + TMR_VAL_EXT (bit 8, 32-bit PM timer) + PWR_BUTTON (bit 4)
    let flags: u32 = (1 << 20) | (1 << 8) | (1 << 4);
    fadt[112..116].copy_from_slice(&flags.to_le_bytes());
    fadt[140..148].copy_from_slice(&DSDT_ADDR.to_le_bytes()); // X_Dsdt
    // X_PM_TMR_BLK (offset 208, 12-byte Generic Address Structure: System I/O, 32-bit)
    fadt[208] = 1; // AddressSpaceID = SystemIO
    fadt[209] = 32; // BitWidth
    fadt[211] = 3; // AccessSize = DWord
    fadt[212..220].copy_from_slice(&(PM_TMR_PORT as u64).to_le_bytes());
    fadt[9] = acpi_checksum(&fadt);
    mem.write_bytes(FADT_ADDR as usize, &fadt)?;

    // 3. XSDT (Header 36 + 2 * 8-byte pointers)
    let mut xsdt = vec![0u8; 36 + 16];
    write_sdt_header(&mut xsdt, b"XSDT", (36 + 16) as u32, 1);
    xsdt[36..44].copy_from_slice(&MADT_ADDR.to_le_bytes());
    xsdt[44..52].copy_from_slice(&FADT_ADDR.to_le_bytes());
    xsdt[9] = acpi_checksum(&xsdt);
    mem.write_bytes(XSDT_ADDR as usize, &xsdt)?;

    // 4. RSDP (36 bytes for ACPI 2.0+)
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"FERRUM");
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    rsdp[16..20].copy_from_slice(&(XSDT_ADDR as u32).to_le_bytes());
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes()); // Length
    rsdp[24..32].copy_from_slice(&XSDT_ADDR.to_le_bytes()); // XsdtAddress
    rsdp[8] = acpi_checksum(&rsdp[0..20]); // 1.0 checksum
    rsdp[32] = acpi_checksum(&rsdp[0..36]); // Extended checksum
    mem.write_bytes(RSDP_ADDR as usize, &rsdp)?;

    Ok(RSDP_ADDR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_have_valid_checksums() {
        let mut mem = GuestMemory::new(2 * 1024 * 1024).unwrap();
        let rsdp = setup_acpi_tables(&mut mem, 2).unwrap();
        assert_eq!(rsdp, RSDP_ADDR);

        let slice = mem.as_mut_slice();
        assert_eq!(&slice[RSDP_ADDR as usize..RSDP_ADDR as usize + 8], b"RSD PTR ");
        assert_eq!(
            slice[RSDP_ADDR as usize..RSDP_ADDR as usize + 20]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b)),
            0
        );
        assert_eq!(
            slice[RSDP_ADDR as usize..RSDP_ADDR as usize + 36]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b)),
            0
        );
        assert_eq!(&slice[MADT_ADDR as usize..MADT_ADDR as usize + 4], b"APIC");
        assert_eq!(&slice[XSDT_ADDR as usize..XSDT_ADDR as usize + 4], b"XSDT");
    }
}
