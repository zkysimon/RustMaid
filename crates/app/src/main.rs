mod account;
mod admin_http;
mod application;
mod builtins;
mod catalog_admin;
mod cli;
mod contract;
mod extensions;
mod health;
mod instance;
mod journal;
mod live;
mod packages;
mod plugin_settings;
mod replay;
mod routing;
mod transport;
mod user_commands;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command};
use instance::Instance;

fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Run);
    if matches!(command, Command::CommandSnapshot) {
        use std::io::{self, IsTerminal};
        let stdout = io::stdout();
        anyhow::ensure!(
            !stdout.is_terminal(),
            "native backup reader requires a local pipe"
        );
        return pagermaid_backup::command::write_snapshot(&cli.root, stdout.lock());
    }
    let instance = match command {
        Command::Backup { .. } | Command::Restore { .. } => Instance::acquire(&cli.root)?,
        _ => Instance::open(&cli.root)?,
    };
    match command {
        Command::Init => {
            println!("Instance ready at {}", instance.root.display());
            Ok(())
        }
        Command::Run if instance.created_config => {
            println!(
                "Configure {} before starting the account.",
                instance.root.join("data/config.yml").display()
            );
            Ok(())
        }
        Command::Run => live::run(instance, cli.legacy_host.as_deref()),
        command => tokio::runtime::Runtime::new()?.block_on(application::execute(
            instance,
            cli.legacy_host.as_deref(),
            command,
        )),
    }
}
