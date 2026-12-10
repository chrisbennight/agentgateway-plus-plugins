//! Checks an agentgateway configuration file and exits 0 only if it keeps every rule.
//!
//!   gateway-config-check [--companion-check HOST:PORT] [--prices PRICE_LIST] FILE
//!
//! `--companion-check` is the companion service's check address, which every `extAuthz` in the
//! file must call; left out, it is `companion:9000`, the address in the example configuration.
//!
//! `--prices` is our price list (see `crates/price-list`): the file's `config.modelCatalog` must
//! then hold exactly its token prices. Left out, the file's prices are not checked.
//!
//! Exit codes: 0 the file keeps every rule, 1 it breaks at least one (each is listed on standard
//! error, naming the setting), 2 a file could not be read, the price list is not valid, or the
//! arguments are wrong.

use std::ffi::OsString;
use std::process::ExitCode;

const USAGE: &str =
    "usage: gateway-config-check [--companion-check HOST:PORT] [--prices PRICE_LIST] FILE";

/// The arguments, read.
struct Arguments {
    companion_check: String,
    prices: Option<OsString>,
    path: OsString,
}

/// Reads the arguments: each option at most once, in any order, then the file.
fn arguments(mut args: Vec<OsString>) -> Option<Arguments> {
    let path = args.pop()?;
    if path == "--companion-check" || path == "--prices" {
        return None;
    }
    let mut companion_check = None;
    let mut prices = None;
    let mut options = args.into_iter();
    while let Some(option) = options.next() {
        let value = options.next()?;
        if option == "--companion-check" && companion_check.is_none() {
            match value.to_str() {
                Some(address) if !address.is_empty() => companion_check = Some(address.to_owned()),
                _ => return None,
            }
        } else if option == "--prices" && prices.is_none() && !value.is_empty() {
            prices = Some(value);
        } else {
            return None;
        }
    }
    Some(Arguments {
        companion_check: companion_check
            .unwrap_or_else(|| gateway_config_check::DEFAULT_COMPANION_CHECK.to_owned()),
        prices,
        path,
    })
}

fn main() -> ExitCode {
    let Some(arguments) = arguments(std::env::args_os().skip(1).collect()) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let shown = arguments.path.to_string_lossy().into_owned();
    let text = match std::fs::read_to_string(&arguments.path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("cannot read the agentgateway configuration {shown}: {error}");
            return ExitCode::from(2);
        }
    };
    let mut problems = gateway_config_check::check(&text, &arguments.companion_check);
    if let Some(path) = &arguments.prices {
        match price_list::PriceList::load(std::path::Path::new(path)) {
            Ok(prices) => problems.extend(gateway_config_check::check_prices(&text, &prices)),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        }
    }
    if problems.is_empty() {
        println!("the agentgateway configuration {shown} keeps every rule");
        return ExitCode::SUCCESS;
    }
    eprintln!(
        "refusing the agentgateway configuration {shown}: {} setting(s) would weaken the checks \
         or differ from the price list",
        problems.len()
    );
    for problem in &problems {
        eprintln!("  {problem}");
    }
    ExitCode::FAILURE
}
