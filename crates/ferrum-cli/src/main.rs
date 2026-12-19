use std::path::PathBuf;

use anyhow::{Context, Result};
use ferrum_ui::{run_emulator_window, EmulatorConfig};
use ferrum_vmm::linux::{load_bzimage, setup_64bit_vcpu, BOOT_PARAMS_ADDR};
use ferrum_vmm::serial::SerialConsole;
use ferrum_vmm::{create_64bit_vm_with_apic, run_vcpu_loop};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("ui") => run_ui(),
        Some("doctor") => run_doctor(),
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
    eprintln!(
        "  ferrumdroid run --kernel <bzImage> [--initrd <path>] [--cmdline <str>] [--ram-mb <MB>]"
    );
}

fn run_ui() -> Result<()> {
    let whpx_ready = ferrum_whpx::is_hypervisor_present().unwrap_or(false);
    run_emulator_window(EmulatorConfig {
        whpx_ready,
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
    Ok(())
}

fn run_vm(args: &[String]) -> Result<()> {
    let mut kernel: Option<PathBuf> = None;
    let mut initrd: Option<PathBuf> = None;
    let mut cmdline = String::from("console=ttyS0 earlyprintk=serial");
    let mut ram_mb: usize = 512;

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
            other => {
                eprintln!("Unknown or incomplete argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }

    let kernel_path = kernel.context("Missing required --kernel <bzImage>")?;
    let bzimage =
        std::fs::read(&kernel_path).with_context(|| format!("Failed to read {:?}", kernel_path))?;
    let initrd_bytes = match initrd {
        Some(p) => Some(std::fs::read(&p).with_context(|| format!("Failed to read {:?}", p))?),
        None => None,
    };

    let (partition, mut mem) = create_64bit_vm_with_apic(ram_mb * 1024 * 1024, true)?;
    let entry = load_bzimage(&mut mem, &bzimage, initrd_bytes.as_deref(), &cmdline)?;

    let vcpu = partition.create_vcpu(0)?;
    setup_64bit_vcpu(&vcpu, entry, BOOT_PARAMS_ADDR, 0x80000)?;

    println!("Booting kernel from {:?} ({ram_mb} MiB RAM)...", kernel_path);
    let mut serial = SerialConsole::new(std::io::stdout());
    let reason = run_vcpu_loop(&vcpu, &mut serial)?;
    println!("\nVM exited with reason: {reason}");
    Ok(())
}
