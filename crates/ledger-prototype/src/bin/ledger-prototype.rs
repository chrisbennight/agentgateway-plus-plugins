//! PROTOTYPE FOR MEASUREMENT ONLY, not the companion service: serves the budget checks, the audit
//! log, and charging for the measurements in `bench/`.

use ledger_prototype::server::{Settings, run};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt().with_target(false).init();
    let outcome = match Settings::from_env() {
        Ok(settings) => run(settings).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "stopped");
            std::process::ExitCode::FAILURE
        }
    }
}
