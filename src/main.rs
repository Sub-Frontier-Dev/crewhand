//! The binary `crewhand`. All logic is in the library, so that tests reach it.

// The limit of AGENTS.md for a function. clippy.toml holds the number. A test may be longer.
#![cfg_attr(not(test), deny(clippy::too_many_lines))]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(crewhand::cli::main(&args));
}
