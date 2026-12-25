use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match nfu::cli::run(&args) {
        Ok(output) => {
            print!("{}", output);
        }
        Err(err) => {
            eprintln!("error: {}", err);
            process::exit(1);
        }
    }
}
