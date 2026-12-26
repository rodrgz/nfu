use std::env;
use std::process;

use anstyle::{AnsiColor, Effects, Style};
use nfu::cli::CliError;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match nfu::cli::run(&args) {
        Ok(output) => {
            anstream::print!("{}", output);
        }
        Err(CliError::Arguments(err)) => {
            err.exit();
        }
        Err(err) => {
            let err_style = Style::new()
                .fg_color(Some(anstyle::Color::Ansi(AnsiColor::Red)))
                .effects(Effects::BOLD);
            anstream::eprintln!("{err_style}error:{err_style:#} {err}");
            process::exit(1);
        }
    }
}
