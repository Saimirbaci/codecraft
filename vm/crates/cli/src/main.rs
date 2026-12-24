//! `ccengine`: command-line front end of the CodeCraft container engine.
//!
//! The engine runs on macOS (Hypervisor.framework) and Linux (KVM) hosts. On other hosts (Windows)
//! the binary builds and explains that the host is not supported yet (`docs/engine-design.md`,
//! "Linux and Windows").

#[cfg(unix)]
mod app;
#[cfg(unix)]
mod migrate;
#[cfg(unix)]
mod tools;

use std::process::ExitCode;

#[cfg(unix)]
fn main() -> ExitCode {
    app::main()
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    let arg = std::env::args().nth(1).unwrap_or_default();
    if matches!(arg.as_str(), "version" | "--version" | "-V") {
        println!("ccengine {}", codecraft_engine_proto::ENGINE_VERSION);
        return ExitCode::SUCCESS;
    }
    eprintln!("ccengine: {}", codecraft_engine_proto::host::UNSUPPORTED);
    ExitCode::FAILURE
}
