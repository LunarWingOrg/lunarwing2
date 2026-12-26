#[cfg(unix)]
#[path = "lunarwing-darkirc-key-helper/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    // Live encrypted-DM transport requires separate release approval. Only the
    // isolated test executable links a transport; no CLI or env switch selects it.
    unix::main(None)
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("lunarwing-darkirc-key-helper is supported only on Unix");
    std::process::ExitCode::FAILURE
}
