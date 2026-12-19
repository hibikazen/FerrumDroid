use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use thiserror::Error;
pub use windows_sys::Win32::System::Hypervisor as sys;
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};

#[derive(Debug, Error)]
pub enum WhpxError {
    #[error("WHPX API call `{op}` failed with HRESULT 0x{hr:08X}")]
    HResult { op: &'static str, hr: u32 },
    #[error("Failed to allocate guest memory ({size} bytes)")]
    MemoryAlloc { size: usize },
    #[error("Guest memory access out of bounds: offset 0x{offset:X}, len {len}, total {total}")]
    OutOfBounds {
        offset: usize,
        len: usize,
        total: usize,
    },
}

type Result<T> = std::result::Result<T, WhpxError>;

fn check_hr(op: &'static str, hr: i32) -> Result<()> {
    if hr < 0 {
        Err(WhpxError::HResult {
            op,
            hr: hr as u32,
        })
    } else {
        Ok(())
    }
}

/// Checks whether Windows Hypervisor Platform (WHPX) is present and enabled.
pub fn is_hypervisor_present() -> Result<bool> {
    let mut cap: WHV_CAPABILITY = unsafe { zeroed() };
    let mut written: u32 = 0;
    let hr = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeHypervisorPresent,
            &mut cap as *mut _ as *mut c_void,
            size_of::<WHV_CAPABILITY>() as u32,
            &mut written,
        )
    };
    check_hr("WHvGetCapability(HypervisorPresent)", hr)?;
    Ok(unsafe { cap.HypervisorPresent } != 0)
}

/// Owned guest RAM region allocated with `VirtualAlloc`.
pub struct GuestMemory {
    ptr: *mut c_void,
    size: usize,
}

unsafe impl Send for GuestMemory {}

impl GuestMemory {
    pub fn new(size: usize) -> Result<Self> {
        let ptr = unsafe { VirtualAlloc(null_mut(), size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if ptr.is_null() {
            return Err(WhpxError::MemoryAlloc { size });
        }
        Ok(Self { ptr, size })
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u8, self.size) }
    }

    pub fn as_ptr(&self) -> *const c_void {
        self.ptr
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn write_bytes(&mut self, offset: usize, data: &[u8]) -> Result<()> {
        let end = offset.checked_add(data.len()).ok_or(WhpxError::OutOfBounds {
            offset,
            len: data.len(),
            total: self.size,
        })?;
        if end > self.size {
            return Err(WhpxError::OutOfBounds {
                offset,
                len: data.len(),
                total: self.size,
            });
        }
        self.as_mut_slice()[offset..end].copy_from_slice(data);
        Ok(())
    }

    pub fn write_u64(&mut self, offset: usize, value: u64) -> Result<()> {
        self.write_bytes(offset, &value.to_le_bytes())
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                VirtualFree(self.ptr, 0, MEM_RELEASE);
            }
        }
    }
}

/// A WHPX virtual machine partition.
pub struct Partition {
    handle: WHV_PARTITION_HANDLE,
}

unsafe impl Send for Partition {}
unsafe impl Sync for Partition {}

impl Partition {
    pub fn new(processor_count: u32) -> Result<Self> {
        Self::new_with_apic(processor_count, false)
    }

    pub fn new_with_apic(processor_count: u32, enable_xapic: bool) -> Result<Self> {
        let mut handle: WHV_PARTITION_HANDLE = 0;
        let hr = unsafe { WHvCreatePartition(&mut handle) };
        check_hr("WHvCreatePartition", hr)?;

        let partition = Self { handle };

        let mut prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        prop.ProcessorCount = processor_count;
        let hr = unsafe {
            WHvSetPartitionProperty(
                partition.handle,
                WHvPartitionPropertyCodeProcessorCount,
                &prop as *const _ as *const c_void,
                size_of::<WHV_PARTITION_PROPERTY>() as u32,
            )
        };
        check_hr("WHvSetPartitionProperty(ProcessorCount)", hr)?;

        if enable_xapic {
            let mut apic_prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
            apic_prop.LocalApicEmulationMode = WHvX64LocalApicEmulationModeXApic;
            let hr = unsafe {
                WHvSetPartitionProperty(
                    partition.handle,
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    &apic_prop as *const _ as *const c_void,
                    size_of::<WHV_PARTITION_PROPERTY>() as u32,
                )
            };
            check_hr("WHvSetPartitionProperty(LocalApicEmulationMode)", hr)?;
        }

        let hr = unsafe { WHvSetupPartition(partition.handle) };
        check_hr("WHvSetupPartition", hr)?;

        Ok(partition)
    }

    pub fn request_interrupt(&self, vector: u32) -> Result<()> {
        let mut ctrl: WHV_INTERRUPT_CONTROL = unsafe { zeroed() };
        ctrl._bitfield = (WHvX64InterruptTypeFixed as u64)
            | ((WHvX64InterruptDestinationModePhysical as u64) << 8)
            | ((WHvX64InterruptTriggerModeEdge as u64) << 12);
        ctrl.Destination = 0;
        ctrl.Vector = vector;
        let hr = unsafe {
            WHvRequestInterrupt(
                self.handle,
                &ctrl,
                size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        };
        check_hr("WHvRequestInterrupt", hr)
    }

    pub fn map_gpa_range(&self, guest_addr: u64, mem: &GuestMemory) -> Result<()> {
        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        let hr = unsafe {
            WHvMapGpaRange(
                self.handle,
                mem.as_ptr(),
                guest_addr,
                mem.size() as u64,
                flags,
            )
        };
        check_hr("WHvMapGpaRange", hr)
    }

    pub fn create_vcpu(&self, vp_index: u32) -> Result<Vcpu<'_>> {
        let hr = unsafe { WHvCreateVirtualProcessor(self.handle, vp_index, 0) };
        check_hr("WHvCreateVirtualProcessor", hr)?;
        Ok(Vcpu {
            partition: self,
            index: vp_index,
        })
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                WHvDeletePartition(self.handle);
            }
        }
    }
}

pub struct Vcpu<'a> {
    partition: &'a Partition,
    index: u32,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct AlignedReg(WHV_REGISTER_VALUE);

impl<'a> Vcpu<'a> {
    pub fn set_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> Result<()> {
        assert_eq!(names.len(), values.len());
        let aligned: Vec<AlignedReg> = values.iter().copied().map(AlignedReg).collect();
        let hr = unsafe {
            WHvSetVirtualProcessorRegisters(
                self.partition.handle,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                aligned.as_ptr() as *const WHV_REGISTER_VALUE,
            )
        };
        check_hr("WHvSetVirtualProcessorRegisters", hr)
    }

    pub fn get_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &mut [WHV_REGISTER_VALUE],
    ) -> Result<()> {
        assert_eq!(names.len(), values.len());
        let mut aligned = vec![AlignedReg(unsafe { zeroed() }); values.len()];
        let hr = unsafe {
            WHvGetVirtualProcessorRegisters(
                self.partition.handle,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                aligned.as_mut_ptr() as *mut WHV_REGISTER_VALUE,
            )
        };
        check_hr("WHvGetVirtualProcessorRegisters", hr)?;
        for (dst, src) in values.iter_mut().zip(aligned) {
            *dst = src.0;
        }
        Ok(())
    }

    pub fn run(&self) -> Result<WHV_RUN_VP_EXIT_CONTEXT> {
        let mut exit_ctx: WHV_RUN_VP_EXIT_CONTEXT = unsafe { zeroed() };
        let hr = unsafe {
            WHvRunVirtualProcessor(
                self.partition.handle,
                self.index,
                &mut exit_ctx as *mut _ as *mut c_void,
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        };
        check_hr("WHvRunVirtualProcessor", hr)?;
        Ok(exit_ctx)
    }
}

impl Drop for Vcpu<'_> {
    fn drop(&mut self) {
        unsafe {
            WHvDeleteVirtualProcessor(self.partition.handle, self.index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whpx_smoke_test_executes_guest_code() {
        assert!(
            is_hypervisor_present().expect("WHvGetCapability failed"),
            "Windows Hypervisor Platform is not enabled"
        );

        let partition = Partition::new(1).expect("Failed to create WHPX partition");
        let mut mem = GuestMemory::new(0x10000).expect("Failed to allocate guest RAM");

        // 16-bit real-mode guest code at 0x0000:0x0000:
        // mov ax, 0x1234  (B8 34 12)
        // add ax, 0x000C  (05 0C 00) -> AX = 0x1240
        // hlt             (F4)
        let code: &[u8] = &[0xB8, 0x34, 0x12, 0x05, 0x0C, 0x00, 0xF4];
        mem.as_mut_slice()[..code.len()].copy_from_slice(code);

        partition
            .map_gpa_range(0x0, &mem)
            .expect("Failed to map GPA range");

        let vcpu = partition.create_vcpu(0).expect("Failed to create vCPU");

        let mut cs: WHV_REGISTER_VALUE = unsafe { zeroed() };
        cs.Segment.Base = 0;
        cs.Segment.Limit = 0xFFFF;
        cs.Segment.Selector = 0;
        cs.Segment.Anonymous.Attributes = 0x9B; // Present, Code, Read/Execute

        let mut rip: WHV_REGISTER_VALUE = unsafe { zeroed() };
        rip.Reg64 = 0x0;

        let mut rflags: WHV_REGISTER_VALUE = unsafe { zeroed() };
        rflags.Reg64 = 0x2;

        vcpu.set_registers(
            &[WHvX64RegisterCs, WHvX64RegisterRip, WHvX64RegisterRflags],
            &[cs, rip, rflags],
        )
        .expect("Failed to set registers");

        let exit = vcpu.run().expect("WHvRunVirtualProcessor failed");
        assert_eq!(exit.ExitReason, WHvRunVpExitReasonX64Halt);

        let mut out = [unsafe { zeroed::<WHV_REGISTER_VALUE>() }];
        vcpu.get_registers(&[WHvX64RegisterRax], &mut out)
            .expect("Failed to read RAX");

        let ax = unsafe { out[0].Reg16 };
        assert_eq!(ax, 0x1240);
    }
}
