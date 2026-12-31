//! `heph tool plugin list|pack|add|check`: the one command group for
//! plugins. The plural `heph tool plugins` is deliberately not an alias.

pub mod add;
pub mod check;
pub mod connection;
pub mod list;
pub mod pack;

use crate::tui::session::SessionSlot;
use clap::Subcommand;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::tui::LogSink;

#[derive(clap::Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommands,
}

#[derive(Subcommand)]
pub enum PluginCommands {
    /// List the loaded plugins, their components, hosts and assets
    ///
    /// Prints every registered plugin (builtins and the `plugins:` entries)
    /// with where it came from, then each provider, driver, function and exec
    /// runner it contributes, under the name a BUILD file uses: a driver as
    /// `driver = "<plugin>.<local>"`, a function as `heph.<plugin>.<fn>`. A
    /// manifest plugin also shows its version, each host it runs on, and each
    /// asset as start-up or lazy and fetched or not; a `local` plugin shows
    /// `local (live)`. A `host` line is a host the plugin provides, for others
    /// to run on.
    ///
    /// Example: `heph tool plugin list --json`
    List(list::Args),
    /// Publish a development manifest's local assets beside a url manifest
    ///
    /// Reads the development manifest in `<dir>`: its one `plugin.json` or
    /// `plugin-<name>.json`, or the file given. Writes every `local` asset into
    /// `--out` (default `dist` beside the manifest) under its own name,
    /// `plugin-<plugin>-<asset>[_<os>_<arch>].<ext>`. A directory is written as
    /// `tar+zstd` (`--encoding tar` for uncompressed) and must follow every tree
    /// rule. A file is written as `zstd`, with `executable` from its mode.
    ///
    /// Then writes the published manifest, `plugin-<plugin>.json`, and its
    /// checksum, `plugin-<plugin>.json.sha256`. Every asset in that manifest has
    /// a relative `url`, or an absolute one under `--base-url`.
    ///
    /// Nothing is written unless every check passes. A key that this heph does
    /// not know is an error here, although a load ignores it. Upload the files
    /// together with the manifest.
    ///
    /// Example: `heph tool plugin pack plugins/node --json`
    Pack(pack::Args),
    /// Install a published plugin: pin its manifest in `.hephconfig`
    ///
    /// Fetches the manifest at `<MANIFEST_URL>`, and no asset, and checks it
    /// against this heph: each host is known and accepts its `requires`, and
    /// every start-up asset has a variant for this platform. Prints the
    /// plugin's name, version and what runs on each host, and that
    /// installing it trusts its author with code execution; then appends a
    /// `url:` entry with the manifest's checksum to `plugins:`. A plugin
    /// already loaded, or a manifest it refuses, writes nothing.
    ///
    /// Where `plugins:` pins a release of the plugin that this heph refuses,
    /// that entry gets the new url and checksum instead, and keeps its
    /// `options:`, in `.hephconfig` and in the file of each profile in use.
    ///
    /// Example: `heph tool plugin add https://example.com/v1/plugin-node.json`
    Add(add::Args),
    /// Check a plugin's manifest, then load it and evaluate every module
    ///
    /// Runs the checks of `pack`, the known `os`, `arch` and `encoding` lists
    /// included. Unlike `pack`, it accepts unknown keys and relative urls,
    /// only warns about an `http` url, and does not need the files of other
    /// platforms. Lists the platforms each asset covers. A bare name is a
    /// plugin of `plugins:`, checked with its `options:`, or else a path
    /// (`./node` is always the path). A plugin's directory, its manifest and a
    /// published manifest's url work too.
    ///
    /// Then loads the plugin into an empty workspace, and fetches a `url`
    /// manifest's start-up assets and no other. Evaluates every module of a
    /// Starlark plugin; the first error names its `@<name>/<relpath>:<line>`.
    ///
    /// Says what the plugin's connection to this heph is like: `ok`, or
    /// `partial` with each feature that is off, why, what comes of it and what
    /// to do. A plugin that this heph refuses is an error, and exits 1.
    ///
    /// Example: `heph tool plugin check plugins/node --json`
    Check(check::Args),
}

impl PluginArgs {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match &self.command {
            PluginCommands::List(a) => list::execute(a, sink, session, global),
            PluginCommands::Pack(a) => pack::execute(a),
            PluginCommands::Add(a) => add::execute(a, sink, session, global),
            PluginCommands::Check(a) => check::execute(a),
        }
    }
}
