//! Checks an agentgateway configuration file and exits 0 only if it keeps every rule.
//!
//!   gateway-config-check FILE
//!
//! Exit codes: 0 the file keeps every rule, 1 it breaks at least one (each is listed on standard
//! error, naming the setting), 2 the file could not be read or the arguments are wrong.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: gateway-config-check FILE");
        return ExitCode::from(2);
    };
    let shown = path.to_string_lossy().into_owned();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("cannot read the agentgateway configuration {shown}: {error}");
            return ExitCode::from(2);
        }
    };
    let problems = gateway_config_check::check(&text);
    if problems.is_empty() {
        println!("the agentgateway configuration {shown} keeps every rule");
        return ExitCode::SUCCESS;
    }
    eprintln!(
        "refusing the agentgateway configuration {shown}: {} setting(s) would weaken the checks",
        problems.len()
    );
    for problem in &problems {
        eprintln!("  {problem}");
    }
    ExitCode::FAILURE
}
