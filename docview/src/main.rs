//! `codecraft-docview --stdio`: serve the JSON-lines protocol on stdin/stdout.
//! `codecraft-docview --version`: print `codecraft-docview <version> protocol <n>`.

use std::io::{self, BufReader, BufWriter};
use std::process::ExitCode;

use codecraft_docview::doc::FileOpener;
use codecraft_docview::protocol::{Server, serve};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("{}", codecraft_docview::version_line());
            ExitCode::SUCCESS
        }
        Some("--stdio") => {
            // A panic is reported as one stderr line; the request that hit it gets an error reply.
            std::panic::set_hook(Box::new(|info| {
                let at = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
                eprintln!("docview: internal error{at}: {}", payload(info.payload()));
            }));
            let mut server = Server::new(FileOpener);
            let mut input = BufReader::new(io::stdin().lock());
            let mut output = BufWriter::new(io::stdout().lock());
            match serve(&mut server, &mut input, &mut output) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("docview: stdio failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        _ => {
            eprintln!("usage: codecraft-docview --stdio | --version");
            ExitCode::from(2)
        }
    }
}

fn payload(p: &(dyn std::any::Any + Send)) -> &str {
    p.downcast_ref::<&str>().copied().or_else(|| p.downcast_ref::<String>().map(String::as_str)).unwrap_or("panic")
}
