#![forbid(unsafe_code)]

use std::process::ExitCode;

#[cfg(feature = "media-dbs")]
use kino_donor::catalog::ids::database::READER_COMMAND;

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let _ = args.next();
    let Some(command) = args.next() else {
        return kino_donor::run::run();
    };
    let rest = args.collect::<Vec<_>>();
    let Some(command) = command.to_str() else {
        return kino_donor::cli::usage_error();
    };
    match command {
        "sandbox-exec" => kino_donor::media::sandbox::exec_main(&rest),
        #[cfg(feature = "media-dbs")]
        READER_COMMAND => kino_donor::catalog::ids::reader::main(&rest),
        "run" if rest.is_empty() => kino_donor::run::run(),
        "check-config" if rest.is_empty() => kino_donor::cli::check_config(),
        "check-isolation" if rest.is_empty() => kino_donor::cli::check_isolation(),
        "healthcheck" => match rest.as_slice() {
            [] => kino_donor::run::healthcheck(),
            [service] if service.to_str() == Some("relay") => kino_donor::relay::healthcheck(),
            _ => kino_donor::cli::usage_error(),
        },
        "relay" if rest.is_empty() => kino_donor::relay::relay(),
        "scan" if rest.is_empty() => kino_donor::cli::scan(),
        "pause" if rest.is_empty() => kino_donor::cli::pause(),
        "resume" if rest.is_empty() => kino_donor::cli::resume(),
        "stats" => match rest.as_slice() {
            [] => kino_donor::cli::stats(false),
            [option] if option.to_str() == Some("--json") => kino_donor::cli::stats(true),
            _ => kino_donor::cli::usage_error(),
        },
        "version" if rest.is_empty() => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => kino_donor::cli::usage_error(),
    }
}
