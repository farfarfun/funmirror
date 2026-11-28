fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(funmirror::run(std::env::args_os()) as u8)
}
