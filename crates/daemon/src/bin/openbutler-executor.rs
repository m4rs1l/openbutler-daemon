//! `openbutler-executor` — the standalone origin executor binary
//! (packaging spec): a thin entrypoint over the shared executor
//! lifecycle, so client installers ship the executor under its own
//! name instead of the daemon's.

use std::process::ExitCode;

fn main() -> ExitCode {
    openbutler_daemon::keys::init_native_store();
    match openbutler_daemon::executor::entry::entry_main(std::env::args().skip(1).collect()) {
        0 => ExitCode::SUCCESS,
        2 => ExitCode::from(2),
        _ => ExitCode::FAILURE,
    }
}
