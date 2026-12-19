use std::mem::zeroed;

use ferrum_whpx::{sys::*, GuestMemory, Vcpu, WhpxError};
use thiserror::Error;

pub const GDT_ADDR: u64 = 0x1000;
pub const BOOT_PARAMS_ADDR: u64 = 0x7000;
pub const PML4_ADDR: u64 = 0x9000;
pub const PDPT_ADDR: u64 = 0xA000;
pub const PD_BASE_ADDR: u64 = 0xB000;
pub const CMDLINE_ADDR: u64 = 0x20000;
pub const KERNEL_ADDR: u64 = 0x100000;
pub const KERNEL_64BIT_ENTRY: u64 = 0x100200;

const BZIMAGE_MAGIC: u32 = 0x5372_6448; // "HdrS"

#[derive(Debug, Error)]
pub enum LinuxLoadError {
    #[error("bzImage too small ({0} bytes)")]
    ImageTooSmall(usize),
    #[error("Invalid bzImage header magic (expected 0x53726448, got 0x{0:08X})")]
    InvalidMagic(u32),
    #[error("Guest memory error: {0}")]
    Memory(#[from] WhpxError),
}

/// Writes a 64-bit GDT and identity-mapped 4 GiB page tables (2 MiB pages) into guest RAM.
pub fn setup_long_mode_tables(mem: &mut GuestMemory) -> Result<(), WhpxError> {
    // Minimal GDT: 0x00 = Null, 0x08 = 64-bit Code, 0x10 = 64-bit Data
    mem.write_u64(GDT_ADDR as usize, 0)?;
    mem.write_u64(GDT_ADDR as usize + 8, 0x00AF_9A00_0000_FFFF)?;
    mem.write_u64(GDT_ADDR as usize + 16, 0x00CF_9200_0000_FFFF)?;

    // PML4[0] -> PDPT
    mem.write_u64(PML4_ADDR as usize, PDPT_ADDR | 0x03)?;

    // PDPT[0..4] -> 4 Page Directories (covering 4 GiB with 2 MiB huge pages)
    for i in 0..4u64 {
        let pd_addr = PD_BASE_ADDR + i * 0x1000;
        mem.write_u64(PDPT_ADDR as usize + (i as usize) * 8, pd_addr | 0x03)?;
        for j in 0..512u64 {
            let phys = (i * 512 + j) * 0x20_0000;
            mem.write_u64(pd_addr as usize + (j as usize) * 8, phys | 0x83)?;
        }
    }
    Ok(())
}

/// Configures a vCPU for 64-bit Long Mode starting at `entry_rip`.
pub fn setup_64bit_vcpu(vcpu: &Vcpu<'_>, entry_rip: u64, rsi: u64, rsp: u64) -> Result<(), WhpxError> {
    let mut code_seg: WHV_REGISTER_VALUE = unsafe { zeroed() };
    code_seg.Segment.Base = 0;
    code_seg.Segment.Limit = 0xFFFF_FFFF;
    code_seg.Segment.Selector = 0x08;
    code_seg.Segment.Anonymous.Attributes = 0xA09B; // Long mode, Present, Code, Read/Execute

    let mut data_seg: WHV_REGISTER_VALUE = unsafe { zeroed() };
    data_seg.Segment.Base = 0;
    data_seg.Segment.Limit = 0xFFFF_FFFF;
    data_seg.Segment.Selector = 0x10;
    data_seg.Segment.Anonymous.Attributes = 0xC093; // Present, Data, Read/Write

    let mut gdtr: WHV_REGISTER_VALUE = unsafe { zeroed() };
    gdtr.Table.Base = GDT_ADDR;
    gdtr.Table.Limit = 23;

    let mut cr0: WHV_REGISTER_VALUE = unsafe { zeroed() };
    cr0.Reg64 = 0x8005_0033; // PE | MP | ET | NE | WP | PG

    let mut cr3: WHV_REGISTER_VALUE = unsafe { zeroed() };
    cr3.Reg64 = PML4_ADDR;

    let mut cr4: WHV_REGISTER_VALUE = unsafe { zeroed() };
    cr4.Reg64 = 0x20; // PAE

    let mut efer: WHV_REGISTER_VALUE = unsafe { zeroed() };
    efer.Reg64 = 0x500; // LME | LMA

    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rip.Reg64 = entry_rip;

    let mut rflags: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rflags.Reg64 = 0x2;

    let mut rsi_val: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rsi_val.Reg64 = rsi;

    let mut rsp_val: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rsp_val.Reg64 = rsp;

    #[repr(C, align(16))]
    struct AlignedReg(WHV_REGISTER_VALUE);

    let regs = [
        AlignedReg(gdtr),
        AlignedReg(code_seg),
        AlignedReg(data_seg),
        AlignedReg(data_seg),
        AlignedReg(data_seg),
        AlignedReg(cr3),
        AlignedReg(cr4),
        AlignedReg(efer),
        AlignedReg(cr0),
        AlignedReg(rip),
        AlignedReg(rflags),
        AlignedReg(rsi_val),
        AlignedReg(rsp_val),
    ];
    let raw_regs: &[WHV_REGISTER_VALUE] =
        unsafe { std::slice::from_raw_parts(regs.as_ptr() as *const WHV_REGISTER_VALUE, regs.len()) };

    vcpu.set_registers(
        &[
            WHvX64RegisterGdtr,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterSs,
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterCr0,
            WHvX64RegisterRip,
            WHvX64RegisterRflags,
            WHvX64RegisterRsi,
            WHvX64RegisterRsp,
        ],
        raw_regs,
    )
}

/// Loads a Linux `bzImage` (and optional `initrd`) into guest memory using the Linux 64-bit boot protocol.
pub fn load_bzimage(
    mem: &mut GuestMemory,
    bzimage: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<u64, LinuxLoadError> {
    if bzimage.len() < 0x290 {
        return Err(LinuxLoadError::ImageTooSmall(bzimage.len()));
    }

    let magic = u32::from_le_bytes(bzimage[0x202..0x206].try_into().unwrap());
    if magic != BZIMAGE_MAGIC {
        return Err(LinuxLoadError::InvalidMagic(magic));
    }

    let setup_sects = match bzimage[0x1F1] {
        0 => 4usize,
        n => n as usize,
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= bzimage.len() {
        return Err(LinuxLoadError::ImageTooSmall(bzimage.len()));
    }

    // Write kernel command line (null-terminated)
    let mut cmd_bytes = cmdline.as_bytes().to_vec();
    cmd_bytes.push(0);
    mem.write_bytes(CMDLINE_ADDR as usize, &cmd_bytes)?;

    // Build zeroed 4 KiB boot_params and copy setup_header (0x1F1..0x290)
    let mut boot_params = [0u8; 4096];
    boot_params[0x1F1..0x290].copy_from_slice(&bzimage[0x1F1..0x290]);

    // type_of_loader = 0xFF (undefined / custom bootloader)
    boot_params[0x210] = 0xFF;
    // loadflags |= LOADED_HIGH (0x01)
    boot_params[0x211] |= 0x01;
    // acpi_rsdp_addr (offset 0x070 in boot_params)
    boot_params[0x070..0x078].copy_from_slice(&crate::acpi::RSDP_ADDR.to_le_bytes());
    // cmd_line_ptr
    boot_params[0x228..0x22C].copy_from_slice(&(CMDLINE_ADDR as u32).to_le_bytes());

    // Load protected-mode kernel payload at 1 MiB
    let kernel_payload = &bzimage[payload_offset..];
    mem.write_bytes(KERNEL_ADDR as usize, kernel_payload)?;

    // Optional initrd placed safely above decompressed kernel BSS (64 MiB if RAM allows)
    if let Some(rd) = initrd {
        let rd_addr = if mem.size() >= 128 * 1024 * 1024 {
            0x0400_0000u32
        } else {
            ((KERNEL_ADDR as usize + kernel_payload.len() + 0xFFF) & !0xFFF) as u32
        };
        mem.write_bytes(rd_addr as usize, rd)?;
        boot_params[0x218..0x21C].copy_from_slice(&rd_addr.to_le_bytes());
        boot_params[0x21C..0x220].copy_from_slice(&(rd.len() as u32).to_le_bytes());
    }

    // E820 memory map: 2 entries (low 639 KiB + extended RAM from 1 MiB)
    boot_params[0x1E8] = 2; // e820_entries
    write_e820_entry(&mut boot_params, 0, 0, 0x9FC00, 1);
    let high_ram = (mem.size() as u64).saturating_sub(KERNEL_ADDR);
    write_e820_entry(&mut boot_params, 1, KERNEL_ADDR, high_ram, 1);

    mem.write_bytes(BOOT_PARAMS_ADDR as usize, &boot_params)?;
    Ok(KERNEL_64BIT_ENTRY)
}

fn write_e820_entry(boot_params: &mut [u8], idx: usize, addr: u64, size: u64, kind: u32) {
    let base = 0x2D0 + idx * 20;
    boot_params[base..base + 8].copy_from_slice(&addr.to_le_bytes());
    boot_params[base + 8..base + 16].copy_from_slice(&size.to_le_bytes());
    boot_params[base + 16..base + 20].copy_from_slice(&kind.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_bzimage_magic() {
        let mut mem = GuestMemory::new(4 * 1024 * 1024).unwrap();
        let fake = vec![0u8; 4096];
        let err = load_bzimage(&mut mem, &fake, None, "console=ttyS0").unwrap_err();
        assert!(matches!(err, LinuxLoadError::InvalidMagic(0)));
    }

    #[test]
    fn loads_minimal_valid_bzimage_header() {
        let mut mem = GuestMemory::new(4 * 1024 * 1024).unwrap();
        let mut img = vec![0u8; 8192];
        img[0x1F1] = 4; // setup_sects = 4 -> payload at (4+1)*512 = 2560
        img[0x202..0x206].copy_from_slice(&BZIMAGE_MAGIC.to_le_bytes());
        img[2560..2564].copy_from_slice(&[0x90, 0x90, 0x90, 0xF4]);

        let entry = load_bzimage(&mut mem, &img, None, "console=ttyS0 earlyprintk=serial").unwrap();
        assert_eq!(entry, KERNEL_64BIT_ENTRY);

        let slice = mem.as_mut_slice();
        assert_eq!(&slice[KERNEL_ADDR as usize..KERNEL_ADDR as usize + 4], &[0x90, 0x90, 0x90, 0xF4]);
        assert_eq!(slice[BOOT_PARAMS_ADDR as usize + 0x210], 0xFF);
        assert_eq!(slice[BOOT_PARAMS_ADDR as usize + 0x1E8], 2);
    }
}
