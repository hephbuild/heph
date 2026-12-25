use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::{RunLog, exit_failure, output_logging_stderr};
use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as TPath};
use hplugin::driver::targetdef::{
    CacheConfig, DependentsKey, Input, InputMode, InputOrigin, Output, TargetDef, UnrunKey,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, HostPath,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::{RemoteCache, Spec, SpecStruct, dependents_key, parse_cache_history};
use hproc::proc_exec::{self, StreamId};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

mod pin;

pub const DRIVER_NAME: &str = "nix";

/// Bump to invalidate every cached nix-driver artifact whenever the def shape
/// or wrapper-script format changes.
///
/// v2: switched from one Output group with N FilePaths to N Output groups
/// each with 1 FilePath, so the tool can be referenced without a `|<program>`
/// selector. Cached v1 entries have a single-group shape that the new code
/// path treats as one binary — bump to force recompute.
///
/// v3: the run declares the env's store path as a host path, so the engine
/// rebuilds an entry whose store path is gone instead of serving it; and each
/// wrapper checks its program exists before exec'ing it, exiting 127 with a
/// `heph run --force` hint when it does not. A v2 entry declares nothing and
/// would never be checked, so it is rebuilt once.
///
/// v4 ([`LOCKED_FORMAT_VERSION`]): a target whose refs are locked is evaluated
/// with [`PURE_EVAL_FLAGS`]. An unlocked one runs as it did, so it stays on v3
/// and keeps its key.
///
/// A change to what both write moves both constants, each to a number neither
/// has had. `format_version_pins_the_bytes` fails on a change that needs it.
const DRIVER_FORMAT_VERSION: u32 = 3;

/// [`DRIVER_FORMAT_VERSION`] of a target whose refs are locked.
const LOCKED_FORMAT_VERSION: u32 = 4;

/// Passed to every nix command of a target whose refs are locked: a `nix.conf`
/// could otherwise turn pure evaluation off, or give the evaluation builtins
/// that read the host, and the output would not follow from the config.
const PURE_EVAL_FLAGS: &[&str] = &[
    "--pure-eval",
    "--option",
    "allow-unsafe-native-code-during-evaluation",
    "false",
    "--option",
    "plugin-files",
    "",
];

const NIX_TOOL_ADDR: &str = "//@heph/bin:nix";

pub struct Driver {
    home_dir: PathBuf,
}

impl Driver {
    pub fn new(home_dir: PathBuf) -> Self {
        Self { home_dir }
    }
}

#[derive(Clone, serde::Serialize)]
struct NixDef {
    nixpkgs: String,
    /// sorted at parse time so hash is order-independent
    packages: Vec<String>,
    /// sorted at parse time so hash is order-independent
    programs: Vec<String>,
    system: String,
    allow_import_from_derivation: bool,
}

impl NixDef {
    /// Why the output is not decided by this config alone; `None` when every
    /// ref in it is locked to a commit.
    fn unlocked(&self) -> Option<pin::Unlocked<'_>> {
        pin::unlocked(&self.nixpkgs, &self.packages, &self.system)
    }

    /// What every nix command that evaluates gets, after its subcommand.
    fn eval_flags(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.unlocked().is_none() {
            flags.extend_from_slice(PURE_EVAL_FLAGS);
        }
        if !self.allow_import_from_derivation {
            flags.extend(["--option", "allow-import-from-derivation", "false"]);
        }
        flags
    }
}

/// Hashes the `nixpkgs` ref as written, not the commit it resolves to. An
/// unlocked ref (`nixos-unstable`) is therefore resolved again on every run:
/// the first, one after cache eviction, `--force`, and every stale-miss
/// re-run. That is sound, since the dependents of such a target always fold
/// its hashout, so a newer resolution rebuilds them rather than serving stale
/// output, but not reproducible. A ref locked to a commit resolves to one
/// nixpkgs everywhere, and only there may dependents be keyed on the `hashin`
/// ([`NixCache`]).
impl Hash for NixDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let version = match self.unlocked() {
            Some(_) => DRIVER_FORMAT_VERSION,
            None => LOCKED_FORMAT_VERSION,
        };
        version.hash(state);
        self.nixpkgs.hash(state);
        self.packages.hash(state);
        self.programs.hash(state);
        self.system.hash(state);
        if !self.allow_import_from_derivation {
            "allow_import_from_derivation=false".hash(state);
        }
    }
}

/// The `cache` of a `nix` target. Narrower than the shared `cache` attribute:
/// the files hold paths of this machine's nix store, so they never go to the
/// remote cache, and the local cache is always on.
#[derive(Debug, SpecStruct)]
struct NixCache {
    /// The files are never sent, so `False` changes nothing. `True` is refused:
    /// they only work on this machine. `"hashout"`: the hashes of the output
    /// go to the remote cache, and dependents are keyed on them. Refused when a
    /// ref is not locked to a commit, and beside `"key_on": "inputs"`.
    remote: Option<RemoteCache>,
    /// What dependents are keyed on. `"inputs"`: this target's options, so a
    /// machine whose dependents are cached never runs nix; the default when
    /// every ref is locked to a commit and `remote` is not `"hashout"`, and
    /// refused when one is not locked. `"output"`: the scripts it wrote, so
    /// nix runs on every machine that needs a dependent's key, unless `remote`
    /// is `"hashout"`.
    key_on: Option<DependentsKey>,
    /// How many cache revisions to retain. Default 1.
    #[spec(default = 1u32, parse = parse_cache_history)]
    history: u32,
}

/// The target's [`CacheConfig`], given why its refs are `unlocked` (`None`
/// when they are not).
fn cache_config(
    cache: Option<NixCache>,
    unlocked: Option<&pin::Unlocked<'_>>,
) -> anyhow::Result<CacheConfig> {
    let (remote, key_on, history) =
        cache.map_or((None, None, 1), |c| (c.remote, c.key_on, c.history));
    anyhow::ensure!(
        remote != Some(RemoteCache::Files),
        "`cache.remote = True` cannot go on a nix target: its files hold paths of this machine's \
         nix store. Drop `remote`, or set \"hashout\" to share the hashes of its output"
    );
    let asked = dependents_key(remote, key_on)?;
    if let (Some(mode), Some(reason)) = (asked.and_then(DependentsKey::unrun), unlocked) {
        anyhow::bail!(
            "{mode} needs an output that this target's options alone decide, and {reason}, so it \
             could change with nothing telling the dependents. To keep it, {}; or drop `{}`",
            reason.fix(),
            match mode {
                UnrunKey::Inputs => "key_on",
                UnrunKey::PublishedHashout => "remote",
            }
        );
    }
    let dependents_key = asked.unwrap_or(match unlocked {
        Some(_) => DependentsKey::Hashout,
        None => DependentsKey::Hashin,
    });
    Ok(CacheConfig {
        history,
        dependents_key,
        ..CacheConfig::on(false)
    })
}

/// The line an unlocked target writes to its own log, once nix resolved its
/// `nixpkgs` to `locked`: it answers "why does nix still run here".
fn unlocked_note(reason: &pin::Unlocked<'_>, locked: &str) -> String {
    let pinned = match reason {
        pin::Unlocked::Nixpkgs(_) => pin::pinned_ref(locked),
        pin::Unlocked::System(_) | pin::Unlocked::Packages { .. } => None,
    };
    let fix = match pinned {
        Some(pinned) => format!("to pin what this run used: nixpkgs = \"{pinned}\""),
        None => format!("to avoid it, {}", reason.fix()),
    };
    format!("nix runs on every machine that uses this target, because {reason}; {fix}\n")
}

/// Config for a `nix` target. `#[derive(Spec)]` provides the parser and the LSP
/// schema. `packages`/`programs` presence is enforced by `required`; their
/// non-emptiness is checked in `parse` (a present empty list is still invalid).
#[derive(Spec)]
struct NixSpec {
    /// nixpkgs flake reference (required). Pin a full commit, as in
    /// `github:NixOS/nixpkgs/<commit>`: every machine then builds the same
    /// packages, and dependents can be remote hits without nix running.
    #[spec(required)]
    nixpkgs: String,
    /// Nix packages to provide (required, non-empty).
    #[spec(required)]
    packages: Vec<String>,
    /// Programs to expose from the packages (required, non-empty).
    #[spec(required)]
    programs: Vec<String>,
    /// Nix system (e.g. `aarch64-darwin`); defaults to the host.
    #[spec(ty = ParamType::String)]
    system: Option<String>,
    /// Whether evaluating the packages may build a derivation and read its
    /// output. Default true; `False` makes nix refuse it.
    #[spec(default = true)]
    allow_import_from_derivation: bool,
    /// `{"key_on": "inputs" | "output", "remote": "hashout" | False,
    /// "history": int}`: what dependents are keyed on, whether the hashes of
    /// the output are shared, and how many revisions to keep. Never hashed.
    cache: Option<NixCache>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

/// Map host (ARCH, OS) to nix system triple. Unknown combos bail loudly so
/// def.hash always contains a concrete system — otherwise an x86_64-linux
/// build would cache-hit an aarch64-darwin entry and the wrapper would
/// exec the wrong-arch binary.
fn host_nix_system() -> anyhow::Result<String> {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    let nix_arch = match arch {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "x86" => "i686",
        other => anyhow::bail!("nix driver: unsupported host arch `{other}`"),
    };
    let nix_os = match os {
        "linux" => "linux",
        "macos" => "darwin",
        other => anyhow::bail!("nix driver: unsupported host os `{other}`"),
    };
    Ok(format!("{nix_arch}-{nix_os}"))
}

/// Pass through the host env vars nix needs to:
/// - find the user store / channels / support tools (`HOME`, `USER`, `NIX_PATH`,
///   `XDG_CACHE_HOME`, `PATH`)
/// - validate TLS for flake fetches (`NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`,
///   `SSL_CERT_DIR`, `CURL_CA_BUNDLE`) — needed when the host has a
///   non-default CA bundle (corporate MITM proxy, nixos system cert path, …)
/// - route through corporate proxies (`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`
///   + lowercase variants; curl honors both)
fn passthrough_nix_env() -> Vec<(OsString, OsString)> {
    let mut out = Vec::new();
    for name in &[
        "HOME",
        "USER",
        "NIX_PATH",
        "XDG_CACHE_HOME",
        "PATH",
        "NIX_SSL_CERT_FILE",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "https_proxy",
        "http_proxy",
        "no_proxy",
    ] {
        if let Ok(v) = std::env::var(name) {
            out.push((OsString::from(name), OsString::from(v)));
        }
    }
    out
}

/// `nix flake metadata` for `url`.
fn metadata_args(url: &str, eval_flags: &[&str]) -> Vec<OsString> {
    [
        "--extra-experimental-features",
        "nix-command flakes",
        "flake",
        "metadata",
        "--json",
        "--no-update-lock-file",
        "--no-write-lock-file",
    ]
    .iter()
    .chain(eval_flags)
    .chain(&[url])
    .map(OsString::from)
    .collect()
}

/// `nix build` for `expr`, its result linked at `out_link`.
fn build_args(expr: &str, out_link: &Path, eval_flags: &[&str]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--extra-experimental-features".into(),
        "nix-command flakes".into(),
        "build".into(),
        "--expr".into(),
        expr.into(),
        "--out-link".into(),
        out_link.into(),
        "--print-out-paths".into(),
        // jvns: skip lock-file churn when iterating locally.
        "--no-update-lock-file".into(),
        "--no-write-lock-file".into(),
        // Deliberately NOT `--impure`: disables the flake eval cache.
    ];
    args.extend(eval_flags.iter().map(OsString::from));
    args
}

/// Resolve a (possibly mutable) flake URL to its locked form via
/// `nix flake metadata --json`. Output `.url` is the immutable URL containing
/// the resolved rev / narHash, suitable for `getFlake` in pure-eval mode.
async fn lock_flake_url(
    nix_bin: &str,
    url: &str,
    eval_flags: &[&str],
    log: Option<&mut RunLog<'_>>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<String> {
    let args = metadata_args(url, eval_flags);

    // setsid=false: nix is a single-process invocation; the supervisor's
    // direct-pid kill is sufficient on hard-shutdown.
    let spec = proc_exec::Spec {
        program: PathBuf::from(nix_bin),
        args,
        env: passthrough_nix_env(),
        cwd: std::env::current_dir().context("current_dir for nix flake metadata")?,
        stdin: proc_exec::StdioSpec::Null,
        stdout: proc_exec::StdioSpec::Piped,
        stderr: proc_exec::StdioSpec::Piped,
        setsid: false,
        ctty: false,
    };

    let captured = log.is_some();
    // nix's stderr (fetching, evaluation) is the log; its stdout is the answer.
    let output = output_logging_stderr(log, spec, ctoken)
        .await
        .context("wait for nix flake metadata")?;
    if !output.status.success() {
        return Err(exit_failure(
            &output,
            captured,
            format!("nix flake metadata failed for {url}"),
        ));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parse nix flake metadata json")?;
    let locked = v
        .get("url")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow::anyhow!("nix flake metadata json missing `url` field"))?;
    Ok(locked.to_string())
}

fn build_nix_expr(
    locked_flake_url: &str,
    system: &str,
    packages: &[String],
    env_name: &str,
) -> String {
    // packages spliced as raw nix; user controls the syntax. system quoted as a
    // single attr path component (e.g. legacyPackages."x86_64-linux") so triples
    // containing `-` parse correctly. Flake URL must be locked (contain rev /
    // narHash) so `getFlake` works without `--impure`.
    let paths = packages.join(" ");
    format!(
        "let flake = builtins.getFlake \"{}\"; pkgs = flake.legacyPackages.\"{}\"; \
         in pkgs.buildEnv {{ name = \"{}\"; paths = [ {} ]; }}",
        locked_flake_url, system, env_name, paths
    )
}

/// Sanitize an Addr's format into a string usable as a derivation `name` attr.
fn sanitize_env_name(addr_str: &str) -> String {
    let mut out = String::with_capacity(addr_str.len() + 6);
    out.push_str("heph-");
    for c in addr_str.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

/// The one store path `nix build --print-out-paths` printed. `buildEnv` has a
/// single output, so anything but one non-empty line is refused rather than
/// guessed at.
fn parse_out_path(stdout: &[u8]) -> anyhow::Result<&str> {
    let text = std::str::from_utf8(stdout).context("nix build stdout not utf-8")?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let path = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("nix build produced empty store path"))?;
    anyhow::ensure!(
        lines.next().is_none(),
        "nix build printed more than one store path: {text:?}"
    );
    Ok(path)
}

/// Quote `s` as one POSIX shell word.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The wrapper for one program. It checks the program is still there before
/// exec'ing it: a store path collected after the entry was cached would
/// otherwise fail as a bare "not found", with nothing pointing at the fix.
fn wrapper_script(target_bin: &str, addr: &str) -> String {
    let bin = sh_quote(target_bin);
    let missing = sh_quote(&format!(
        "{target_bin} missing (its nix store path was collected); re-run to rebuild it, \
         or: heph run --force {addr}"
    ));
    format!(
        "#!/bin/sh\n\
         [ -e {bin} ] || {{ printf '%s\\n' {missing} >&2; exit 127; }}\n\
         exec {bin} \"$@\"\n"
    )
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        NixSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = NixSpec::from(&req.target_spec.config)?;
        let mut packages = spec.packages;
        let mut programs = spec.programs;
        let system = match spec.system {
            Some(s) => s,
            None => host_nix_system()?,
        };

        if packages.is_empty() {
            anyhow::bail!("nix driver requires `packages` (non-empty list)");
        }
        if programs.is_empty() {
            anyhow::bail!("nix driver requires `programs` (non-empty list)");
        }

        // Sort so hash is order-independent. Sorting also keeps the generated
        // nix expression deterministic, which matters for nix's eval cache.
        packages.sort();
        programs.sort();

        let def = NixDef {
            nixpkgs: spec.nixpkgs,
            packages,
            programs,
            system,
            allow_import_from_derivation: spec.allow_import_from_derivation,
        };
        let unlocked = def.unlocked();
        let cache = cache_config(spec.cache, unlocked.as_ref())?;
        let locked = unlocked.is_none();

        let nix_tool = Input {
            dep_name: String::new(),
            r#ref: TargetAddr::parse(NIX_TOOL_ADDR, &PkgBuf::from(""))
                .with_context(|| format!("parse {NIX_TOOL_ADDR}"))?,
            mode: InputMode::Tool,
            // What lets a locked target whose dependents need no run of it
            // leave it unhashed.
            origin: InputOrigin::Driver,
            origin_id: "nix".to_string(),
            annotations: std::collections::BTreeMap::from([(
                "unpack_root".to_string(),
                "tools".to_string(),
            )]),
            // Its output is the path of this machine's nix. A locked target's
            // output does not depend on it, and its key is to be the same on
            // every machine.
            hashed: !locked,
            runtime: true,
        };

        // One Output group per program (group name = program name). Each output
        // has a single FilePath. Required because the engine's tool-input check
        // (`engine/link.rs`) refuses a tool target that resolves to more than
        // one FilePath across the selected output groups — so consumers must
        // pick a specific program via `tools = ["//pkg:env|<program>"]`.
        let pkg = req.target_spec.addr.package.as_str();
        let outputs: Vec<Output> = def
            .programs
            .iter()
            .map(|p| {
                let path = if pkg.is_empty() {
                    format!("bin/{p}")
                } else {
                    format!("{pkg}/bin/{p}")
                };
                Output {
                    group: p.clone(),
                    paths: vec![TPath {
                        content: Content::FilePath(path),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }
            })
            .collect();

        let hash = {
            let mut h = Xxh3Default::new();
            def.hash(&mut h);
            req.target_spec.addr.format().hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: vec![nix_tool],
                outputs,
                cache,
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def::<NixDef>();
        let addr_str = req.request.target.addr.format();
        // Under `log_capture` the request's writers are the run's log. An older
        // host gets no log from this driver, as before.
        let mut log = req
            .request
            .log_capture
            .then(|| RunLog::from_request(&mut req.request, "log.txt"));

        // Resolve nix binary from the staged tool input list.
        let nix_bin = {
            use std::io::BufRead as _;
            let managed = req
                .inputs
                .iter()
                .find(|m| m.input.origin_id == "nix")
                .ok_or_else(|| anyhow::anyhow!("nix driver: `nix` tool input not found"))?;
            let list_path = managed.require_list_path()?;
            // Never the list's path: its name carries the origin id (O1).
            let f = std::fs::File::open(list_path).context("open the nix tool list")?;
            std::io::BufReader::new(f)
                .lines()
                .find(|l| l.as_ref().is_ok_and(|s| !s.is_empty()))
                .ok_or_else(|| anyhow::anyhow!("nix driver: nix tool list is empty"))??
        };

        // gcroot symlink path. `nix build --out-link <p>` registers <p> as an
        // indirect auto-gcroot, so the resolved store path + its closure
        // survive `nix-collect-garbage` for as long as the symlink exists.
        let gcroots_dir = self.home_dir.join("nix-gcroots");
        tokio::fs::create_dir_all(&gcroots_dir)
            .await
            .with_context(|| format!("create gcroots dir {:?}", gcroots_dir))?;
        let gcroot_path = gcroots_dir.join(req.request.target.addr.hash_str());
        // `nix build --out-link` refuses to overwrite an existing path.
        match tokio::fs::remove_file(&gcroot_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("remove stale gcroot {:?}", gcroot_path));
            }
        }

        // Lock the user-supplied flake URL. `builtins.getFlake` refuses
        // unlocked (mutable) refs like `github:foo/bar/main` without `--impure`;
        // we deliberately don't use `--impure` because it disables the flake
        // eval cache (the single biggest avoidable eval cost — jvns).
        // `nix flake metadata --json <url>` resolves to an immutable URL
        // (containing rev / narHash) which `getFlake` accepts in pure mode.
        let eval_flags = def.eval_flags();
        let locked_flake_url =
            lock_flake_url(&nix_bin, &def.nixpkgs, &eval_flags, log.as_mut(), ctoken)
                .await
                .with_context(|| format!("lock flake url {}", def.nixpkgs))?;
        if let (Some(reason), Some(log)) = (def.unlocked(), log.as_mut()) {
            let note = unlocked_note(&reason, &locked_flake_url);
            log.write(StreamId::Stderr, note.as_bytes()).await;
        }

        let env_name = sanitize_env_name(&addr_str);
        let expr = build_nix_expr(&locked_flake_url, &def.system, &def.packages, &env_name);
        let args = build_args(&expr, &gcroot_path, &eval_flags);

        // setsid=false: see comment in lock_flake_url for the rationale.
        let spec = proc_exec::Spec {
            program: PathBuf::from(&nix_bin),
            args,
            env: passthrough_nix_env(),
            cwd: req.sandbox_pkg_dir.clone(),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Piped,
            stderr: proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };

        // nix's stderr (build progress) is the log; its stdout is the store path.
        let output = output_logging_stderr(log.as_mut(), spec, ctoken)
            .await
            .with_context(|| format!("wait for nix build for {addr_str}"))?;

        if !output.status.success() {
            return Err(exit_failure(
                &output,
                log.is_some(),
                format!("nix build failed for {addr_str}"),
            ));
        }

        let store_path = parse_out_path(&output.stdout)?;
        // The env's store path is the one host path the outputs depend on:
        // every wrapper execs under it, and its closure holds everything the
        // programs reference, which nix never collects while it is live (I2).
        let env_path = HostPath::new(store_path).with_context(|| {
            format!("nix build for {addr_str} printed store path {store_path:?}")
        })?;

        // Write one wrapper per program into the sandbox so the bridge can
        // collect them into the output tar.
        let bin_dir = req.sandbox_pkg_dir.join("bin");
        tokio::fs::create_dir_all(&bin_dir)
            .await
            .with_context(|| format!("create {:?}", bin_dir))?;

        for program in &def.programs {
            let target_bin = format!("{}/bin/{program}", env_path.as_str());
            tokio::fs::metadata(&target_bin).await.with_context(|| {
                format!("program `{program}` not present at {target_bin} after nix build")
            })?;
            let wrapper = wrapper_script(&target_bin, &addr_str);
            let wrapper_path = bin_dir.join(program);
            tokio::fs::write(&wrapper_path, wrapper.as_bytes())
                .await
                .with_context(|| format!("write wrapper {:?}", wrapper_path))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut perm = tokio::fs::metadata(&wrapper_path).await?.permissions();
                perm.set_mode(0o755);
                tokio::fs::set_permissions(&wrapper_path, perm).await?;
            }
        }

        // The bridge appends the collected tar artifact based on `outputs[]`
        // with `collect: true`. Nothing to add here.
        Ok(ManagedRunResponse {
            host_paths: vec![env_path],
            artifacts: vec![],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn ctoken() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    fn driver() -> Driver {
        Driver::new(PathBuf::from("/tmp/nix-driver-test-home"))
    }

    fn nix_available() -> bool {
        std::process::Command::new("nix")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    macro_rules! require_nix {
        () => {
            if !nix_available() {
                eprintln!("skipping: nix not in PATH");
                return;
            }
        };
    }

    fn make_parse_req(addr: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr).unwrap(),
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        }
    }

    fn basic_config() -> HashMap<String, Value> {
        HashMap::from([
            (
                "nixpkgs".to_string(),
                Value::String("github:NixOS/nixpkgs/abc".to_string()),
            ),
            (
                "packages".to_string(),
                Value::List(vec![Value::String("pkgs.ripgrep".to_string())]),
            ),
            (
                "programs".to_string(),
                Value::List(vec![Value::String("rg".to_string())]),
            ),
        ])
    }

    #[tokio::test]
    async fn parse_requires_nixpkgs() {
        require_nix!();
        let d = driver();
        let mut cfg = basic_config();
        cfg.remove("nixpkgs");
        let err = d
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(err.to_string().contains("nixpkgs"), "{err}");
    }

    #[tokio::test]
    async fn parse_requires_packages() {
        require_nix!();
        let d = driver();
        let mut cfg = basic_config();
        cfg.remove("packages");
        let err = d
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(err.to_string().contains("packages"), "{err}");
    }

    #[tokio::test]
    async fn parse_requires_programs() {
        require_nix!();
        let d = driver();
        let mut cfg = basic_config();
        cfg.remove("programs");
        let err = d
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(err.to_string().contains("programs"), "{err}");
    }

    #[tokio::test]
    async fn parse_rejects_unknown_keys() {
        require_nix!();
        let d = driver();
        let mut cfg = basic_config();
        cfg.insert("bogus".to_string(), Value::String("x".to_string()));
        let err = d
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[tokio::test]
    async fn parse_declares_nix_tool_input() {
        require_nix!();
        let d = driver();
        let res = d
            .parse(make_parse_req("//pkg:t", basic_config()), &ctoken())
            .await
            .unwrap();
        assert_eq!(res.target_def.inputs.len(), 1);
        let i = &res.target_def.inputs[0];
        assert!(matches!(i.mode, InputMode::Tool));
        assert_eq!(i.origin_id, "nix");
        assert_eq!(i.r#ref.r#ref.package.as_str(), "@heph/bin");
        assert_eq!(i.r#ref.r#ref.name, "nix");
    }

    #[tokio::test]
    async fn parse_outputs_one_group_per_program() {
        require_nix!();
        let d = driver();
        let mut cfg = basic_config();
        cfg.insert(
            "programs".to_string(),
            Value::List(vec![
                Value::String("rg".to_string()),
                Value::String("fd".to_string()),
            ]),
        );
        let res = d
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap();
        // One Output group per program — each with exactly 1 FilePath. The
        // engine's tool-input link check rejects multi-FilePath tool targets,
        // so consumers must pick a single program via `|<program>`.
        assert_eq!(res.target_def.outputs.len(), 2);
        let groups: Vec<&str> = res
            .target_def
            .outputs
            .iter()
            .map(|o| o.group.as_str())
            .collect();
        // Sorted (programs sorted at parse): fd before rg.
        assert_eq!(groups, vec!["fd", "rg"]);
        for output in &res.target_def.outputs {
            assert_eq!(
                output.paths.len(),
                1,
                "group `{}` must have exactly 1 FilePath",
                output.group
            );
            let p = &output.paths[0];
            match &p.content {
                Content::FilePath(s) => {
                    assert_eq!(s, &format!("pkg/bin/{}", output.group));
                }
                other => panic!("expected FilePath, got {other}"),
            }
            assert!(p.collect, "wrapper outputs must be collected by the bridge");
        }
    }

    #[tokio::test]
    async fn parse_sets_cache_flags() {
        require_nix!();
        let d = driver();
        let res = d
            .parse(make_parse_req("//pkg:t", basic_config()), &ctoken())
            .await
            .unwrap();
        assert!(res.target_def.cache.enabled);
        assert!(
            !res.target_def.cache.remote_enabled,
            "wrappers point at host-local /nix/store; remote cache must stay disabled"
        );
    }

    async fn hash_of(cfg: HashMap<String, Value>) -> Vec<u8> {
        driver()
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap()
            .target_def
            .hash
    }

    #[tokio::test]
    async fn hash_changes_with_nixpkgs() {
        require_nix!();
        let a = hash_of(basic_config()).await;
        let mut cfg = basic_config();
        cfg.insert(
            "nixpkgs".to_string(),
            Value::String("github:NixOS/nixpkgs/zzz".to_string()),
        );
        let b = hash_of(cfg).await;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn hash_changes_with_packages() {
        require_nix!();
        let a = hash_of(basic_config()).await;
        let mut cfg = basic_config();
        cfg.insert(
            "packages".to_string(),
            Value::List(vec![Value::String("pkgs.fd".to_string())]),
        );
        let b = hash_of(cfg).await;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn hash_changes_with_programs() {
        require_nix!();
        let a = hash_of(basic_config()).await;
        let mut cfg = basic_config();
        cfg.insert(
            "programs".to_string(),
            Value::List(vec![Value::String("fd".to_string())]),
        );
        let b = hash_of(cfg).await;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn hash_changes_with_system() {
        require_nix!();
        let a = hash_of(basic_config()).await;
        let mut cfg = basic_config();
        cfg.insert(
            "system".to_string(),
            Value::String("riscv64-linux".to_string()),
        );
        let b = hash_of(cfg).await;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn explicit_system_differs_from_host_default() {
        require_nix!();
        let host_hash = hash_of(basic_config()).await;
        // Pick a system the host is provably not running on.
        let other = if host_nix_system().unwrap() == "aarch64-darwin" {
            "x86_64-linux"
        } else {
            "aarch64-darwin"
        };
        let mut cfg = basic_config();
        cfg.insert("system".to_string(), Value::String(other.to_string()));
        let other_hash = hash_of(cfg).await;
        assert_ne!(
            host_hash, other_hash,
            "system MUST be in def.hash so x86 builds don't cache-hit arm entries"
        );
    }

    #[tokio::test]
    async fn hash_is_order_independent_for_packages_and_programs() {
        require_nix!();
        let mut cfg_a = basic_config();
        cfg_a.insert(
            "packages".to_string(),
            Value::List(vec![
                Value::String("pkgs.fd".to_string()),
                Value::String("pkgs.ripgrep".to_string()),
            ]),
        );
        cfg_a.insert(
            "programs".to_string(),
            Value::List(vec![
                Value::String("fd".to_string()),
                Value::String("rg".to_string()),
            ]),
        );

        let mut cfg_b = basic_config();
        cfg_b.insert(
            "packages".to_string(),
            Value::List(vec![
                Value::String("pkgs.ripgrep".to_string()),
                Value::String("pkgs.fd".to_string()),
            ]),
        );
        cfg_b.insert(
            "programs".to_string(),
            Value::List(vec![
                Value::String("rg".to_string()),
                Value::String("fd".to_string()),
            ]),
        );

        let a = hash_of(cfg_a).await;
        let b = hash_of(cfg_b).await;
        assert_eq!(a, b);
    }

    #[test]
    fn nix_expr_contains_packages_and_system() {
        require_nix!();
        let locked = "github:NixOS/nixpkgs/abc1234?narHash=sha256-xxx";
        let packages = vec!["pkgs.ripgrep".to_string(), "pkgs.fd".to_string()];
        let expr = build_nix_expr(locked, "x86_64-linux", &packages, "heph-test");
        assert!(expr.contains(locked), "{expr}");
        assert!(expr.contains("legacyPackages.\"x86_64-linux\""), "{expr}");
        assert!(expr.contains("pkgs.ripgrep"), "{expr}");
        assert!(expr.contains("pkgs.fd"), "{expr}");
        assert!(expr.contains("buildEnv"), "{expr}");
    }

    #[test]
    fn sanitize_env_name_replaces_unsafe_chars() {
        require_nix!();
        assert_eq!(sanitize_env_name("//pkg/sub:tool"), "heph-__pkg_sub_tool");
        assert_eq!(sanitize_env_name("a-b_c.d"), "heph-a-b_c.d");
    }
}

/// A stand-in `nix` for the run tests: a shell script handed to the driver as
/// its staged `nix` tool, plus a fake store path holding `rg` and `fd`. Its
/// behaviour is read from control files at each call, so one test can change
/// it between runs, and it appends each call's arguments to `calls`.
#[cfg(test)]
mod fake {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hdriver_support::driver_managed::ManagedRunInput;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::{RunInput, RunRequest, inputartifact, outputartifact};
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    pub(super) const STORE_TOKEN: &str = "STORE-PATH-MARKER";
    pub(super) const REF: &str = "github:o/r/main";
    pub(super) const LOCKED: &str = "github:o/r/STORE-PATH-MARKER-locked";
    /// What the driver itself logs for [`REF`], a branch.
    pub(super) const NOTE: &str = "nix runs on every machine that uses this target, because \
        `nixpkgs = \"github:o/r/main\"` does not name one full commit; \
        to avoid it, pin it: nixpkgs = \"github:o/r/<40-digit commit>\" \
        (`nix flake metadata` prints the commit)\n";

    pub(super) struct Fake {
        pub(super) dir: tempfile::TempDir,
        pub(super) nix: PathBuf,
        pub(super) store: PathBuf,
    }

    impl Fake {
        /// `flake metadata` prints a progress line, then `{"url": LOCKED}`.
        /// The build prints a progress line, then the store path.
        pub(super) fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = dir.path().join(format!("{STORE_TOKEN}-env"));
            std::fs::create_dir_all(store.join("bin")).expect("mkdir store");
            for p in ["rg", "fd"] {
                std::fs::write(store.join("bin").join(p), b"").expect("write program");
            }
            let d = sh_quote(&dir.path().display().to_string());
            let s = sh_quote(&store.display().to_string());
            let nix = dir.path().join("nix");
            std::fs::write(
                &nix,
                format!(
                    "#!/bin/sh\n\
                     d={d}\n\
                     printf '%s\\n' \"$*\" >> \"$d/calls\"\n\
                     case \"$*\" in\n\
                     *'flake metadata'*) echo 'fetching flake' >&2; cat \"$d/meta.json\" ;;\n\
                     *build*) echo 'building env' >&2\n\
                       if [ -e \"$d/build_sleep\" ]; then sleep 30; fi\n\
                       if [ -e \"$d/build_fail\" ]; then \
                         echo 'error: builder for env failed' >&2; exit 1; fi\n\
                       echo {s} ;;\n\
                     esac\n"
                ),
            )
            .expect("write nix");
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&nix, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let fake = Self { dir, nix, store };
            fake.set_meta(&format!("{{\"url\":\"{LOCKED}\"}}"));
            fake
        }

        fn flag(&self, name: &str, on: bool) {
            let p = self.dir.path().join(name);
            if on {
                std::fs::write(&p, b"").expect("set flag");
            } else if p.exists() {
                std::fs::remove_file(&p).expect("clear flag");
            }
        }

        /// The build prints an error line and exits 1.
        pub(super) fn fail_build(&self, on: bool) {
            self.flag("build_fail", on);
        }

        /// What `nix flake metadata --json` prints.
        pub(super) fn set_meta(&self, json: &str) {
            std::fs::write(self.dir.path().join("meta.json"), json).expect("write meta");
        }

        pub(super) fn sandbox(&self) -> PathBuf {
            self.dir.path().join("sandbox")
        }

        /// The driver's home, `<home>/nix-driver` in production.
        pub(super) fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }
    }

    pub(super) async fn target_def() -> TargetDef {
        target_def_with(&["rg"]).await
    }

    pub(super) async fn target_def_with(programs: &[&str]) -> TargetDef {
        let config = HashMap::from([
            ("nixpkgs".to_string(), Value::String(REF.to_string())),
            (
                "packages".to_string(),
                Value::List(vec![Value::String("pkgs.ripgrep".to_string())]),
            ),
            (
                "programs".to_string(),
                Value::List(
                    programs
                        .iter()
                        .map(|p| Value::String((*p).to_string()))
                        .collect(),
                ),
            ),
        ]);
        let req = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr("//pkg:t").expect("addr"),
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        };
        Driver::new(PathBuf::from("/nonexistent"))
            .parse(req, &StdCancellationToken::new())
            .await
            .expect("parse")
            .target_def
    }

    /// Run the driver against `fake`; returns the result and what reached the
    /// request's stdout and stderr writers.
    pub(super) async fn run(
        fake: &Fake,
        log_capture: bool,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        let def = target_def().await;
        run_def(fake, &def, log_capture, &StdCancellationToken::new()).await
    }

    /// Run `def` against `fake` under `ctoken`.
    pub(super) async fn run_def(
        fake: &Fake,
        def: &TargetDef,
        log_capture: bool,
        ctoken: &StdCancellationToken,
    ) -> (anyhow::Result<ManagedRunResponse>, String, String) {
        let id = "test".to_string();
        let sandbox = fake.sandbox();
        let pkg = sandbox.join("ws/pkg");
        std::fs::create_dir_all(&pkg).expect("mkdir pkg");
        let list = sandbox.join("nix.list");
        std::fs::write(&list, format!("{}\n", fake.nix.display())).expect("write list");
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        let mut request = RunRequest::new(&id, def, &sandbox);
        request.log_capture = log_capture;
        request.stdout = Some(&mut out);
        request.stderr = Some(&mut err);
        let req = ManagedRunRequest {
            request,
            sandbox_dir: sandbox.clone(),
            sandbox_ws_dir: sandbox.join("ws"),
            sandbox_pkg_dir: pkg,
            inputs: vec![ManagedRunInput {
                input: RunInput {
                    artifact: inputartifact::InputArtifact {
                        r#type: inputartifact::Type::Dep,
                        origin_id: "nix".to_string(),
                        content: Arc::new(outputartifact::OutputArtifact {
                            group: String::new(),
                            name: String::new(),
                            r#type: outputartifact::Type::Output,
                            content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                                data: vec![],
                                path: String::new(),
                                x: false,
                            }),
                            hashout: "test".to_string(),
                        }),
                    },
                    origin_id: "nix".to_string(),
                    source_addr: parse_addr("//@heph/bin:nix").expect("addr"),
                    filters: vec![],
                    annotations: std::collections::BTreeMap::new(),
                },
                list_path: Some(list),
                unpack_root: sandbox.join("ws"),
            }],
        };
        let res = Driver::new(fake.home()).run(req, ctoken).await;
        (
            res,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }
}

/// Where nix's output goes: its stderr is the run's log, its stdout (flake
/// metadata, a store path) is data and never the log.
#[cfg(test)]
mod log_tests {
    use super::fake::{Fake, NOTE, STORE_TOKEN, run};
    use hplugin::error::ProcessFailed;

    /// Under `log_capture` the flake lock's and the build's progress reach the
    /// log; the flake metadata and the store path (stdout) never do, and the
    /// driver still builds from them.
    #[tokio::test]
    async fn nix_progress_reaches_the_log_and_its_answers_never_do() {
        let fake = Fake::new();
        let (res, out, err) = run(&fake, true).await;
        let res = res.expect("run");
        assert!(res.artifacts.is_empty(), "no Log artifact crosses");
        assert_eq!(err, format!("fetching flake\n{NOTE}building env\n"));
        assert_eq!(out, "", "nix's stdout is data, never the log");
        assert!(!err.contains(STORE_TOKEN), "{err}");
        let wrapper = std::fs::read_to_string(fake.sandbox().join("ws/pkg/bin/rg"))
            .expect("the wrapper is built from the store path");
        assert!(
            wrapper.contains(&fake.store.display().to_string()),
            "{wrapper}"
        );
        assert!(!fake.sandbox().join("log.txt").exists());
    }

    /// A failed build under `log_capture`: nix's stderr is in the log, and the
    /// error is the exit status, naming no log path and not repeating it. An
    /// older host keeps today's error, with stderr in the message, and its
    /// writers see nothing.
    #[tokio::test]
    async fn a_failed_build_is_logged_under_log_capture_and_unchanged_without() {
        let fake = Fake::new();
        fake.fail_build(true);
        let (res, out, err) = run(&fake, true).await;
        let Err(e) = res else {
            panic!("the build fails")
        };
        assert!(
            e.chain()
                .any(|c| c.downcast_ref::<ProcessFailed>().is_some()),
            "{e:#}"
        );
        assert!(hplugin::error::failure_log(&e).is_none(), "{e:#}");
        let msg = format!("{e:#}");
        assert!(msg.contains("nix build failed for //pkg:t"), "{msg}");
        assert!(!msg.contains("builder for env failed"), "{msg}");
        assert_eq!(
            err,
            format!("fetching flake\n{NOTE}building env\nerror: builder for env failed\n")
        );
        assert_eq!(out, "");

        let (res, out, err) = run(&fake, false).await;
        let Err(e) = res else {
            panic!("the build fails")
        };
        let msg = format!("{e:#}");
        assert!(
            msg.contains(
                "nix build failed for //pkg:t: building env\nerror: builder for env failed"
            ),
            "{msg}"
        );
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
        assert!(!fake.sandbox().join("log.txt").exists());
    }
}

/// The env's store path is declared as the run's one host path, and every
/// wrapper depends on nothing outside it.
#[cfg(test)]
mod host_path_tests {
    use super::fake::{Fake, run, run_def, target_def_with};
    use super::*;
    use hcore::hasync::StdCancellationToken;

    /// The run response carries exactly the path `--print-out-paths` printed.
    #[tokio::test]
    async fn nix_declares_env_path() {
        let fake = Fake::new();
        let (res, _, _) = run(&fake, false).await;
        let res = res.expect("run");
        let store = fake.store.to_str().expect("utf-8 store path");
        assert_eq!(
            res.host_paths,
            vec![HostPath::new(store).expect("host path")]
        );
    }

    /// The program path each wrapper checks and execs.
    fn wrapper_target(wrapper: &str) -> &str {
        let exec = wrapper
            .lines()
            .find_map(|l| l.strip_prefix("exec '"))
            .unwrap_or_else(|| panic!("no exec line in {wrapper}"));
        exec.strip_suffix("' \"$@\"")
            .unwrap_or_else(|| panic!("unexpected exec line in {wrapper}"))
    }

    /// Every wrapper execs a program under the declared path, so the one path
    /// covers the whole output (I2).
    #[tokio::test]
    async fn nix_wrappers_all_under_declared_path() {
        let fake = Fake::new();
        let def = target_def_with(&["rg", "fd"]).await;
        let (res, _, _) = run_def(&fake, &def, false, &StdCancellationToken::new()).await;
        let res = res.expect("run");
        let [declared] = res.host_paths.as_slice() else {
            panic!("one host path, got {:?}", res.host_paths)
        };
        let under = format!("{}/", declared.as_str());
        for program in ["fd", "rg"] {
            let wrapper = std::fs::read_to_string(fake.sandbox().join("ws/pkg/bin").join(program))
                .expect("wrapper");
            let target = wrapper_target(&wrapper);
            assert!(target.starts_with(&under), "{target} not under {under}");
            assert_eq!(target, format!("{under}bin/{program}"));
        }
    }

    /// A wrapper whose program is gone exits 127, naming the path and the
    /// command that rebuilds it; with the program present it execs it.
    #[tokio::test]
    async fn wrapper_checks_its_program_before_exec() {
        let dir = tempfile::tempdir().expect("tempdir");
        let program = dir.path().join("it's here");
        std::fs::write(&program, "#!/bin/sh\necho ran \"$@\"\n").expect("write program");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let program = program.to_str().expect("utf-8");
        let wrapper = dir.path().join("wrapper");
        std::fs::write(&wrapper, wrapper_script(program, "//pkg:t")).expect("write wrapper");

        let out = std::process::Command::new("/bin/sh")
            .arg(&wrapper)
            .arg("a b")
            .output()
            .expect("run wrapper");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran a b\n");

        std::fs::remove_file(program).expect("remove program");
        let out = std::process::Command::new("/bin/sh")
            .arg(&wrapper)
            .output()
            .expect("run wrapper");
        assert_eq!(out.status.code(), Some(127), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            format!(
                "{program} missing (its nix store path was collected); re-run to rebuild it, \
                 or: heph run --force //pkg:t\n"
            )
        );
    }
}

/// What a ref locked to a commit changes: the cache default, the key, the
/// flags nix gets and the log. None of it needs nix.
#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "tests assert inside `anyhow::Result` bodies so setup failures carry context"
)]
mod locked_tests {
    use super::fake::{Fake, REF, run_def};
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    fn pinned() -> Value {
        Value::String(format!("github:NixOS/nixpkgs/{REV}"))
    }

    fn cache(entries: &[(&str, Value)]) -> (&'static str, Value) {
        let map = entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        ("cache", Value::Map(map))
    }

    fn list(items: &[&str]) -> Value {
        Value::List(items.iter().map(|s| Value::String((*s).into())).collect())
    }

    /// Parses a target over the pinned nixpkgs, `with` set over its config.
    async fn parse(with: &[(&str, Value)]) -> anyhow::Result<TargetDef> {
        let mut config = HashMap::from([
            ("nixpkgs".to_owned(), pinned()),
            ("packages".to_owned(), list(&["pkgs.ripgrep"])),
            ("programs".to_owned(), list(&["rg"])),
            ("system".to_owned(), Value::String("x86_64-linux".into())),
        ]);
        config.extend(with.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
        let req = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr("//pkg:t")?,
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        };
        Ok(Driver::new(PathBuf::from("/nonexistent"))
            .parse(req, &StdCancellationToken::new())
            .await?
            .target_def)
    }

    fn unlocked() -> (&'static str, Value) {
        ("nixpkgs", Value::String(REF.to_owned()))
    }

    /// I6, I7: only a locked target keys its dependents on its `hashin` and
    /// leaves the path of nix out of its own key; both still stage nix.
    #[tokio::test]
    async fn parse_locked_and_unlocked() -> anyhow::Result<()> {
        let foreign = list(&["(builtins.getFlake \"github:o/r/main\").x"]);
        for (with, locked) in [
            (vec![], true),
            (vec![unlocked()], false),
            (vec![("packages", foreign)], false),
        ] {
            let def = parse(&with).await?;
            let want = if locked {
                DependentsKey::Hashin
            } else {
                DependentsKey::Hashout
            };
            assert_eq!(def.cache.dependents_key, want, "{with:?}");
            let [nix] = def.inputs.as_slice() else {
                panic!("one input, got {}", def.inputs.len())
            };
            assert_eq!((nix.hashed, nix.runtime), (!locked, true), "{with:?}");
        }
        Ok(())
    }

    /// Every accepted `cache`, and the files stay off the remote in all.
    #[tokio::test]
    async fn nix_cache_values() -> anyhow::Result<()> {
        let remote = |v: Value| cache(&[("remote", v)]);
        let hashout = || Value::String("hashout".to_owned());
        let hashout_and = |key_on: &str| {
            cache(&[
                ("remote", hashout()),
                ("key_on", Value::String(key_on.to_owned())),
            ])
        };
        let key_on = |v: &str| cache(&[("key_on", Value::String(v.to_owned()))]);
        let history = || cache(&[("history", Value::Int(3))]);
        for (with, key, revisions) in [
            (vec![], DependentsKey::Hashin, 1),
            (vec![key_on("inputs")], DependentsKey::Hashin, 1),
            (vec![key_on("output")], DependentsKey::Hashout, 1),
            (
                vec![unlocked(), key_on("output")],
                DependentsKey::Hashout,
                1,
            ),
            // The files are never sent, so saying so changes nothing.
            (vec![remote(Value::Bool(false))], DependentsKey::Hashin, 1),
            (vec![remote(hashout())], DependentsKey::PublishedHashout, 1),
            (
                vec![hashout_and("output")],
                DependentsKey::PublishedHashout,
                1,
            ),
            (vec![history()], DependentsKey::Hashin, 3),
            (vec![unlocked()], DependentsKey::Hashout, 1),
            (vec![unlocked(), history()], DependentsKey::Hashout, 3),
            (
                vec![unlocked(), remote(Value::Bool(false))],
                DependentsKey::Hashout,
                1,
            ),
        ] {
            let got = parse(&with).await?.cache;
            assert!(got.enabled && !got.remote_enabled, "{with:?}");
            assert_eq!(
                (got.dependents_key, got.history),
                (key, revisions),
                "{with:?}"
            );
        }
        for (with, needle) in [
            (vec![remote(Value::Bool(true))], "this machine's nix store"),
            (
                vec![unlocked(), remote(Value::Bool(true))],
                "this machine's nix store",
            ),
            (
                vec![unlocked(), key_on("inputs")],
                "nixpkgs = \"github:o/r/<40-digit commit>\"",
            ),
            // The refusal gives the remedy of its own reason.
            (
                vec![
                    ("packages", list(&["(fetchTarball \"https://h/x\")"])),
                    key_on("inputs"),
                ],
                "To keep it, take packages from `pkgs` only; or drop `key_on`",
            ),
            (
                vec![
                    ("packages", list(&["(fetchTarball \"https://h/x\")"])),
                    remote(hashout()),
                ],
                "To keep it, take packages from `pkgs` only; or drop `remote`",
            ),
            (
                vec![unlocked(), remote(hashout())],
                "`cache.remote = \"hashout\"` needs an output",
            ),
            (
                vec![unlocked(), hashout_and("output")],
                "`cache.remote = \"hashout\"` needs an output",
            ),
            (
                vec![hashout_and("inputs")],
                "`cache.remote = \"hashout\"` cannot go with `cache.key_on = \"inputs\"`",
            ),
            (vec![key_on("hashin")], "key_on"),
            (vec![cache(&[("history", Value::Int(0))])], "history"),
            (vec![cache(&[("enabled", Value::Bool(false))])], "enabled"),
            (
                vec![cache(&[("max_age_local", Value::String("1h".to_owned()))])],
                "max_age_local",
            ),
            (vec![("cache", Value::Bool(false))], "cache"),
        ] {
            let Err(e) = parse(&with).await else {
                panic!("accepted: {with:?}")
            };
            let msg = format!("{e:#}");
            assert!(msg.contains(needle), "{with:?}: {msg}");
        }
        Ok(())
    }

    /// Whatever can change the output moves the key; what only says how to
    /// cache it does not.
    #[tokio::test]
    async fn nix_config_moves_the_hashin() -> anyhow::Result<()> {
        let base = parse(&[]).await?.hash;
        let other_commit = format!("github:NixOS/nixpkgs/{}", REV.replace('0', "9"));
        for with in [
            ("nixpkgs", Value::String(other_commit)),
            ("packages", list(&["pkgs.fd"])),
            ("programs", list(&["fd"])),
            ("system", Value::String("aarch64-darwin".into())),
            ("allow_import_from_derivation", Value::Bool(false)),
        ] {
            assert_ne!(
                parse(std::slice::from_ref(&with)).await?.hash,
                base,
                "{with:?}"
            );
        }
        for with in [
            ("allow_import_from_derivation", Value::Bool(true)),
            cache(&[("remote", Value::Bool(false)), ("history", Value::Int(2))]),
        ] {
            assert_eq!(
                parse(std::slice::from_ref(&with)).await?.hash,
                base,
                "{with:?}"
            );
        }
        Ok(())
    }

    /// An unlocked target keeps the key it had before a locked one could be
    /// told apart, so neither it nor its dependents run again on upgrade.
    ///
    /// The hashes are not this code's: they were printed by `parse` of the
    /// driver as it was on master before `cache` came to it (its `mod.rs`,
    /// built as a second module of this crate) for the same configs.
    #[tokio::test]
    async fn an_unlocked_target_keeps_its_def_hash() -> anyhow::Result<()> {
        let foreign = list(&["(builtins.getFlake \"github:o/r/main\").x"]);
        let system = Value::String("x\".y".to_owned());
        for (with, want) in [
            (unlocked(), "878c90547ef9ff62"),
            (("packages", foreign), "996f333574437544"),
            (("system", system), "1c9f7be629f03619"),
        ] {
            let def = parse(std::slice::from_ref(&with)).await?;
            assert_eq!(String::from_utf8(def.hash)?, want, "{with:?}");
        }
        // Master's hash of the locked config: its key has to move, since nix
        // now evaluates it with other flags.
        assert_ne!(parse(&[]).await?.hash, b"61032951f537321a");
        Ok(())
    }

    /// D4: bytes of a wrapper and arguments of a build, beside the versions
    /// that invalidate them. If this fails, bump `DRIVER_FORMAT_VERSION` and
    /// `LOCKED_FORMAT_VERSION` (only the latter for the flags) and update it
    /// here: machines on two heph versions share dependents' results, and the
    /// version is all that keeps their keys apart.
    #[tokio::test]
    async fn format_version_pins_the_bytes() -> anyhow::Result<()> {
        let wrapper = wrapper_script("/nix/store/abc-env/bin/rg", "//pkg:t");
        let def = parse(&[]).await?;
        let flags = def.def::<NixDef>().eval_flags();
        let expr = build_nix_expr("URL", "SYSTEM", &["pkgs.ripgrep".to_owned()], "NAME");
        let build = build_args(&expr, Path::new("LINK"), &flags);
        assert_eq!((DRIVER_FORMAT_VERSION, LOCKED_FORMAT_VERSION), (3, 4));
        // What an unlocked target adds to the arguments below.
        let moving = parse(&[unlocked()]).await?;
        assert!(moving.def::<NixDef>().eval_flags().is_empty());
        assert_eq!(
            wrapper,
            "#!/bin/sh\n\
             [ -e '/nix/store/abc-env/bin/rg' ] || { printf '%s\\n' \
             '/nix/store/abc-env/bin/rg missing (its nix store path was collected); \
             re-run to rebuild it, or: heph run --force //pkg:t' >&2; exit 127; }\n\
             exec '/nix/store/abc-env/bin/rg' \"$@\"\n"
        );
        assert_eq!(
            build,
            [
                "--extra-experimental-features",
                "nix-command flakes",
                "build",
                "--expr",
                "let flake = builtins.getFlake \"URL\"; pkgs = flake.legacyPackages.\"SYSTEM\"; \
                 in pkgs.buildEnv { name = \"NAME\"; paths = [ pkgs.ripgrep ]; }",
                "--out-link",
                "LINK",
                "--print-out-paths",
                "--no-update-lock-file",
                "--no-write-lock-file",
                "--pure-eval",
                "--option",
                "allow-unsafe-native-code-during-evaluation",
                "false",
                "--option",
                "plugin-files",
                "",
            ]
        );
        Ok(())
    }

    /// The hash of a run's packed wrapper, which is what machines share for a
    /// `cache.remote = "hashout"` target. If this fails, do not only update
    /// the hash: bump `DRIVER_FORMAT_VERSION` and `LOCKED_FORMAT_VERSION`,
    /// each to a number neither has had. Without that, machines on two heph
    /// versions publish different hashes under one key.
    ///
    /// The store path is the only part of the wrapper that is replaced: the
    /// fake's is in a temporary directory. The file keeps the mode and the
    /// place the driver gave it.
    #[cfg(unix)]
    #[tokio::test]
    async fn format_version_pins_the_packed_hash() -> anyhow::Result<()> {
        use hdriver_support::driver_managed::collect_outputs;
        use std::os::unix::fs::PermissionsExt as _;

        let ctoken = StdCancellationToken::new();
        // Nothing of the file but its bytes and its executable bit counts: the
        // second pass has the mode of another umask, another mtime, another
        // temporary directory and another `hashin`.
        for (hashin, other_file_metadata) in [("a", false), ("b", true)] {
            let fake = Fake::new();
            let def = parse(&[]).await?;
            let (res, _, _) = run_def(&fake, &def, false, &ctoken).await;
            res?;
            let ws = fake.sandbox().join("ws");
            let wrapper = ws.join("pkg/bin/rg");
            let store = fake.store.display().to_string();
            let text = std::fs::read_to_string(&wrapper)?;
            assert!(text.contains(&store), "{text}");
            std::fs::write(&wrapper, text.replace(&store, "/nix/store/abc-env"))?;
            if other_file_metadata {
                std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;
                std::fs::File::open(&wrapper)?.set_modified(std::time::UNIX_EPOCH)?;
            }
            let packed = collect_outputs(&def, hashin, &ws, &fake.sandbox(), None, &ctoken).await?;
            let packed: Vec<_> = packed
                .iter()
                .map(|a| (a.group.as_str(), a.hashout.as_str()))
                .collect();
            assert_eq!(packed, [("rg", "5fbf9fe8664793b5")], "{hashin}");
        }
        assert_eq!((DRIVER_FORMAT_VERSION, LOCKED_FORMAT_VERSION), (3, 4));
        Ok(())
    }

    /// D11, D12: both nix commands of a locked target evaluate purely, an
    /// unlocked one keeps the flags it had, and refusing import-from-derivation
    /// applies to either.
    #[tokio::test]
    async fn eval_flags_reach_every_nix_command() -> anyhow::Result<()> {
        const PURE: &str = "--pure-eval --option allow-unsafe-native-code-during-evaluation false \
                            --option plugin-files ";
        const NO_IFD: &str = "--option allow-import-from-derivation false";
        let no_ifd = || ("allow_import_from_derivation", Value::Bool(false));
        for (with, pure, refuses_ifd) in [
            (vec![], true, false),
            (vec![no_ifd()], true, true),
            (vec![unlocked()], false, false),
            (vec![unlocked(), no_ifd()], false, true),
        ] {
            let fake = Fake::new();
            let def = parse(&with).await?;
            let (res, _, _) = run_def(&fake, &def, false, &StdCancellationToken::new()).await;
            res?;
            let calls = std::fs::read_to_string(fake.dir.path().join("calls"))?;
            assert_eq!(calls.lines().count(), 2, "{calls}");
            for call in calls.lines() {
                assert_eq!(call.contains(PURE), pure, "{with:?}: {call}");
                assert_eq!(call.contains(NO_IFD), refuses_ifd, "{with:?}: {call}");
            }
        }
        Ok(())
    }

    /// D10: the log of an unlocked target says why nix runs and what to write
    /// instead; a locked one says nothing.
    #[tokio::test]
    async fn an_unlocked_ref_says_so() -> anyhow::Result<()> {
        let foreign = list(&["(builtins.getFlake \"github:o/r/main\").x"]);
        let tarball = "https://h/x.tar.gz";
        for (with, resolved, want) in [
            (vec![], format!("github:NixOS/nixpkgs/{REV}"), None),
            (
                vec![unlocked()],
                format!("github:o/r/{REV}?narHash=sha256-a%3D"),
                Some(format!(
                    "`nixpkgs = \"github:o/r/main\"` does not name one full commit; \
                     to pin what this run used: nixpkgs = \"github:o/r/{REV}\"\n"
                )),
            ),
            (
                vec![("nixpkgs", Value::String(tarball.to_owned()))],
                format!("{tarball}?narHash=sha256-a%3D"),
                Some(
                    "is not in a form heph accepts as pinned; to avoid it, name the repository \
                     and a commit in one of these forms: \
                     `github:<owner>/<repo>/<40-digit commit>`, \
                     `git+https://<host>/<path>?rev=<40-digit commit>`, \
                     `git+ssh://<host>/<path>?rev=<40-digit commit>`\n"
                        .to_owned(),
                ),
            ),
            (
                vec![("packages", foreign)],
                format!("github:NixOS/nixpkgs/{REV}"),
                Some(
                    "that `nixpkgs` does not pin; to avoid it, take packages from `pkgs` only\n"
                        .to_owned(),
                ),
            ),
        ] {
            let fake = Fake::new();
            fake.set_meta(&format!("{{\"url\":\"{resolved}\"}}"));
            let def = parse(&with).await?;
            let (res, _, log) = run_def(&fake, &def, true, &StdCancellationToken::new()).await;
            res?;
            let note = log
                .strip_prefix("fetching flake\n")
                .and_then(|l| l.strip_suffix("building env\n"))
                .unwrap_or_else(|| panic!("nix's own output is kept: {log}"));
            match want {
                None => assert_eq!(note, "", "{with:?}"),
                Some(want) => {
                    assert!(note.ends_with(&want), "{with:?}: {note}");
                    assert_eq!(note.lines().count(), 1, "{note}");
                }
            }
        }
        Ok(())
    }
}
