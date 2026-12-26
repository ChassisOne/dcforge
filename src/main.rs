fn main() -> std::process::ExitCode {
    dcforge::cli::main(std::env::args().skip(1).collect())
}
