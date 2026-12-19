# FerrumDroid

Experimental Android Emulator / Virtual Machine Monitor (VMM) written in Rust, targeting Windows Hypervisor Platform (WHPX).

## Architecture (Planned)
- `crates/ferrum-whpx` — Safe Rust wrapper over Windows Hypervisor Platform (`WinHvPlatform`) for partition, guest memory, and vCPU execution.
- `crates/ferrum-cli` — CLI & launcher (`ferrumdroid`) for diagnostics (`doctor`) and VM management.

## Requirements
- Windows 10/11 (64-bit) with **Windows Hypervisor Platform** enabled
- CPU with Intel VT-x or AMD-V
- Rust toolchain (`x86_64-pc-windows-msvc`) + Visual Studio C++ Build Tools

## Quick Start
```powershell
cargo run -- doctor
cargo test
```
