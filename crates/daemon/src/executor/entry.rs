//! The executor entrypoint shared by `openbutlerd executor` and the
//! standalone `openbutler-executor` binary (packaging spec): the
//! default mode parks the serve, `--status` and `--shutdown` answer
//! the CLI's relayed lifecycle verbs, `--version` names the program
//! for install-time probes. The data directory comes from the same
//! `OPENBUTLER_DATA_DIR` every other entry reads; the CLI sets it on
//! the child. Exit classes: 0 ok, 2 status-not-running, 1 failure —
//! the classes the CLI relay already speaks.

/// The name this process reports: its own binary stem, so errors and
/// `--version` name the program that actually ran.
fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "openbutler-executor".to_owned())
}

/// Runs one executor invocation and answers with its exit code.
pub fn entry_main(args: Vec<String>) -> i32 {
    let name = program_name();
    let data_dir = crate::config::data_dir();
    let mut mode = "serve";
    for arg in &args {
        match arg.as_str() {
            "--status" => mode = "status",
            "--shutdown" => mode = "shutdown",
            "--enable" => mode = "enable",
            "--disable" => mode = "disable",
            "--update" => mode = "update",
            "--version" => {
                println!("{name} {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            other => {
                eprintln!("{name} executor: unknown argument `{other}`");
                return 1;
            }
        }
    }
    match mode {
        "status" => {
            let status = super::status(&data_dir);
            println!("{}", status.sentence());
            match status {
                super::LifecycleStatus::Running(_) => 0,
                super::LifecycleStatus::Stopped => 2,
            }
        }
        "shutdown" => match super::shutdown(&data_dir) {
            Ok(super::LifecycleStatus::Running(pid)) => {
                println!("Origin executor stopped (pid {pid}).");
                0
            }
            Ok(super::LifecycleStatus::Stopped) => {
                println!("Background executor is not running.");
                2
            }
            Err(message) => {
                eprintln!("{name}: {message}");
                1
            }
        },
        "enable" => {
            let Ok(exe) = std::env::current_exe() else {
                eprintln!("{name}: could not locate its own executable");
                return 1;
            };
            match crate::autostart::install(&crate::autostart::Entry::executor(exe)) {
                Ok(sentence) => {
                    println!("{sentence}");
                    0
                }
                Err(message) => {
                    eprintln!("{name}: {message}");
                    1
                }
            }
        }
        "disable" => {
            let Ok(exe) = std::env::current_exe() else {
                eprintln!("{name}: could not locate its own executable");
                return 1;
            };
            // Stop first: a serve that refuses to stop keeps its
            // registration, so the disable can be retried whole.
            if let Err(message) = super::shutdown(&data_dir) {
                eprintln!("{name}: {message}");
                return 1;
            }
            match crate::autostart::uninstall_for(crate::autostart::EntryKind::Executor, &exe) {
                Ok(sentence) => {
                    println!("{sentence}");
                    0
                }
                Err(message) => {
                    eprintln!("{name}: {message}");
                    1
                }
            }
        }
        "update" => {
            let Ok(exe) = std::env::current_exe() else {
                eprintln!("{name}: could not locate its own executable");
                return 1;
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("{name}: could not start the executor runtime: {error}");
                    return 1;
                }
            };
            match runtime.block_on(super::update::update(&data_dir, &exe)) {
                Ok(sentence) => {
                    println!("{sentence}");
                    0
                }
                Err(message) => {
                    eprintln!("{name}: {message}");
                    1
                }
            }
        }
        _ => {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("{name}: could not start the executor runtime: {error}");
                    return 1;
                }
            };
            match runtime.block_on(super::serve(&data_dir)) {
                Ok(()) => 0,
                Err(message) => {
                    eprintln!("{name}: {message}");
                    1
                }
            }
        }
    }
}
