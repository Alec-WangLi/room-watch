//! rw-agent-cli：watch / guard / start / stop / status
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = rw_agent::control::run(&args);
    std::process::exit(code);
}
