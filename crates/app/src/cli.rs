use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Telegram userbot with native, Pyro and Modify plugins"
)]
pub struct Cli {
    /// Instance containing data/config.yml and plugins/.
    #[arg(long, env = "PAGERMAID_ROOT", default_value = ".", global = true)]
    pub root: PathBuf,
    /// Optional executable that loads Python plugins; located beside rustmaid by default.
    #[arg(long, env = "PAGERMAID_LEGACY_HOST", global = true)]
    pub legacy_host: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Internal producer for the account supervisor's private local backup pipe.
    #[command(hide = true)]
    CommandSnapshot,
    /// Create the instance directories and initial configuration.
    Init,
    /// Run the account, dispatcher and configured Web interface.
    Run,
    /// Replay decoded updates locally with the same dispatcher used online.
    Replay {
        /// One JSON event per line, or "-" for standard input.
        events: PathBuf,
        /// Ordered offline RPC expectations and responses, one JSON object per line.
        #[arg(long)]
        responses: Option<PathBuf>,
    },
    /// List registered commands and listeners from all enabled plugin systems.
    Plugins,
    /// Manage locally installed plugins.
    Plugin {
        #[command(subcommand)]
        operation: PluginCommand,
    },
    /// Create a local archive of this stopped instance.
    Backup { archive: PathBuf },
    /// Restore a local archive into this stopped instance.
    Restore { archive: PathBuf },
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// Install a native package directory or a historical .py file.
    Install { source: PathBuf },
    /// Enable an installed plugin, e.g. pm:ping or legacy:hello.
    Enable { name: String },
    /// Disable an installed plugin while preserving its files.
    Disable { name: String },
    /// Uninstall plugin files from this instance.
    Remove { name: String },
    /// Read or change a native plugin setting.
    Setting {
        /// Installed native plugin ID, e.g. pm:services-test.
        plugin: String,
        /// Key exposed through the plugin's setting-get import.
        key: String,
        /// New string value. Omit to print the current value as JSON.
        value: Option<String>,
        /// Remove the stored value.
        #[arg(long, conflicts_with = "value")]
        unset: bool,
    },
    /// Search the configured Pyro and Modify catalogs.
    Search { query: String },
    /// Install a named remote plugin, e.g. modify:hyperlink.
    Fetch { name: String },
    /// Update an already installed catalog plugin.
    Update { name: String },
}
