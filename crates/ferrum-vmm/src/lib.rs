pub mod acpi;
pub mod adb_bridge;
pub mod angle_egl;
pub mod gpu_3d;
pub mod images;
pub mod ioapic;
pub mod linux;
pub mod machine;
pub mod mmio;
pub mod mmio_decode;
pub mod net_stack;
pub mod pic;
pub mod pit_rtc;
pub mod serial;
pub mod virgl_ffi;
pub mod virtio;

use std::io::Write;
use std::mem::zeroed;

use anyhow::Result;
use ferrum_whpx::{sys::*, GuestMemory, Partition, Vcpu};

use crate::mmio::MmioBus;
use crate::pic::Pic8259;
use crate::pit_rtc::PitRtc;
use crate::serial::SerialConsole;

/// Runs a single-vCPU VM exit loop until HLT, handling COM1 serial I/O, MSRs, MMIO, and CPUID.
pub fn run_vcpu_loop<W: Write>(
    vcpu: &Vcpu<'_>,
    serial: &mut SerialConsole<W>,
) -> Result<WHV_RUN_VP_EXIT_REASON> {
    let mut bus = MmioBus::new();
    run_vcpu_loop_with_mmio(vcpu, serial, &mut bus)
}

/// Runs a single-vCPU VM exit loop with an active `MmioBus`.
pub fn run_vcpu_loop_with_mmio<W: Write>(
    vcpu: &Vcpu<'_>,
    serial: &mut SerialConsole<W>,
    mmio_bus: &mut MmioBus,
) -> Result<WHV_RUN_VP_EXIT_REASON> {
    let mut pit_rtc = PitRtc::default();
    let mut pic = Pic8259::default();
    loop {
        mmio_bus.poll();
        let exit = vcpu.run()?;
        #[allow(non_upper_case_globals)]
        match exit.ExitReason {
            WHvRunVpExitReasonX64Halt => return Ok(exit.ExitReason),
            WHvRunVpExitReasonX64IoPortAccess => {
                let io = unsafe { exit.Anonymous.IoPortAccess };
                let port = io.PortNumber;
                let access_u32 = unsafe { io.AccessInfo.AsUINT32 };
                let is_write = (access_u32 & 1) != 0;
                let access_size = ((access_u32 >> 1) & 0x07) as u32;
                let next_rip = exit.VpContext.Rip + insn_len_from_ctx(&exit.VpContext);

                if is_write {
                    if SerialConsole::<W>::is_com1_port(port) {
                        serial.write_port(port, io.Rax as u8);
                    } else if PitRtc::is_port(port) {
                        pit_rtc.write_port(port, io.Rax as u8);
                    } else if Pic8259::is_port(port) {
                        pic.write_port(port, io.Rax as u8);
                    }
                    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rip.Reg64 = next_rip;
                    vcpu.set_registers(&[WHvX64RegisterRip], &[rip])?;
                } else {
                    let val: u64 = if port == crate::acpi::PM_TMR_PORT {
                        pit_rtc.read_pm_timer() as u64
                    } else if SerialConsole::<W>::is_com1_port(port) {
                        serial.read_port(port) as u64
                    } else if PitRtc::is_port(port) {
                        pit_rtc.read_port(port) as u64
                    } else if Pic8259::is_port(port) {
                        pic.read_port(port) as u64
                    } else if (0xCF8..=0xCFF).contains(&port) {
                        // PCI config space: no PCI bus present yet
                        0xFFFF_FFFF
                    } else {
                        0xFF
                    };
                    let mut rax: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rax.Reg64 = match access_size {
                        1 => (io.Rax & !0xFF) | (val & 0xFF),
                        2 => (io.Rax & !0xFFFF) | (val & 0xFFFF),
                        _ => val & 0xFFFF_FFFF, // 32-bit IN zero-extends to 64-bit RAX
                    };
                    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rip.Reg64 = next_rip;
                    vcpu.set_registers(&[WHvX64RegisterRax, WHvX64RegisterRip], &[rax, rip])?;
                }
            }
            WHvRunVpExitReasonX64MsrAccess => {
                let msr = unsafe { exit.Anonymous.MsrAccess };
                let is_write = unsafe { (msr.AccessInfo.AsUINT32 & 1) != 0 };
                let next_rip = exit.VpContext.Rip + insn_len_from_ctx(&exit.VpContext);
                if is_write {
                    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rip.Reg64 = next_rip;
                    vcpu.set_registers(&[WHvX64RegisterRip], &[rip])?;
                } else {
                    // Return 0 in EDX:EAX for unhandled RDMSR
                    let mut rax: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rax.Reg64 = 0;
                    let mut rdx: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rdx.Reg64 = 0;
                    let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
                    rip.Reg64 = next_rip;
                    vcpu.set_registers(
                        &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
                        &[rax, rdx, rip],
                    )?;
                }
            }
            WHvRunVpExitReasonX64Cpuid => {
                let cpuid = unsafe { exit.Anonymous.CpuidAccess };
                let mut regs: [WHV_REGISTER_VALUE; 5] = unsafe { zeroed() };
                regs[0].Reg64 = cpuid.DefaultResultRax;
                regs[1].Reg64 = cpuid.DefaultResultRbx;
                regs[2].Reg64 = cpuid.DefaultResultRcx;
                regs[3].Reg64 = cpuid.DefaultResultRdx;
                regs[4].Reg64 = exit.VpContext.Rip + insn_len_from_ctx(&exit.VpContext);
                vcpu.set_registers(
                    &[
                        WHvX64RegisterRax,
                        WHvX64RegisterRbx,
                        WHvX64RegisterRcx,
                        WHvX64RegisterRdx,
                        WHvX64RegisterRip,
                    ],
                    &regs,
                )?;
            }
            WHvRunVpExitReasonMemoryAccess => {
                mmio_decode::handle_mmio_exit(vcpu, &exit, mmio_bus)?;
            }
            other => {
                anyhow::bail!(
                    "Unhandled VM exit reason: {other} at RIP=0x{:X}",
                    exit.VpContext.Rip
                );
            }
        }
    }
}

fn insn_len_from_ctx(ctx: &WHV_VP_EXIT_CONTEXT) -> u64 {
    // In windows-sys WHV_VP_EXIT_CONTEXT, _bitfield low 4 bits = InstructionLength.
    (ctx._bitfield & 0x0F) as u64
}

/// Convenience helper to create a WHPX partition, map RAM, and set up 64-bit Long Mode tables.
pub fn create_64bit_vm(ram_bytes: usize) -> Result<(Partition, GuestMemory)> {
    create_64bit_vm_with_apic(ram_bytes, false)
}

/// Same as `create_64bit_vm`, with optional in-kernel WHPX xAPIC emulation (recommended for Linux guests).
pub fn create_64bit_vm_with_apic(
    ram_bytes: usize,
    enable_xapic: bool,
) -> Result<(Partition, GuestMemory)> {
    let partition = Partition::new_with_apic(1, enable_xapic)?;
    let mut mem = GuestMemory::new(ram_bytes)?;
    linux::setup_long_mode_tables(&mut mem)?;
    partition.map_gpa_range(0x0, &mem)?;
    Ok((partition, mem))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_mode_serial_console_smoke_test() {
        let (partition, mut mem) = create_64bit_vm(2 * 1024 * 1024).unwrap();

        // 64-bit guest code at 0x100000:
        // Writes "FerrumDroid!\n" to COM1 (0x3F8) after polling LSR (0x3FD), then HLT.
        let msg = b"FerrumDroid!\n";
        let mut code = Vec::new();
        // mov dx, 0x3FD (LSR)
        code.extend_from_slice(&[0x66, 0xBA, 0xFD, 0x03]);
        // in al, dx (just to verify IN exit + LSR == 0x60)
        code.push(0xEC);
        // mov dx, 0x3F8 (THR)
        code.extend_from_slice(&[0x66, 0xBA, 0xF8, 0x03]);
        for &b in msg {
            // mov al, b
            code.extend_from_slice(&[0xB0, b]);
            // out dx, al
            code.push(0xEE);
        }
        // hlt
        code.push(0xF4);

        mem.write_bytes(linux::KERNEL_ADDR as usize, &code).unwrap();

        let vcpu = partition.create_vcpu(0).unwrap();
        linux::setup_64bit_vcpu(&vcpu, linux::KERNEL_ADDR, 0, 0x80000).unwrap();

        let mut serial = SerialConsole::new(Vec::<u8>::new());
        let reason = run_vcpu_loop(&vcpu, &mut serial).unwrap();
        assert_eq!(reason, WHvRunVpExitReasonX64Halt);

        let output = String::from_utf8(serial.into_inner()).unwrap();
        assert_eq!(output, "FerrumDroid!\n");
    }

    #[test]
    fn cpuid_and_legacy_io_test() {
        let (partition, mut mem) = create_64bit_vm(2 * 1024 * 1024).unwrap();

        // xor eax, eax (31 C0); cpuid (0F A2); in al, 0x61 (E4 61); hlt (F4)
        let code: &[u8] = &[0x31, 0xC0, 0x0F, 0xA2, 0xE4, 0x61, 0xF4];
        mem.write_bytes(linux::KERNEL_ADDR as usize, code).unwrap();

        let vcpu = partition.create_vcpu(0).unwrap();
        linux::setup_64bit_vcpu(&vcpu, linux::KERNEL_ADDR, 0, 0x80000).unwrap();

        let mut serial = SerialConsole::new(Vec::<u8>::new());
        let reason = run_vcpu_loop(&vcpu, &mut serial).unwrap();
        assert_eq!(reason, WHvRunVpExitReasonX64Halt);

        let mut rax = [unsafe { zeroed::<WHV_REGISTER_VALUE>() }];
        vcpu.get_registers(&[WHvX64RegisterRax], &mut rax).unwrap();
        assert_eq!(unsafe { rax[0].Reg64 } & 0x20, 0x20);
    }

    #[test]
    fn xapic_partition_and_interrupt_request_test() {
        let (partition, _mem) = create_64bit_vm_with_apic(2 * 1024 * 1024, true).unwrap();
        let _vcpu = partition.create_vcpu(0).unwrap();
        partition.request_interrupt(0x30).unwrap();
    }

    #[test]
    fn mmio_exit_executes_mov_against_bus_test() {
        use std::sync::{Arc, Mutex};

        struct TestReg(Arc<Mutex<u32>>);
        impl mmio::MmioDevice for TestReg {
            fn read(&mut self, offset: u64, data: &mut [u8]) {
                if offset == 0 && data.len() == 4 {
                    data.copy_from_slice(&self.0.lock().unwrap().to_le_bytes());
                }
            }
            fn write(&mut self, offset: u64, data: &[u8]) {
                if offset == 0 && data.len() == 4 {
                    *self.0.lock().unwrap() = u32::from_le_bytes(data.try_into().unwrap());
                }
            }
        }

        let (partition, mut mem) = create_64bit_vm(2 * 1024 * 1024).unwrap();
        let reg_val = Arc::new(Mutex::new(0u32));
        let mut bus = MmioBus::new();
        bus.register(0xD000_0000, 0x1000, Box::new(TestReg(reg_val.clone())));

        // 64-bit guest code:
        // mov edi, 0xD0000000  (BF 00 00 00 D0)
        // mov eax, 0x12345678  (B8 78 56 34 12)
        // mov [rdi], eax       (89 07)
        // xor eax, eax         (31 C0)
        // mov eax, [rdi]       (8B 07)
        // hlt                  (F4)
        let code: &[u8] = &[
            0xBF, 0x00, 0x00, 0x00, 0xD0,
            0xB8, 0x78, 0x56, 0x34, 0x12,
            0x89, 0x07,
            0x31, 0xC0,
            0x8B, 0x07,
            0xF4,
        ];
        mem.write_bytes(linux::KERNEL_ADDR as usize, code).unwrap();

        let vcpu = partition.create_vcpu(0).unwrap();
        linux::setup_64bit_vcpu(&vcpu, linux::KERNEL_ADDR, 0, 0x80000).unwrap();

        let mut serial = SerialConsole::new(Vec::<u8>::new());
        let reason = run_vcpu_loop_with_mmio(&vcpu, &mut serial, &mut bus).unwrap();
        assert_eq!(reason, WHvRunVpExitReasonX64Halt);
        assert_eq!(*reg_val.lock().unwrap(), 0x1234_5678);

        let mut rax = [unsafe { zeroed::<WHV_REGISTER_VALUE>() }];
        vcpu.get_registers(&[WHvX64RegisterRax], &mut rax).unwrap();
        assert_eq!(unsafe { rax[0].Reg64 }, 0x1234_5678);
    }
}
