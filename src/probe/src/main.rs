//! asta-probe: the smallest component, used to test generations.
//!   asta-probe            print its version
//!   asta-probe --check    exit 0 if this build is good (a gen check)
//!   asta-probe --serve    run as a service: a heartbeat every 10 s

#![forbid(unsafe_code)]

const VERSION: &str = "1";
const GOOD: bool = true;

fn main() -> std::process::ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--check") if GOOD => std::process::ExitCode::SUCCESS,
        Some("--check") => {
            eprintln!("asta-probe {}: this build is broken", VERSION);
            std::process::ExitCode::FAILURE
        }
        Some("--serve") => loop {
            println!("asta-probe {} alive", VERSION);
            std::thread::sleep(std::time::Duration::from_secs(10));
        },
        _ => {
            println!("asta-probe {}", VERSION);
            std::process::ExitCode::SUCCESS
        }
    }
}
