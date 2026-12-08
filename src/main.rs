#![forbid(unsafe_code)]
//! power-shell — PowerShell-like command interpreter.
//!
//! Usage:
//!   power-shell -c "<command>"     Run one line and exit
//!   power-shell                    Interactive REPL (stdin lines)
//!   power-shell --cmdlets          List registered cmdlets
//!
//! Cmdlets: Get-Process, Get-Content, Get-ChildItem, Get-Date,
//! Get-Location, Set-Location, Write-Output, Set-Variable, Get-Variable.
//! Pipelines pass each stage's output to the next; `$name = expr` assigns
//! variables expandable as `$name` in later arguments.

use sigmaos_power_shell::PowerShell;
use std::io::{BufRead, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ps = PowerShell::new();

    if args.iter().any(|a| a == "--cmdlets") {
        for c in ps.cmdlet_names() {
            println!("{c}");
        }
        return ExitCode::SUCCESS;
    }

    if let Some(pos) = args.iter().position(|a| a == "-c") {
        let line = args.get(pos + 1).cloned().unwrap_or_default();
        return match ps.run_line(&line) {
            Ok(out) => {
                print!("{out}");
                let _ = std::io::stdout().flush();
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("power-shell: {e}");
                ExitCode::FAILURE
            }
        };
    }

    // Interactive REPL over stdin.
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "exit" || trimmed == "quit" {
            break;
        }
        match ps.run_line(trimmed) {
            Ok(o) => {
                let _ = out.write_all(o.as_bytes());
                let _ = out.flush();
            }
            Err(e) => eprintln!("power-shell: {e}"),
        }
    }
    ExitCode::SUCCESS
}
