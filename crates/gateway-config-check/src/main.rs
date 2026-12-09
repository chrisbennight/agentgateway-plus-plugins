//! Checks an agentgateway configuration file and exits 0 only if it keeps every rule.
//!
//!   gateway-config-check [--companion-check HOST:PORT] FILE
//!
//! `--companion-check` is the companion service's check address, which every `extAuthz` in the
//! file must call; left out, it is `companion:9000`, the address in the example configuration.
//!
//! Exit codes: 0 the file keeps every rule, 1 it breaks at least one (each is listed on standard
//! error, naming the setting), 2 the file could not be read or the arguments are wrong.

use std::process::ExitCode;

const USAGE: &str = "usage: gateway-config-check [--companion-check HOST:PORT] FILE";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (companion_check, path) = match args.as_slice() {
        [path] if path != "--companion-check" => (
            gateway_config_check::DEFAULT_COMPANION_CHECK.to_owned(),
            path,
        ),
        [option, address, path] if option == "--companion-check" => match address.to_str() {
            Some(address) if !address.is_empty() => (address.to_owned(), path),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let shown = path.to_string_lossy().into_owned();
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("cannot read the agentgateway configuration {shown}: {error}");
            return ExitCode::from(2);
        }
    };
    let problems = gateway_config_check::check(&text, &companion_check);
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
