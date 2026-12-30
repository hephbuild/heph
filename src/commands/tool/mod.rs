mod build_fmt;
mod build_lsp;
mod cache;
mod clean;
pub mod codegen;
pub mod completions;
mod config_schema;
mod coreutils;
pub mod gc;
pub mod plugin;
mod probe_native;
mod resolve_plugins;
pub(crate) mod scratch;
mod telemetry;

use crate::tui::session::SessionSlot;
use clap::{Args, Subcommand};
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::tui::LogSink;

#[derive(Args)]
pub struct ToolArgs {
    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Option<ToolCommands>,
}

#[derive(Subcommand)]
pub enum ToolCommands {
    /// Garbage collect the local cache
    ///
    /// Sweeps the local cache under the heph home (`.heph` by default, `homeDir`
    /// in config) and removes artifacts no longer
    /// reachable from any current target, reclaiming disk space. Resolves every
    /// cached target's spec, so providers may run.
    ///
    /// It also deletes the outputs that a rebuild (`--force`, for example)
    /// replaced. While another heph runs, a server started with `heph run`
    /// included, only those of a cache entry last rebuilt over a day ago go: run
    /// it again once that one has ended to free the rest.
    ///
    /// Last, it gives the cache database's free pages back to the filesystem.
    /// The first run on a cache an older version created rewrites the whole
    /// database once: minutes on a large one, during which other heph
    /// processes' cache writes wait. It is skipped while the disk lacks room
    /// for the copy it makes.
    ///
    /// Example: `heph tool gc`
    Gc(gc::GcArgs),
    /// Remove the selected targets' entries from the local cache
    ///
    /// Deletes every locally cached revision of the selected target(s) — all of
    /// them, whatever their `cache.history` budget and whether or not the target
    /// still exists. `gc` is the sweep that reclaims space without being told
    /// what; this is the one you point at something.
    ///
    /// Targets are selected exactly as for `run`: an address, a label followed
    /// by a package matcher, or `-e '<expr>'` (described below). The selection is
    /// required — there is no whole-cache default, since this command deletes.
    /// A selection that needs no resolution — an address, or `all <package
    /// matcher>` — is answered from the cache alone: no BUILD files are read, so
    /// an entry whose target has since been deleted is still cleanable.
    /// `label(...)` resolves the graph.
    ///
    /// An entry that cannot be deleted does not stop the others, and the command
    /// then exits non-zero. One written by a newer version sharing the cache is
    /// kept, since this version cannot tell what it holds: clean it with that
    /// version.
    ///
    /// Examples:
    ///
    /// `heph tool clean //cmd/server:bin` — one target (that exact variant)
    ///
    /// `heph tool clean all //cmd/...` — every cached target under a subtree
    ///
    /// `heph tool clean test //cmd/...` — every target labelled `test`
    ///
    /// `heph tool clean all //...` — clear the entire local cache
    Clean(clean::CleanArgs),
    /// Manage generated files and the heph section of the root .gitignore
    ///
    /// A `codegen = copy` target writes files into the source tree; heph
    /// records which, so globs never read them as source. These subcommands
    /// keep the managed `.gitignore` section in step with the targets, list
    /// what needs a decision, and keep, discard or explain a generated file.
    ///
    /// Example: `heph tool codegen status`
    Codegen(codegen::CodegenArgs),
    /// Removed: use `heph tool codegen gitignore`.
    #[command(name = "gen-gitignore", hide = true)]
    GenGitignore(codegen::RemovedGenGitignoreArgs),
    /// Inspect and reclaim persistent scratch caches
    ///
    /// A scratch cache is a directory a target declares and carries between runs
    /// to go faster — a compiler cache, a dependency cache. Nothing else bounds
    /// their growth, so this is where you look when disk is short, and
    /// `heph tool gc` is what sweeps them on a schedule.
    ///
    /// Removing one is always safe: a target's outputs are identical whether its
    /// scratch is warm, cold or absent, so it costs time and nothing else.
    ///
    /// Example: `heph tool scratch ls`
    Scratch(scratch::ScratchArgs),
    /// Remote cache maintenance
    ///
    /// Subcommands for the shared remote cache(s) configured in `.hephconfig2`.
    ///
    /// Example: `heph tool cache measure-latency`
    Cache(cache::CacheArgs),
    /// Inspect the POSIX utilities compiled into this binary
    ///
    /// The binary carries its own `cp`, `install`, `sha256sum` and friends so a
    /// recipe behaves the same on Linux and macOS, and puts them on every
    /// target's `PATH`. These subcommands say what is in the set and what a
    /// name resolves to.
    ///
    /// Example: `heph tool coreutils list`
    Coreutils(coreutils::CoreutilsArgs),
    /// Print a shell completion-registration script
    ///
    /// Emits the script that enables dynamic tab-completion of subcommands,
    /// flags, and target addresses for the given shell. Source it from your
    /// shell rc, e.g. `source <(heph tool completions zsh)`.
    ///
    /// Example: `heph tool completions bash`
    Completions(completions::Args),
    /// Print the JSON Schema of `.hephconfig`
    ///
    /// For editors (map it to `.hephconfig` in yaml-language-server's
    /// `yaml.schemas`) and for CI. It comes from this binary, so a workspace
    /// that pins a version gets that version's schema; outside a workspace it
    /// still runs.
    ///
    /// Stable: exit 0 and exactly one JSON document (draft 2020-12) on
    /// stdout, which validates the config of the binary that printed it; the
    /// parser stays the authority. Not stable: key order, `$defs` names and
    /// layout, titles and descriptions. Treat the document as opaque and do
    /// not `$ref` into it. See docs/CONFIG_SCHEMA.md.
    ///
    /// Example: `heph tool config-schema`
    #[command(name = "config-schema")]
    ConfigSchema(config_schema::Args),
    /// Format BUILD files
    ///
    /// Reformats the Starlark `BUILD` files of every package, or only those
    /// matching a package matcher. Rewrites in place by default; `--check`
    /// reports unformatted files and exits non-zero without writing. Pass `-`
    /// to format stdin to stdout.
    ///
    /// Example: `heph tool build-fmt //pkg/...`
    #[command(name = "build-fmt")]
    BuildFmt(build_fmt::Args),
    /// Run the BUILD-file language server over stdio (used by editors).
    #[command(name = "build-lsp", hide = true)]
    BuildLsp(build_lsp::Args),
    /// Download + verify every configured plugin is loadable
    ///
    /// Resolves each `plugins:` entry: built-ins are instantiated, and each
    /// `path:`/`url:` plugin's manifest is read, its start-up assets fetched
    /// into the plugin store (`~/.heph/plugins/store`) and its hosts
    /// instantiate it. Fails if any plugin can't be loaded.
    ///
    /// Example: `heph tool resolve-plugins --force`
    #[command(name = "resolve-plugins")]
    ResolvePlugins(resolve_plugins::Args),
    /// List, pack, add and check plugins
    ///
    /// `list` shows the loaded plugins; `pack`, `add` and `check` publish,
    /// install and verify a plugin's manifest. See docs/PLUGINS.md.
    ///
    /// Example: `heph tool plugin list --json`
    Plugin(plugin::PluginArgs),
    /// Print what a built plugin library requires of heph and its component
    /// kinds, as JSON: what the author of a native plugin writes in its manifest.
    #[command(name = "probe-native", hide = true)]
    ProbeNative(probe_native::Args),
    /// Inspect anonymous usage telemetry
    ///
    /// What heph reports, and how to turn it off, is in docs/TELEMETRY.md.
    ///
    /// Example: `heph tool telemetry status`
    Telemetry(telemetry::TelemetryArgs),
}

/// Replaces the user's file `link` with `content`, or creates it: a reader
/// sees the old bytes or the new ones, and a crash leaves one of the two. It
/// writes a sibling temp file and renames it over the old one. The file keeps
/// its permissions, and a symlink stays: the file it points to is replaced.
pub(crate) fn replace_file(link: &std::path::Path, content: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let path = match std::fs::canonicalize(link) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => link.to_owned(),
        Err(e) => return Err(e).with_context(|| format!("resolving {}", link.display())),
    };
    let dir = path.parent().context("a file is in a directory")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".heph-tmp.")
        // A new file's, less the umask.
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .with_context(|| format!("creating a temp file next to {}", path.display()))?;
    match std::fs::metadata(&path) {
        Ok(meta) => tmp
            .as_file()
            .set_permissions(meta.permissions())
            .with_context(|| format!("copying the permissions of {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    tmp.write_all(content)
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("writing a temp file for {}", path.display()))?;
    tmp.persist(&path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

impl ToolArgs {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        if let Some(cmd) = &self.command {
            return cmd.execute(sink, session, global);
        }

        Ok(())
    }
}

impl ToolCommands {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match self {
            ToolCommands::Gc(args) => gc::execute(args, sink, session, global),
            ToolCommands::Clean(args) => clean::execute(args, sink, session, global),
            ToolCommands::Codegen(args) => args.execute(sink, session, global),
            ToolCommands::GenGitignore(args) => codegen::removed_gen_gitignore(args),
            ToolCommands::Scratch(args) => args.execute(sink, session, global),
            ToolCommands::Cache(args) => args.execute(sink, session, global),
            ToolCommands::Coreutils(args) => args.execute(),
            ToolCommands::Completions(args) => completions::execute(args),
            ToolCommands::ConfigSchema(args) => config_schema::execute(args),
            ToolCommands::BuildFmt(args) => build_fmt::execute(args, sink, session, global),
            ToolCommands::BuildLsp(args) => build_lsp::execute(args, sink, session, global),
            ToolCommands::ResolvePlugins(args) => {
                resolve_plugins::execute(args, sink, session, global)
            }
            ToolCommands::Plugin(args) => args.execute(sink, session, global),
            ToolCommands::ProbeNative(args) => probe_native::execute(args),
            ToolCommands::Telemetry(args) => args.execute(),
        }
    }
}
