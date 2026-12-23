//! Starts the sample application.

use std::process::ExitCode;

use adjkit_server::{HostOptions, run};
use clap::Parser;

/// Counts prime numbers, to show how the parts of the kit fit together.
#[derive(Debug, Parser)]
#[command(version)]
struct Options {
    #[command(flatten)]
    host: HostOptions,
}

fn main() -> ExitCode {
    let options = Options::parse();
    run(sample_companion::config(options.host), async |host| {
        sample_companion::start(&host)
    })
}
