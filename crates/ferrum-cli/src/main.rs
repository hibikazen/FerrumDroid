use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ferrum_ui::{run_emulator_window, EmulatorConfig};
use ferrum_vmm::gpu_3d::probe_3d_renderers;
use ferrum_vmm::images::{ensure_sparse_disk, scan_image_dir};
use ferrum_vmm::linux::{setup_64bit_vcpu, BOOT_PARAMS_ADDR};
use ferrum_vmm::machine::{build_machine, MachineConfig};
use ferrum_vmm::serial::SerialConsole;
use ferrum_vmm::virtio::gpu::SharedFrame;
use ferrum_vmm::run_vcpu_loop_with_mmio;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("ui") => run_ui(),
        Some("doctor") => run_doctor(),
        Some("images") => run_images(),
        Some("run") => run_vm(&args[1..]),
        Some(cmd) => {
            eprintln!("Unknown command: {cmd}");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  ferrumdroid [ui]");
    eprintln!("  ferrumdroid doctor");
    eprintln!("  ferrumdroid images");
    eprintln!(
        "  ferrumdroid run --kernel <bzImage> [--initrd <path>] [--disk <path.img>] [--cmdline <str>] [--ram-mb <MB>] [--gui]"
    );
}

fn default_images_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join("images");
            if direct.exists() {
                return direct;
            }
            // When running from target/release/ferrumdroid.exe, check workspace root ../../images
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let ws_images = root.join("images");
                if ws_images.exists() {
                    return ws_images;
                }
            }
        }
    }
    PathBuf::from("images")
}

fn run_images() -> Result<()> {
    let dir = default_images_dir();
    let userdata = dir.join("userdata.img");
    ensure_sparse_disk(&userdata, 4096)?;
    let inv = scan_image_dir(&dir);
    println!("Image directory: {:?}", inv.dir);
    println!("  bzImage:      {:?}", inv.kernel);
    println!("  initrd.img:   {:?}", inv.initrd);
    println!("  system.img:   {:?}", inv.system_disk);
    println!("  userdata.img: {:?}", inv.userdata_disk);
    Ok(())
}

fn run_ui() -> Result<()> {
    let inv = scan_image_dir(&default_images_dir());
    if let Some(kernel) = inv.kernel {
        return launch_gui_vm(MachineConfig {
            ram_mb: 2048,
            width: 1280,
            height: 720,
            kernel,
            initrd: inv.initrd,
            disk: inv.system_disk.or(inv.userdata_disk),
            cmdline: String::from("console=ttyS0 earlyprintk=serial androidboot.hardware=ferrumdroid"),
        });
    }
    let whpx_ready = ferrum_whpx::is_hypervisor_present().unwrap_or(false);
    run_emulator_window(EmulatorConfig {
        whpx_ready,
        ..EmulatorConfig::default()
    })
}

fn spawn_timer_thread(
    partition: Arc<ferrum_whpx::Partition>,
    ioapic: Arc<Mutex<ferrum_vmm::ioapic::IoApicState>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(1));
            let vec = ioapic
                .lock()
                .ok()
                .and_then(|st| st.vector_for_gsi(2).or_else(|| st.vector_for_gsi(0)));
            if let Some(v) = vec {
                let _ = partition.request_interrupt(v);
            }
        }
    });
}

fn launch_gui_vm(cfg: MachineConfig) -> Result<()> {
    let frame_out: Arc<Mutex<Option<SharedFrame>>> = Arc::new(Mutex::new(None));
    let touch_out = Arc::new(Mutex::new(VecDeque::new()));
    let mut machine = build_machine(&cfg, frame_out.clone(), Some(touch_out.clone()))?;
    let stop_timer = Arc::new(std::sync::atomic::AtomicBool::new(false));
    spawn_timer_thread(machine.partition.clone(), machine.ioapic.clone(), stop_timer.clone());

    std::thread::spawn(move || {
        let vcpu = match machine.partition.create_vcpu(0) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Failed to create vCPU: {e}");
                return;
            }
        };
        if let Err(e) = setup_64bit_vcpu(&vcpu, machine.entry_rip, BOOT_PARAMS_ADDR, 0x80000) {
            eprintln!("Failed to setup 64-bit vCPU: {e}");
            return;
        }
        let mut serial = SerialConsole::new(std::io::stdout());
        if let Err(e) = run_vcpu_loop_with_mmio(&vcpu, &mut serial, &mut machine.mmio_bus) {
            eprintln!("\nVM loop exited with error: {e}");
        }
        drop(machine.mem);
    });

    run_emulator_window(EmulatorConfig {
        whpx_ready: true,
        frame_in: Some(frame_out),
        touch_out: Some(touch_out),
        ..EmulatorConfig::default()
    })
}

fn run_doctor() -> Result<()> {
    println!("FerrumDroid v{}", env!("CARGO_PKG_VERSION"));
    println!("Checking host environment...");

    match ferrum_whpx::is_hypervisor_present() {
        Ok(true) => println!("[OK] Windows Hypervisor Platform (WHPX) is enabled."),
        Ok(false) => {
            println!("[FAIL] Windows Hypervisor Platform (WHPX) is NOT enabled.");
            std::process::exit(1);
        }
        Err(err) => {
            println!("[FAIL] Unable to query WHPX capability: {err}");
            std::process::exit(1);
        }
    }

    let partition = ferrum_whpx::Partition::new(1)?;
    let _vcpu = partition.create_vcpu(0)?;
    println!("[OK] Successfully created WHPX partition and vCPU 0.");

    let mut dirs = vec![PathBuf::from("libs"), PathBuf::from(r"C:\vcpkg\installed\x64-windows\bin")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.insert(0, d.to_path_buf());
            dirs.insert(1, d.join("libs"));
        }
    }
    let probe = probe_3d_renderers(&dirs);
    println!(
        "[{}] 3D ANGLE (libEGL.dll + libGLESv2.dll): {}",
        if probe.has_angle() { "OK" } else { "MISSING" },
        if probe.has_angle() { "ready" } else { "not found in libs/ or vcpkg" }
    );
    println!(
        "[{}] 3D VirGL (libvirglrenderer-1.dll): {}",
        if probe.has_virgl() { "OK" } else { "MISSING" },
        if probe.has_virgl() { "ready" } else { "not found in libs/ or vcpkg" }
    );
    Ok(())
}

fn run_vm(args: &[String]) -> Result<()> {
    let mut kernel: Option<PathBuf> = None;
    let mut initrd: Option<PathBuf> = None;
    let mut disk: Option<PathBuf> = None;
    let mut cmdline = String::from("console=ttyS0 earlyprintk=serial");
    let mut ram_mb: usize = 512;
    let mut gui = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kernel" if i + 1 < args.len() => {
                kernel = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--initrd" if i + 1 < args.len() => {
                initrd = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--disk" if i + 1 < args.len() => {
                disk = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--cmdline" if i + 1 < args.len() => {
                cmdline = args[i + 1].clone();
                i += 2;
            }
            "--ram-mb" if i + 1 < args.len() => {
                ram_mb = args[i + 1]
                    .parse()
                    .with_context(|| format!("Invalid --ram-mb value: {}", args[i + 1]))?;
                i += 2;
            }
            "--gui" => {
                gui = true;
                i += 1;
            }
            other => {
                eprintln!("Unknown or incomplete argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }

    let kernel_path = kernel.context("Missing required --kernel <bzImage>")?;
    let cfg = MachineConfig {
        ram_mb,
        width: 1280,
        height: 720,
        kernel: kernel_path.clone(),
        initrd,
        disk,
        cmdline,
    };

    let frame_out: Arc<Mutex<Option<SharedFrame>>> = Arc::new(Mutex::new(None));
    let touch_out = Arc::new(Mutex::new(VecDeque::new()));
    let mut machine = build_machine(&cfg, frame_out.clone(), Some(touch_out.clone()))?;

    println!(
        "Booting kernel {:?} ({} MiB RAM)...",
        kernel_path, cfg.ram_mb
    );

    if gui {
        let stop_timer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        spawn_timer_thread(
            machine.partition.clone(),
            machine.ioapic.clone(),
            stop_timer.clone(),
        );
        std::thread::spawn(move || {
            let vcpu = match machine.partition.create_vcpu(0) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("Failed to create vCPU: {e}");
                    return;
                }
            };
            if let Err(e) = setup_64bit_vcpu(&vcpu, machine.entry_rip, BOOT_PARAMS_ADDR, 0x80000) {
                eprintln!("Failed to setup 64-bit vCPU: {e}");
                return;
            }
            let mut serial = SerialConsole::new(std::io::stdout());
            if let Err(e) = run_vcpu_loop_with_mmio(&vcpu, &mut serial, &mut machine.mmio_bus) {
                eprintln!("\nVM loop exited with error: {e}");
            }
            stop_timer.store(true, std::sync::atomic::Ordering::Relaxed);
            drop(machine.mem);
        });

        run_emulator_window(EmulatorConfig {
            whpx_ready: true,
            frame_in: Some(frame_out),
            touch_out: Some(touch_out),
            ..EmulatorConfig::default()
        })?;
    } else {
        let stop_timer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        spawn_timer_thread(machine.partition.clone(), machine.ioapic.clone(), stop_timer.clone());
        let vcpu = machine.partition.create_vcpu(0)?;
        setup_64bit_vcpu(&vcpu, machine.entry_rip, BOOT_PARAMS_ADDR, 0x80000)?;
        let mut serial = SerialConsole::new(std::io::stdout());
        let reason = run_vcpu_loop_with_mmio(&vcpu, &mut serial, &mut machine.mmio_bus)?;
        stop_timer.store(true, std::sync::atomic::Ordering::Relaxed);
        println!("\nVM exited with reason: {reason}");
    }

    Ok(())
}
