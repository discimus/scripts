use std::process::ExitCode;

use clap::Parser;
use scripts::cli::{init_logging, run_with_config, Cli};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let code = u8::try_from(err.exit_code()).unwrap_or(2);
            let _ = err.print();
            return ExitCode::from(code);
        }
    };

    init_logging();

    match run_with_config(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("erro: {err:#}");
            ExitCode::from(1)
        }
    }
}
