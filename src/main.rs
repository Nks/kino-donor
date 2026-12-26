#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    kino_donor::media::sandbox::hide_from_children();
    let mut args = std::env::args_os();
    let _ = args.next();
    if args
        .next()
        .is_some_and(|arg| arg.as_os_str() == "sandbox-exec")
    {
        return kino_donor::media::sandbox::exec_main(&args.collect::<Vec<_>>());
    }
    println!("{}", env!("CARGO_PKG_VERSION"));
    std::process::ExitCode::SUCCESS
}
