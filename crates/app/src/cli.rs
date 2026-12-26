use std::path::PathBuf;

use clap::{Parser, Subcommand};

fn instance_root_env() -> &'static str {
    if std::env::var_os("RUSTMAID_ROOT").is_none() && std::env::var_os("PAGERMAID_ROOT").is_some() {
        "PAGERMAID_ROOT"
    } else {
        "RUSTMAID_ROOT"
    }
}

#[derive(Debug, Parser)]
#[command(version = pagermaid_model::VERSION, about = "Telegram userbot with installable packages")]
pub struct Cli {
    /// Instance containing data/config.yml and plugins/.
    #[arg(long, env = instance_root_env(), default_value = ".", global = true)]
    pub root: PathBuf,
    /// Override the Python plugin worker executable (default: beside rustmaid).
    #[arg(long, env = "PAGERMAID_LEGACY_HOST", global = true)]
    pub legacy_host: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Default, clap::Args)]
pub struct SetupArgs {
    /// Language for a new configuration. Never changes an existing instance.
    #[arg(long, value_parser = crate::setup::LANGUAGES)]
    pub language: Option<String>,
    /// Skip initial language and credential prompts, even on a terminal.
    #[arg(long)]
    pub non_interactive: bool,
    /// Import a stopped local PagerMaid installation into an empty instance.
    #[arg(long, value_name = "DIRECTORY", conflicts_with = "fresh")]
    pub migrate_from: Option<PathBuf>,
    /// Include trusted plugins from the old installation. They can run as your account.
    #[arg(long, requires = "migrate_from")]
    pub with_plugins: bool,
    /// Skip the migration question during interactive setup.
    #[arg(long)]
    pub fresh: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Internal producer for the account supervisor's private local backup pipe.
    #[command(hide = true)]
    CommandSnapshot,
    /// Initialize the instance and sign in to Telegram on an interactive terminal.
    Init(SetupArgs),
    /// Run the account, dispatcher and configured Web interface.
    Run(SetupArgs),
    /// Update RustMaid and its installed release components.
    Update {
        /// Return to the previous verified release without downloading anything.
        #[arg(long)]
        rollback: bool,
    },
    /// Replay decoded updates locally with the same dispatcher used online.
    Replay {
        /// One JSON event per line, or "-" for standard input.
        events: PathBuf,
        /// Ordered offline RPC expectations and responses, one JSON object per line.
        #[arg(long)]
        responses: Option<PathBuf>,
    },
    /// Load installed packages and validate their registrations in a stopped instance.
    Reload,
    /// Install and manage packages and their software sources.
    #[command(alias = "plugin")]
    Apt {
        #[command(subcommand)]
        operation: AptCommand,
    },
    /// Print the complete local package report.
    #[command(hide = true, override_usage = "rustmaid apt status --json [OPTIONS]")]
    Plugins,
    /// Create a local archive of this stopped instance.
    Backup { archive: PathBuf },
    /// Restore a local archive into this stopped instance.
    Restore { archive: PathBuf },
}

#[derive(Debug, Subcommand)]
pub enum AptCommand {
    /// Install Python plugins by name or from a local .py file.
    #[command(alias = "move")]
    Install {
        #[arg(required = true, value_name = "NAME_OR_PATH")]
        targets: Vec<PathBuf>,
    },
    /// Show the state of each local package.
    Status {
        /// Include registrations and load errors in the full JSON report.
        #[arg(long)]
        json: bool,
    },
    /// List installed packages and packages available from configured sources.
    List,
    /// Search available packages by name.
    Search { query: String },
    /// Show details for a package.
    Show { name: String },
    /// Print a rustmaid apt install command for packages that can be reinstalled by name.
    Export,
    /// Export an installed package to a file.
    Upload { name: String },
    /// Update the named packages, or all installed packages with a source when no name is given.
    Update {
        #[arg(value_name = "NAME")]
        names: Vec<String>,
    },
    /// Enable an installed package.
    Enable { name: String },
    /// Disable an installed package while preserving its files.
    Disable { name: String },
    /// Uninstall a package from this instance.
    Remove { name: String },
    /// Read or change a package setting.
    Setting {
        /// Installed package name.
        plugin: String,
        /// Setting key.
        key: String,
        /// New string value. Omit to print the current value as JSON.
        value: Option<String>,
        /// Remove the stored value.
        #[arg(long, conflicts_with = "value")]
        unset: bool,
    },
    /// List, add, delete or prioritize package sources.
    Source {
        #[command(subcommand)]
        operation: Option<SourceCommand>,
    },
    /// Install a package by name.
    #[command(hide = true, override_usage = "rustmaid apt install [OPTIONS] <NAME>")]
    Fetch { name: String },
}

#[derive(Debug, Subcommand)]
pub enum SourceCommand {
    /// List configured sources.
    List,
    /// Validate and add a source URL.
    Add {
        url: String,
        #[arg(hide = true, value_parser = ["pyro", "modify"])]
        kind: Option<String>,
    },
    /// Prefer a listed source by number or URL, or use "default" to reset.
    Prefer { selector: String },
    /// Delete a custom source URL.
    Del { url: String },
}
