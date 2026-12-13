//! Standalone headless helper for machines without the Jiji CLI.
fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        println!("jiji-ssh {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.len() != 2 || args[0] != "remote" || args[1] != "serve" {
        eprintln!("Use jiji-ssh remote serve from the Jiji SSH client.");
        std::process::exit(2);
    }
    jiji_core::remote::serve(std::io::stdin().lock(), std::io::stdout().lock())
}
