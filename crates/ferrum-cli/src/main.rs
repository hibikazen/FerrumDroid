use anyhow::Result;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("doctor") | None => run_doctor(),
        Some(cmd) => {
            eprintln!("Unknown command: {cmd}");
            eprintln!("Usage: ferrumdroid [doctor]");
            std::process::exit(1);
        }
    }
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
