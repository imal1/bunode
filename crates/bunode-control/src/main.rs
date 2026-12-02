mod mcp;
use bunode_control::{Action, Request, connect_or_launch, default_directory, failure, send};
use clap::{Parser, Subcommand};
use serde_json::Value;
use std::{
    env, io,
    path::PathBuf,
    process::{Command, ExitCode},
};

#[derive(Parser)]
#[command(
    name = "bunode",
    about = "Control existing services in the Bunode menu bar app"
)]
struct Cli {
    #[command(subcommand)]
    command: Entry,
}

#[derive(Subcommand)]
enum Entry {
    #[command(flatten)]
    Control(Action),
    /// Serve Model Context Protocol tools on stdin and stdout.
    Mcp,
}

fn call(request: Request) -> Value {
    let custom = env::var_os("BUNODE_CONTROL_DIR").map(PathBuf::from);
    let dir = custom.clone().unwrap_or_else(default_directory);
    let result = connect_or_launch(&dir, || {
        if custom.is_some() {
            return Err(io::Error::other(
                "No Bunode instance at the specified control directory",
            ));
        }
        let status = Command::new("/usr/bin/open")
            .args(["-gj", "-b", "io.github.imal1.Bunode"])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("Could not open Bunode.app"))
        }
    })
    .and_then(|stream| send(stream, &request));
    result.unwrap_or_else(|e| failure("app_unavailable", e))
}

fn main() -> ExitCode {
    let action = match Cli::parse().command {
        Entry::Control(action) => action,
        Entry::Mcp => {
            return match mcp::serve() {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            };
        }
    };
    let result = call(Request {
        action,
        cwd: env::current_dir().ok(),
    });
    println!("{result}");
    if result.get("error").is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
