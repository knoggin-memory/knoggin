// SPDX-License-Identifier: AGPL-3.0-only
//! The `knoggin` binary: parses the command line, loads the config, builds the pieces and
//! runs a role or a command.

mod bridge;
mod cli;
mod client;
mod config;
mod daemon;
mod keys;
mod logging;
mod model;
mod server;
mod transfer;

use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    // The providers first, so that a problem with either stops the start and not the
    // first request.
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        return cli::fail_early("the TLS provider could not be installed");
    }
    if jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER
        .install_default()
        .is_err()
    {
        return cli::fail_early("the token-check provider could not be installed");
    }
    let args = match cli::Cli::try_parse() {
        Ok(args) => args,
        Err(e) => {
            // `--help` and `--version` are not errors; wrong usage exits with 2.
            let _ = e.print();
            return ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(2));
        }
    };
    let exits = args.exits_on_panic();
    std::panic::set_hook(Box::new(move |info| {
        knoggin_http::panic::log_location(info);
        if exits {
            std::process::exit(101);
        }
    }));
    let warnings = no_core_dumps();
    let env = match config::Env::from_process() {
        Ok(env) => env,
        Err(e) => return cli::fail_early(&format!("{e:#}")),
    };
    let runtime = if args.is_serve() {
        // At most 128 blocking threads: a user container may hold only 256 threads.
        knoggin_server::container::runtime()
    } else {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        if !args.is_long_running() {
            // A command needs little: keep it off the machine's other cores.
            runtime.worker_threads(2);
        }
        runtime.enable_all().build()
    };
    let runtime = match runtime {
        Ok(rt) => rt,
        Err(e) => return cli::fail_early(&format!("could not start the runtime: {e}")),
    };
    let code = runtime.block_on(cli::run(args, env, warnings));
    // Blocking reads of stdin (the bridge) must not hold the exit up.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    ExitCode::from(code)
}

/// Sets the core-dump limit to 0 and, on Linux, marks the process not dumpable. Returns
/// the warnings, which are logged once logging exists.
fn no_core_dumps() -> Vec<&'static str> {
    let mut warnings = Vec::new();
    let zero = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    if rustix::process::setrlimit(rustix::process::Resource::Core, zero).is_err() {
        warnings.push("could not set the core-dump limit to 0");
    }
    #[cfg(target_os = "linux")]
    if !keep_dumpable()
        && rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
            .is_err()
    {
        warnings.push("could not mark the process not dumpable");
    }
    warnings
}

/// Debug builds only: `KNOGGIN_TEST_KEEP_DUMPABLE=1` skips marking the process not dumpable, so
/// a test can read the daemon's `/proc/<pid>/fd` to list its sockets. Release builds never read it.
#[cfg(target_os = "linux")]
fn keep_dumpable() -> bool {
    keep_dumpable_for(std::env::var_os("KNOGGIN_TEST_KEEP_DUMPABLE").as_deref())
}

#[cfg(all(target_os = "linux", debug_assertions))]
fn keep_dumpable_for(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

#[cfg(all(target_os = "linux", not(debug_assertions)))]
fn keep_dumpable_for(_: Option<&std::ffi::OsStr>) -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod keep_dumpable_tests {
    /// A release build ignores the variable; a debug build honours it.
    #[test]
    fn the_variable_only_counts_in_debug_builds() {
        let one = std::ffi::OsStr::new("1");
        assert_eq!(super::keep_dumpable_for(Some(one)), cfg!(debug_assertions));
        assert!(!super::keep_dumpable_for(None));
    }
}
