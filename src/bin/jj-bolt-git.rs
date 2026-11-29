use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let code = jj_bolt::shim::run_shim(&args);
    if code == 0 { ExitCode::SUCCESS } else { ExitCode::from(u8::try_from(code.clamp(1, 255)).unwrap_or(1)) }
}
