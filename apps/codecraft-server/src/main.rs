//! `codecraft-server --stdio`: serve one project to the CodeCraft IDE over stdin/stdout.
//! `codecraft-server --version` prints the version and protocol (used before deploying).

fn main() -> std::process::ExitCode {
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "--version" => {
            println!("codecraft-server {} protocol {}", env!("CARGO_PKG_VERSION"), codecraft_remote::agent::PROTOCOL);
            std::process::ExitCode::SUCCESS
        }
        "--stdio" => {
            let stdin = std::io::stdin().lock();
            match codecraft_server::serve(stdin, Box::new(std::io::stdout())) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("codecraft-server: {e}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("usage: codecraft-server --stdio | --version");
            std::process::ExitCode::from(2)
        }
    }
}
