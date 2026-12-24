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
mod local_apt;
mod package_exchange;
mod packages;
mod plugin_settings;
mod replay;
mod routing;
mod self_update;
mod setup;
mod transport;
mod user_commands;

use anyhow::Result;
use std::io::{self, IsTerminal};

use cli::Command;
use instance::Instance;

fn main() -> Result<()> {
    std::sync::LazyLock::force(&pagermaid_services::PROCESS_STARTED);
    let cli = self_update::entry()?;
    let command = cli.command.unwrap_or(Command::Run(Default::default()));
    if let Command::Update { rollback } = command {
        return self_update::cli(cli.legacy_host.as_deref(), rollback);
    }
    if matches!(command, Command::CommandSnapshot) {
        let stdout = io::stdout();
        anyhow::ensure!(
            !stdout.is_terminal(),
            "native backup reader requires a local pipe"
        );
        return pagermaid_backup::command::write_snapshot(&cli.root, stdout.lock());
    }
    let mut wizard = setup::Wizard::default();
    let instance = match &command {
        Command::Backup { .. } | Command::Restore { .. } => Instance::acquire(&cli.root)?,
        Command::Init(args) | Command::Run(args) => wizard.open(&cli.root, args)?,
        _ => Instance::open(&cli.root)?,
    };
    match command {
        Command::Init(args) => {
            wizard.finish(&instance.root, instance.created_config, args.interactive())?;
            Ok(())
        }
        Command::Run(args)
            if instance.created_config && !args.interactive() && args.migrate_from.is_none() =>
        {
            wizard.finish(&instance.root, true, false)
        }
        Command::Run(_) => live::run(instance, cli.legacy_host.as_deref()),
        command => tokio::runtime::Runtime::new()?.block_on(application::execute(
            instance,
            cli.legacy_host.as_deref(),
            command,
        )),
    }
}
