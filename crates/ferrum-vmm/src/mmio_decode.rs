use std::mem::zeroed;

use anyhow::Result;
use ferrum_whpx::{sys::*, Vcpu};

use crate::mmio::MmioBus;

const REG_NAMES: [WHV_REGISTER_NAME; 16] = [
    WHvX64RegisterRax,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRbx,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
];

/// Decodes common x86-64 `MOV` MMIO instructions from a WHPX `MemoryAccess` exit
/// and dispatches the read/write to `MmioBus`.
pub fn handle_mmio_exit(vcpu: &Vcpu<'_>, exit: &WHV_RUN_VP_EXIT_CONTEXT, bus: &mut MmioBus) -> Result<()> {
    let mem_acc = unsafe { exit.Anonymous.MemoryAccess };
    let gpa = mem_acc.Gpa;
    let insn = &mem_acc.InstructionBytes[..mem_acc.InstructionByteCount as usize];

    let mut idx = 0usize;
    let mut operand_16 = false;
    let mut rex = 0u8;

    while idx < insn.len() {
        let b = insn[idx];
        if b == 0x66 {
            operand_16 = true;
            idx += 1;
        } else if (0x40..=0x4F).contains(&b) {
            rex = b;
            idx += 1;
        } else {
            break;
        }
    }

    anyhow::ensure!(idx + 2 <= insn.len(), "Truncated MMIO instruction at GPA 0x{gpa:X}");
    let opcode = insn[idx];
    let modrm = insn[idx + 1];
    let rex_r = ((rex >> 2) & 1) as usize;
    let rex_w = (rex & 0x08) != 0;
    let reg = (((modrm >> 3) & 0x07) as usize) | (rex_r << 3);

    let mod_bits = (modrm >> 6) & 0x03;
    let rm = modrm & 0x07;
    let has_sib = mod_bits != 3 && rm == 4;
    let sib_len = usize::from(has_sib);
    let disp_len = match mod_bits {
        0 => {
            if rm == 5 || (has_sib && idx + 2 < insn.len() && (insn[idx + 2] & 0x07) == 5) {
                4
            } else {
                0
            }
        }
        1 => 1,
        2 => 4,
        _ => 0,
    };
    let imm_len = match opcode {
        0xC6 => 1,
        0xC7 => 4,
        _ => 0,
    };
    let decoded_len = (idx + 2 + sib_len + disp_len + imm_len) as u64;
    let next_rip = exit.VpContext.Rip + decoded_len;

    match opcode {
        // MOV r/m8, r8
        0x88 => {
            let val = read_gpr(vcpu, reg)? as u8;
            bus.write(gpa, &[val]);
            set_rip(vcpu, next_rip)?;
        }
        // MOV r/m16/32/64, r16/32/64
        0x89 => {
            let val = read_gpr(vcpu, reg)?;
            if rex_w {
                bus.write(gpa, &val.to_le_bytes());
            } else if operand_16 {
                bus.write(gpa, &(val as u16).to_le_bytes());
            } else {
                bus.write(gpa, &(val as u32).to_le_bytes());
            }
            set_rip(vcpu, next_rip)?;
        }
        // MOV r8, r/m8
        0x8A => {
            let mut buf = [0u8; 1];
            if !bus.read(gpa, &mut buf) {
                buf[0] = 0xFF;
            }
            let old = read_gpr(vcpu, reg)?;
            write_gpr_and_rip(vcpu, reg, (old & !0xFF) | (buf[0] as u64), next_rip)?;
        }
        // MOV r16/32/64, r/m16/32/64
        0x8B => {
            if rex_w {
                let mut buf = [0u8; 8];
                if !bus.read(gpa, &mut buf) {
                    buf.fill(0xFF);
                }
                write_gpr_and_rip(vcpu, reg, u64::from_le_bytes(buf), next_rip)?;
            } else if operand_16 {
                let mut buf = [0u8; 2];
                if !bus.read(gpa, &mut buf) {
                    buf.fill(0xFF);
                }
                let old = read_gpr(vcpu, reg)?;
                let val = u16::from_le_bytes(buf) as u64;
                write_gpr_and_rip(vcpu, reg, (old & !0xFFFF) | val, next_rip)?;
            } else {
                let mut buf = [0u8; 4];
                if !bus.read(gpa, &mut buf) {
                    buf.fill(0xFF);
                }
                // 32-bit MOV zero-extends to 64-bit register
                write_gpr_and_rip(vcpu, reg, u32::from_le_bytes(buf) as u64, next_rip)?;
            }
        }
        // MOV r/m8, imm8
        0xC6 if insn.len() >= decoded_len as usize => {
            let imm_off = (decoded_len as usize) - 1;
            bus.write(gpa, &insn[imm_off..imm_off + 1]);
            set_rip(vcpu, next_rip)?;
        }
        // MOV r/m32, imm32 (imm32 follows ModR/M + optional SIB/disp)
        0xC7 if insn.len() >= decoded_len as usize => {
            let imm_off = (decoded_len as usize) - 4;
            bus.write(gpa, &insn[imm_off..imm_off + 4]);
            set_rip(vcpu, next_rip)?;
        }
        other => {
            anyhow::bail!(
                "Unsupported MMIO opcode 0x{other:02X} at GPA 0x{gpa:X} (RIP=0x{:X})",
                exit.VpContext.Rip
            );
        }
    }

    Ok(())
}

fn read_gpr(vcpu: &Vcpu<'_>, reg_idx: usize) -> Result<u64> {
    let mut out = [unsafe { zeroed::<WHV_REGISTER_VALUE>() }];
    vcpu.get_registers(&[REG_NAMES[reg_idx]], &mut out)?;
    Ok(unsafe { out[0].Reg64 })
}

fn set_rip(vcpu: &Vcpu<'_>, next_rip: u64) -> Result<()> {
    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rip.Reg64 = next_rip;
    vcpu.set_registers(&[WHvX64RegisterRip], &[rip])?;
    Ok(())
}

fn write_gpr_and_rip(vcpu: &Vcpu<'_>, reg_idx: usize, val: u64, next_rip: u64) -> Result<()> {
    let mut reg_val: WHV_REGISTER_VALUE = unsafe { zeroed() };
    reg_val.Reg64 = val;
    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
    rip.Reg64 = next_rip;
    vcpu.set_registers(&[REG_NAMES[reg_idx], WHvX64RegisterRip], &[reg_val, rip])?;
    Ok(())
}
