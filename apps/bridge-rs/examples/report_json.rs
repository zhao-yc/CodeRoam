use coderoam_bridge::file_report::{DiffBatch, MAX_INPUT_BYTES, ReportError, summarize_diffs};
use std::io::{self, Read};
use std::process::ExitCode;

// 开发验收入口接收合成输入，不读取实际工作区或任意路径。
fn main() -> ExitCode {
    let mut input = Vec::new();
    let result = (|| {
        io::stdin()
            .take((MAX_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut input)
            .map_err(|_| ReportError::BadInput)?;
        if input.len() > MAX_INPUT_BYTES {
            return Err(ReportError::TooLarge);
        }
        let batches: Vec<DiffBatch> =
            serde_json::from_slice(&input).map_err(|_| ReportError::BadInput)?;
        summarize_diffs(&batches)
    })();
    match result {
        Ok(report) => match serde_json::to_writer(io::stdout(), &report) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Err(error) => {
            eprintln!("{}", error.code());
            ExitCode::FAILURE
        }
    }
}
