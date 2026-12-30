use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::{EnvFilter, prelude::*};

use joons_exec::mcp::serve_stdio;
use joons_exec::tools;
use joons_exec::{MODULE, REVISION};

#[derive(Parser)]
#[command(name = "joons-exec", version = REVISION, about = MODULE)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one command in the local shell.
    Run {
        command: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        shell: Option<String>,
    },
    /// Look a program name up on PATH.
    Which { name: String },
    /// Report environment names or presence with redacted values.
    Env { name: Option<String> },
    /// Run the MCP server over stdio.
    Serve,
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    // rmcp logs full request/response bodies, including errors at WARN.
    // A verbose environment setting must not re-enable those events.
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::filter::filter_fn(|meta| {
            meta.target().split("::").next() != Some("rmcp")
                && !meta
                    .module_path()
                    .is_some_and(|path| path.starts_with("rmcp::"))
        }))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(false),
        )
        .try_init();
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Run {
            command,
            cwd,
            timeout_ms,
            shell,
        } => tools::run(&command, cwd.as_deref(), timeout_ms, shell.as_deref()).await,
        Command::Which { name } => tools::which(&name),
        Command::Env { name } => tools::env(name.as_deref()),
        Command::Serve => {
            return match serve_stdio().await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: mcp server error: {e}");
                    ExitCode::FAILURE
                }
            };
        }
    };
    match result {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
