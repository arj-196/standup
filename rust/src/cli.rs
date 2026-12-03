//! Command-line entry point (`src/standup/cli.py`). Skeleton: only `--version`.

use std::process::ExitCode;

/// Run the CLI. Only `--version`/`-V` is wired; everything else is unported.
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("standup-rs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    eprintln!("standup-rs: not yet ported");
    ExitCode::from(2)
}
