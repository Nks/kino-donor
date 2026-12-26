#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let _ = args.next();
    let command = args.next();
    match command.as_deref().and_then(|arg| arg.to_str()) {
        Some("sandbox-exec") => {
            kino_donor::media::sandbox::exec_main(&args.collect::<Vec<_>>())
        }
        Some("run") | None => kino_donor::run::run(),
        Some("healthcheck") => kino_donor::run::healthcheck(),
        Some("version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: kino-donor run|healthcheck|version|sandbox-exec");
            ExitCode::from(2)
        }
    }
}
