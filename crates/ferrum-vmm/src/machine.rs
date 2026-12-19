use std::collections::VecDeque;
use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ferrum_whpx::{GuestMemory, Partition};

use crate::acpi::setup_acpi_tables;
use crate::adb_bridge::AdbBridge;
use crate::ioapic::{IoApic, IoApicState, IOAPIC_BASE, IOAPIC_SIZE};
use crate::linux::{load_bzimage, setup_long_mode_tables};
use crate::mmio::MmioBus;
use crate::virgl_ffi::VirglRenderer;
use crate::virtio::blk::VirtioBlk;
use crate::virtio::gpu::{SharedFrame, VirtioGpu};
use crate::virtio::input::{GuestTouchEvent, VirtioInput};
use crate::virtio::net::VirtioNet;
use crate::virtio::{GuestRamView, VirtioMmio};

pub const VIRTIO_MMIO_BASE: u64 = 0xD000_0000;
pub const VIRTIO_MMIO_STRIDE: u64 = 0x1000;

pub const VIRTIO_GPU_SLOT: u64 = 0;
pub const VIRTIO_INPUT_SLOT: u64 = 1;
pub const VIRTIO_BLK_SLOT: u64 = 2;
pub const VIRTIO_NET_SLOT: u64 = 3;

#[derive(Debug, Clone)]
pub struct MachineConfig {
    pub ram_mb: usize,
    pub width: u32,
    pub height: u32,
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub disk: Option<PathBuf>,
    pub cmdline: String,
}

impl MachineConfig {
    /// Builds the full Linux kernel command line including `virtio_mmio.device=...` entries.
    pub fn build_cmdline(&self) -> String {
        let mut parts = vec![self.cmdline.trim().to_string()];
        parts.push(format!(
            "virtio_mmio.device=4K@0x{:x}:5",
            VIRTIO_MMIO_BASE + VIRTIO_GPU_SLOT * VIRTIO_MMIO_STRIDE
        ));
        parts.push(format!(
            "virtio_mmio.device=4K@0x{:x}:6",
            VIRTIO_MMIO_BASE + VIRTIO_INPUT_SLOT * VIRTIO_MMIO_STRIDE
        ));
        if self.disk.is_some() {
            parts.push(format!(
                "virtio_mmio.device=4K@0x{:x}:10",
                VIRTIO_MMIO_BASE + VIRTIO_BLK_SLOT * VIRTIO_MMIO_STRIDE
            ));
        }
        parts.push(format!(
            "virtio_mmio.device=4K@0x{:x}:11",
            VIRTIO_MMIO_BASE + VIRTIO_NET_SLOT * VIRTIO_MMIO_STRIDE
        ));
        parts.join(" ")
    }
}

pub struct BuiltMachine {
    pub partition: Arc<Partition>,
    pub mem: GuestMemory,
    pub mmio_bus: MmioBus,
    pub ioapic: Arc<Mutex<IoApicState>>,
    pub entry_rip: u64,
    pub adb_bridge: Option<Arc<AdbBridge>>,
}

/// Constructs a 64-bit WHPX VM with VirtIO-GPU, VirtIO-Input, and optional VirtIO-Blk.
pub fn build_machine(
    cfg: &MachineConfig,
    frame_out: Arc<Mutex<Option<SharedFrame>>>,
    touch_in: Option<Arc<Mutex<VecDeque<GuestTouchEvent>>>>,
) -> Result<BuiltMachine> {
    let bzimage = std::fs::read(&cfg.kernel)
        .with_context(|| format!("Failed to read kernel {:?}", cfg.kernel))?;
    let initrd_bytes = match &cfg.initrd {
        Some(p) => Some(std::fs::read(p).with_context(|| format!("Failed to read initrd {:?}", p))?),
        None => None,
    };

    let partition = Arc::new(Partition::new_with_apic(1, true)?);
    let mut mem = GuestMemory::new(cfg.ram_mb * 1024 * 1024)?;
    setup_long_mode_tables(&mut mem)?;
    setup_acpi_tables(&mut mem, 1)?;
    partition.map_gpa_range(0x0, &mem)?;

    let full_cmdline = cfg.build_cmdline();
    let entry_rip = load_bzimage(&mut mem, &bzimage, initrd_bytes.as_deref(), &full_cmdline)?;

    let ram_view = unsafe { GuestRamView::from_raw_parts(mem.as_mut_slice().as_mut_ptr(), mem.size()) };
    let mut mmio_bus = MmioBus::new();

    let ioapic_state = Arc::new(Mutex::new(IoApicState::default()));
    mmio_bus.register(
        IOAPIC_BASE,
        IOAPIC_SIZE,
        Box::new(IoApic::new(ioapic_state.clone())),
    );

    let make_irq = |gsi: usize| -> Box<dyn Fn() + Send> {
        let p = partition.clone();
        let ioapic = ioapic_state.clone();
        Box::new(move || {
            if let Some(vec) = ioapic.lock().ok().and_then(|st| st.vector_for_gsi(gsi)) {
                let _ = p.request_interrupt(vec);
            }
        })
    };

    let mut gpu = VirtioGpu::new(cfg.width, cfg.height, frame_out);
    if let Some(libs_dir) = find_libs_dir() {
        if let Ok(mut virgl) = VirglRenderer::load_from_dir(&libs_dir) {
            if virgl.init_with_wgl() == 0 {
                gpu.attach_virgl(virgl);
            }
        }
    }
    let mut gpu_mmio = VirtioMmio::new(gpu);
    gpu_mmio.attach_ram_and_irq(ram_view, make_irq(5));
    mmio_bus.register(
        VIRTIO_MMIO_BASE + VIRTIO_GPU_SLOT * VIRTIO_MMIO_STRIDE,
        VIRTIO_MMIO_STRIDE,
        Box::new(gpu_mmio),
    );

    let input = match touch_in {
        Some(q) => VirtioInput::with_shared_queue(q),
        None => VirtioInput::new(),
    };
    let mut input_mmio = VirtioMmio::new(input);
    input_mmio.attach_ram_and_irq(ram_view, make_irq(6));
    mmio_bus.register(
        VIRTIO_MMIO_BASE + VIRTIO_INPUT_SLOT * VIRTIO_MMIO_STRIDE,
        VIRTIO_MMIO_STRIDE,
        Box::new(input_mmio),
    );

    if let Some(disk_path) = &cfg.disk {
        let file = File::options()
            .read(true)
            .write(true)
            .open(disk_path)
            .with_context(|| format!("Failed to open disk image {:?}", disk_path))?;
        let blk = VirtioBlk::new(file)?;
        let mut blk_mmio = VirtioMmio::new(blk);
        blk_mmio.attach_ram_and_irq(ram_view, make_irq(10));
        mmio_bus.register(
            VIRTIO_MMIO_BASE + VIRTIO_BLK_SLOT * VIRTIO_MMIO_STRIDE,
            VIRTIO_MMIO_STRIDE,
            Box::new(blk_mmio),
        );
    }

    let adb_bridge = AdbBridge::bind(5555).ok().map(Arc::new);
    let net = match &adb_bridge {
        Some(adb) => VirtioNet::with_adb_bridge([0x52, 0x54, 0x00, 0xFE, 0x44, 0x01], adb.clone()),
        None => VirtioNet::default(),
    };
    let mut net_mmio = VirtioMmio::new(net);
    net_mmio.attach_ram_and_irq(ram_view, make_irq(11));
    mmio_bus.register(
        VIRTIO_MMIO_BASE + VIRTIO_NET_SLOT * VIRTIO_MMIO_STRIDE,
        VIRTIO_MMIO_STRIDE,
        Box::new(net_mmio),
    );

    Ok(BuiltMachine {
        partition,
        mem,
        mmio_bus,
        ioapic: ioapic_state,
        entry_rip,
        adb_bridge,
    })
}

fn find_libs_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join("libs");
            if direct.join("libvirglrenderer-1.dll").exists() {
                return Some(direct);
            }
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let ws_libs = root.join("libs");
                if ws_libs.join("libvirglrenderer-1.dll").exists() {
                    return Some(ws_libs);
                }
            }
        }
    }
    let rel = PathBuf::from("libs");
    if rel.join("libvirglrenderer-1.dll").exists() {
        return Some(rel);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_config_builds_virtio_mmio_cmdline() {
        let cfg = MachineConfig {
            ram_mb: 512,
            width: 1280,
            height: 720,
            kernel: PathBuf::from("bzImage"),
            initrd: None,
            disk: Some(PathBuf::from("system.img")),
            cmdline: String::from("console=ttyS0"),
        };
        let cmd = cfg.build_cmdline();
        assert!(cmd.contains("console=ttyS0"));
        assert!(cmd.contains("virtio_mmio.device=4K@0xd0000000:5"));
        assert!(cmd.contains("virtio_mmio.device=4K@0xd0001000:6"));
        assert!(cmd.contains("virtio_mmio.device=4K@0xd0002000:10"));
        assert!(cmd.contains("virtio_mmio.device=4K@0xd0003000:11"));
    }
}
