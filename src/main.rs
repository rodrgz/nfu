//! Binary entry point for the `nfu` CLI.

#![cfg_attr(not(test), warn(clippy::unwrap_used, clippy::expect_used))]

use std::env;
use std::process;

use anstyle::{AnsiColor, Effects, Style};
use nfu::cli::CliError;

fn main() {
    nfu::cli::install_signal_handlers();
    match nfu::cli::run(env::args_os().skip(1)) {
        Ok(output) => {
            anstream::print!("{output}");
        }
        Err(CliError::Arguments(err)) => {
            err.exit();
        }
        Err(err) => {
            if let Some(report) = err.json_report() {
                anstream::print!("{report}");
            }
            let err_style = Style::new()
                .fg_color(Some(anstyle::Color::Ansi(AnsiColor::Red)))
                .effects(Effects::BOLD);
            anstream::eprintln!("{err_style}error:{err_style:#} {err}");
            process::exit(err.exit_code().into());
        }
    }
}
