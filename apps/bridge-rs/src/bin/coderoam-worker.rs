use std::process::ExitCode;

fn main() -> ExitCode {
    coderoam_bridge::worker::worker_entry().unwrap_or(ExitCode::FAILURE)
}
