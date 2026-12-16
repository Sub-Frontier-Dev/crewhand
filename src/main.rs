//! The binary `crewhand`. All logic is in the library, so that tests reach it.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(crewhand::cli::main(&args));
}
