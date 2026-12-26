//! The same as `devcontainer`, for having both this and the official CLI installed.

fn main() -> std::process::ExitCode {
    dcforge::cli::main(std::env::args().skip(1).collect())
}
