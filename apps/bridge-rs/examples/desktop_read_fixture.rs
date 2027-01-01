use coderoam_bridge::discovery::Discovery;
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match Discovery::default().scan().await {
        Ok(instances) => {
            let direct = instances
                .iter()
                .filter(|row| row.has_sole_session_pipe())
                .count();
            println!(
                "{}",
                serde_json::json!({ "instances": instances.len(), "verifiedSoleSessionPipe": direct })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
