use std::{env, io::Write, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = openharness_cli::run_cli(&args);
    if !result.stdout.is_empty() {
        let _ = std::io::stdout().write_all(result.stdout.as_bytes());
    }
    if !result.stderr.is_empty() {
        let _ = std::io::stderr().write_all(result.stderr.as_bytes());
    }
    let code = u8::try_from(result.exit_code).unwrap_or(1);
    ExitCode::from(code)
}
