//! Checks an agentgateway configuration file and exits 0 only if it keeps every rule.
//!
//!   gateway-config-check [--companion-check HOST:PORT] [--prices PRICE_LIST] [--output COPY] FILE
//!
//! `--companion-check` is the companion service's check address, which every `extAuthz` in the
//! file must call; left out, it is `companion:9000`, the address in the example configuration.
//!
//! `--prices` is our price list (see `crates/price-list`): the file's `config.modelCatalog` must
//! then hold exactly its token prices. Left out, the file's prices are not checked.
//!
//! `--output` is where to write the approved copy: the exact bytes of FILE, written only if FILE
//! keeps every rule, for agentgateway to load instead of FILE. The copy an earlier run wrote there
//! is removed first, whatever the outcome (see `gateway_config_check::approved`). It must not be
//! FILE or the price list.
//!
//! Exit codes: 0 the file keeps every rule (and its copy is written), 1 it breaks at least one
//! (each is listed on standard error, naming the setting), 2 a file could not be read or
//! written, the price list is not valid, or the arguments are wrong.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::ExitCode;

use gateway_config_check::approved;

const USAGE: &str = "usage: gateway-config-check [--companion-check HOST:PORT] \
                     [--prices PRICE_LIST] [--output COPY] FILE";

/// The options, each followed by its value.
const OPTIONS: [&str; 3] = ["--companion-check", "--prices", "--output"];

/// The arguments, read.
struct Arguments {
    companion_check: String,
    prices: Option<OsString>,
    output: Option<OsString>,
    path: OsString,
}

/// Reads the arguments: each option at most once, in any order, then the file.
fn arguments(mut args: Vec<OsString>) -> Option<Arguments> {
    let path = args.pop()?;
    if OPTIONS.iter().any(|option| path == *option) {
        return None;
    }
    let mut companion_check = None;
    let mut prices = None;
    let mut output = None;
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
        } else if option == "--output" && output.is_none() && !value.is_empty() {
            output = Some(value);
        } else {
            return None;
        }
    }
    Some(Arguments {
        companion_check: companion_check
            .unwrap_or_else(|| gateway_config_check::DEFAULT_COMPANION_CHECK.to_owned()),
        prices,
        output,
        path,
    })
}

/// Whether `a` and `b` are the same existing file, under any name.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn main() -> ExitCode {
    let Some(arguments) = arguments(std::env::args_os().skip(1).collect()) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let shown = arguments.path.to_string_lossy().into_owned();
    if let Some(output) = &arguments.output {
        let output = Path::new(output);
        let mut inputs = std::iter::once(&arguments.path).chain(&arguments.prices);
        if inputs.any(|input| same_file(output, Path::new(input))) {
            eprintln!(
                "refusing to write the approved copy over a file the check reads: {}",
                output.display()
            );
            return ExitCode::from(2);
        }
        // Before anything else, so that no outcome but success leaves an approved copy.
        if let Err(error) = approved::remove(output) {
            eprintln!(
                "cannot remove the earlier approved copy {}: {error}",
                output.display()
            );
            return ExitCode::from(2);
        }
    }
    // The bytes are read once: the rules are checked on them, and they are what the approved
    // copy holds, so the copy is exactly the file that was checked even if FILE changes meanwhile.
    let bytes = match std::fs::read(&arguments.path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("cannot read the agentgateway configuration {shown}: {error}");
            return ExitCode::from(2);
        }
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        eprintln!("cannot read the agentgateway configuration {shown}: it is not UTF-8 text");
        return ExitCode::from(2);
    };
    let mut problems = gateway_config_check::check(text, &arguments.companion_check);
    if let Some(path) = &arguments.prices {
        match price_list::PriceList::load(Path::new(path)) {
            Ok(prices) => problems.extend(gateway_config_check::check_prices(text, &prices)),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        }
    }
    if !problems.is_empty() {
        eprintln!(
            "refusing the agentgateway configuration {shown}: {} setting(s) would weaken the \
             checks or differ from the price list",
            problems.len()
        );
        for problem in &problems {
            eprintln!("  {problem}");
        }
        return ExitCode::FAILURE;
    }
    println!("the agentgateway configuration {shown} keeps every rule");
    if let Some(output) = &arguments.output {
        let output = Path::new(output);
        if let Err(error) = approved::write(output, &bytes) {
            eprintln!(
                "cannot write the approved copy {}: {error}",
                output.display()
            );
            return ExitCode::from(2);
        }
        println!("wrote the approved copy {}", output.display());
    }
    ExitCode::SUCCESS
}
