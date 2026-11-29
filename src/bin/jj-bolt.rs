use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match jj_bolt::cli::run_cli(&args) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(1, 255)).unwrap_or(1)),
        Err(msg) => {
            eprintln!("jj-bolt: error: {msg}");
            ExitCode::FAILURE
        }
    }
}
