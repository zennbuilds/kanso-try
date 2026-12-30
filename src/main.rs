use clap::Parser;

use kanso_try::vm::{self, TryCli, TryPaths};

fn main() {
    let cli = TryCli::parse();
    let res = TryPaths::resolve().and_then(|paths| vm::run(&paths, &cli));
    if let Err(err) = res {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
