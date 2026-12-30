//! The runner registry: named implementations, and how one gets picked.
//!
//! Two identifiers do two different jobs. A consumer names an **address**
//! (`runner = "//tools/devenv:runner"`), which is what reaches the cache key —
//! only a target has a hashout. The `runner.json` at that address names an
//! **implementation** (`"runner": "devenv"`), which is what selects code.
//!
//! ```text
//! target        runner = "//tools/devenv:runner"   ← an ADDRESS
//!    ↓          hashed input, built before hashin
//! runner.json   { "runner": "devenv", "config": {…} }   ← a NAME
//!    ↓          registry lookup
//! plugin        whichever component registered "devenv"
//! ```
//!
//! The builtin `local` and `wrap` runners are registered here like any other,
//! so there is no mode discriminant beside the name and a third-party runner is
//! a peer of the builtins rather than a special case.

use crate::SpecRewrite;
use crate::client::{ClientEndpoint, ClientRoute};
use crate::config::{RunnerConfig, WrapConfig};
use hcore::hasync::Cancellable;
use serde::Deserialize as _;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

/// What a runner is told about the exec it is rewriting.
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RunnerCtx<'a> {
    /// Canonical address of the runner target, for diagnostics.
    pub addr: &'a str,
    /// The environment digest the runner target declared.
    pub fingerprint: &'a str,
    /// The runner-specific half of `runner.json`, unvalidated.
    pub config: &'a serde_json::Value,
    /// Directories that the target has to see under the same paths, and write
    /// to: its sandbox is in one of them. A runner whose environment has files
    /// of its own (a container) hands them on, and keeps one environment for
    /// each set. Sorted, each once; they are paths of this machine, so they
    /// reach no key. Empty where heph does not say: a plugin over today's
    /// interface is not told.
    pub visible_dirs: &'a [PathBuf],
    /// The engine's request that the command runs for, to name in a log line.
    /// `None` where there is none, and for a question about a route.
    pub request_id: Option<&'a str>,
    /// Cancellation for anything slow (an agent runner starting a session).
    pub ctoken: &'a (dyn Cancellable + Send + Sync),
    /// The target's stdin, stdout and stderr are one terminal it may treat as
    /// its own: a `--shell`, an entrypoint on the PTY heph owns, or a `--raw`
    /// entrypoint whose inherited stdin, stdout and stderr are all terminals.
    /// One redirected stream makes it false.
    ///
    /// Read-only. The terminal is the caller's contract with the process it
    /// spawns (`setsid`/`ctty`, see `SpecRewrite`), not the runner's to change
    /// — but a runner that moves the target behind another transport has to
    /// hand a terminal through itself (`docker exec -t`), or the tool on the
    /// far side sees a pipe and no resize ever reaches it.
    pub tty: bool,
}

impl<'a> RunnerCtx<'a> {
    /// Without a terminal, a request or directories to see.
    pub fn new(
        addr: &'a str,
        fingerprint: &'a str,
        config: &'a serde_json::Value,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> Self {
        Self {
            addr,
            fingerprint,
            config,
            visible_dirs: &[],
            request_id: None,
            ctoken,
            tty: false,
        }
    }
}

/// A named way of running a process somewhere other than plainly here.
#[async_trait::async_trait]
pub trait ExecRunner: Send + Sync {
    /// The name a `runner.json` selects this implementation by.
    fn name(&self) -> &str;

    /// Rewrite the spec. May be slow on first use if it has a session to start.
    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite>;

    /// Whether this runner puts the target into an environment of its own.
    ///
    /// Decides one thing: whether the driver's fallback `PATH` may be reinstated
    /// when neither the target nor the runner produced one here (see
    /// [`crate::PathPolicy`]). An agent runner answers yes — its environment is
    /// the agent's `environ`, which this process cannot see, so reinstating a
    /// fallback would put the driver's `/usr/bin` ahead of the environment the
    /// target asked to run in and let a host-installed tool shadow it.
    fn supplies_environment(&self) -> bool {
        false
    }

    /// Whether a target run through this runner keeps reading the presented
    /// credential files it started with, whatever heph writes over them later.
    ///
    /// heph refreshes a presented credential file ahead of its expiry by
    /// renaming a new file over it (`docs/CREDENTIALS.md`, "Refresh ahead"). A
    /// runner that reaches the sandbox as a directory at the same path — the
    /// host itself, or a container bind-mounting a parent directory — sees the
    /// rename and answers `false`. One that copies the files somewhere else, or
    /// bind-mounts a single file, keeps the old one, and answers `true`: the
    /// refresh is then reported as `snapshot_only{runner_pinned}` rather than
    /// `refreshed`, because the target never sees it.
    ///
    /// Defaults to `true`: a runner that has not said what it does is assumed
    /// to pin, so an event never claims a refresh the target may not see.
    ///
    /// Constant per runner, and outside `runner.json`: it never reaches a
    /// fingerprint, a hashout or any cache key.
    fn pins_presented_files(&self) -> bool {
        true
    }

    /// What says how a target reaches this host, for a runner that knows:
    /// `Some(self)` and an `impl` of [`HostRoute`]. The answer is the same for
    /// as long as the runner is there.
    ///
    /// The default fails closed: a runner that has not said how a target
    /// reaches this host is taken to be unable to, and heph refuses a run whose
    /// credentials need it.
    fn host_route(&self) -> Option<&dyn HostRoute> {
        None
    }

    /// Release anything held open — a session, a container.
    ///
    /// Called once, when the engine ends, on a thread of its own beside every
    /// other runner's. The engine waits 10 seconds for all of them together,
    /// then goes on without the ones that have not returned.
    ///
    /// Synchronous, because `Engine`'s `Drop` calls it too. It cannot be
    /// left to the runner's own `Drop`: the registry is reachable from a
    /// process-global (the installed host), and Rust never runs destructors for
    /// statics. A runner relying on `Drop` therefore leaks its processes on
    /// every exit — and a leaked agent that inherited a descriptor can hang
    /// whatever is reading it.
    ///
    /// Best-effort and idempotent: it runs during teardown, where there is
    /// nowhere to report an error to.
    fn shutdown(&self) {}

    /// Whether [`shutdown`](Self::shutdown) waits for nothing, so that it can
    /// run on the thread that ends the engine, without one of its own.
    ///
    /// For heph's own runners, whose shutdown is a few system calls: an engine
    /// that has nothing else to end starts no thread. Never true of a plugin's.
    fn shutdown_is_prompt(&self) -> bool {
        false
    }
}

/// How the targets of a runner reach this host ([`ExecRunner::host_route`]).
#[async_trait::async_trait]
pub trait HostRoute: Send + Sync {
    /// How a process inside a target run through this runner, as `ctx`
    /// configures it, reaches `endpoint` on this host (see [`crate::client`]).
    ///
    /// Asked at run time, before the target's command starts, and only for a
    /// run whose credentials are presented through such an endpoint: a run
    /// that needs none asks nothing. The engine refuses the run on
    /// [`ClientRoute::Unreachable`], naming the credential, the runner and
    /// the reason. A runner answers from what it knows of where the target
    /// actually runs — the container runner asks its daemon — so the answer
    /// may cost a query; it is never cached by the engine and never reaches
    /// `runner.json`, a fingerprint or any key.
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute;
}

impl dyn ExecRunner + '_ {
    /// [`HostRoute::route_to_client`], and no route from a runner that has none.
    pub async fn route_to_client(
        &self,
        ctx: &RunnerCtx<'_>,
        endpoint: &ClientEndpoint,
    ) -> ClientRoute {
        match self.host_route() {
            Some(route) => route.route_to_client(ctx, endpoint).await,
            None => ClientRoute::unreachable(format!(
                "the exec runner `{}` does not say how a process it runs reaches this host",
                self.name()
            )),
        }
    }
}

/// The route of the builtins (`local`, `wrap`, `session`), whose targets are
/// processes on this host.
pub(crate) struct OnThisHost;

#[async_trait::async_trait]
impl HostRoute for OnThisHost {
    async fn route_to_client(&self, _: &RunnerCtx<'_>, _: &ClientEndpoint) -> ClientRoute {
        ClientRoute::Direct
    }
}

/// Every runner this host knows, by name.
///
/// Name collisions are a hard error at registration, matching how the engine
/// treats drivers (`insert_driver`) and providers (`try_register_provider`) —
/// all three are looked up by name, unlike hooks, which are only ever fanned
/// out to and so need no uniqueness guard.
#[derive(Default, Clone)]
pub struct RunnerRegistry {
    by_name: BTreeMap<String, Arc<dyn ExecRunner>>,
    /// [`RunnerCtx::visible_dirs`] of every call.
    visible_dirs: Vec<PathBuf>,
    /// Of each plugin that is loaded without its runners, why.
    left_out: Vec<String>,
}

impl RunnerRegistry {
    /// A plugin is loaded without its runners, for the reason `why`. All
    /// plugins' runners share one space of names, so whoever names a runner
    /// that is not there is told of each such plugin.
    pub fn leave_out(&mut self, why: String) {
        self.left_out.push(why);
    }

    /// Says which directories every target has to see
    /// ([`RunnerCtx::visible_dirs`]), in any order.
    pub fn set_visible_dirs(&mut self, mut dirs: Vec<PathBuf>) {
        dirs.sort_unstable();
        dirs.dedup();
        self.visible_dirs = dirs;
    }

    /// A registry with the builtins (`local`, `wrap`) already in it.
    pub fn with_builtins() -> Self {
        let mut r = Self::default();
        // Inserted directly rather than through `register`: the map starts
        // empty and the two builtin names differ, so there is no collision to
        // check for, and `register`'s `Result` would only be discarded. A third
        // builtin shadowing one of these is caught by
        // `the_builtins_are_all_registered` below.
        r.by_name.insert("local".to_string(), Arc::new(LocalRunner));
        r.by_name.insert("wrap".to_string(), Arc::new(WrapRunner));
        r
    }

    pub fn register(&mut self, runner: Arc<dyn ExecRunner>) -> anyhow::Result<()> {
        let name = runner.name().to_string();
        if self.by_name.contains_key(&name) {
            anyhow::bail!(
                "exec runner '{name}' is registered twice. Runner names are looked up by \
                 `runner.json`, so two components claiming one name would make which \
                 implementation runs a target depend on load order."
            );
        }
        self.by_name.insert(name, runner);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn ExecRunner>> {
        self.by_name.get(name)
    }

    /// Every registered runner, in no particular order.
    pub fn runners(&self) -> impl Iterator<Item = &Arc<dyn ExecRunner>> {
        self.by_name.values()
    }

    /// Registered names, sorted. Surfaced in the unknown-runner diagnostic and
    /// by `heph inspect`.
    pub fn names(&self) -> Vec<&str> {
        self.by_name.keys().map(String::as_str).collect()
    }

    /// Validate a parsed config against this registry.
    ///
    /// Called at *resolution* time — as soon as the runner target's output is
    /// available, which is before `hashin` exists and therefore before any
    /// consumer executes. Validating at spawn instead would surface a typo as a
    /// mid-build failure on an arbitrary target.
    pub fn validate(&self, addr: &str, cfg: &RunnerConfig) -> anyhow::Result<()> {
        if self.get(&cfg.runner).is_none() {
            if !self.left_out.is_empty() {
                anyhow::bail!(
                    "runner {addr}: no exec runner named '{}' is registered. Known runners: {}. {}",
                    cfg.runner,
                    self.names().join(", "),
                    self.left_out.join(". ")
                );
            }
            anyhow::bail!(
                "runner {addr}: no exec runner named '{}' is registered. Known runners: {}. \
                 A runner shipped by a plugin is only available once that plugin is loaded — \
                 check the `plugins:` list in .hephconfig2.",
                cfg.runner,
                self.names().join(", ")
            );
        }
        Ok(())
    }

    /// Ask the runner `cfg` names how a target it runs reaches `endpoint`
    /// ([`ExecRunner::route_to_client`]). A config this registry refuses
    /// (no runner by that name) is [`ClientRoute::Unreachable`]: the answer
    /// fails closed, and the run would fail on the same refusal anyway.
    pub async fn route_to_client(
        &self,
        addr: &str,
        cfg: &RunnerConfig,
        endpoint: &ClientEndpoint,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> ClientRoute {
        if let Err(e) = self.validate(addr, cfg) {
            return ClientRoute::unreachable(format!("{e:#}"));
        }
        let Some(runner) = self.get(&cfg.runner) else {
            return ClientRoute::unreachable(format!("runner {addr}: '{}' vanished", cfg.runner));
        };
        let ctx = RunnerCtx {
            addr,
            fingerprint: &cfg.fingerprint,
            config: &cfg.config,
            visible_dirs: &self.visible_dirs,
            request_id: None,
            ctoken,
            tty: false,
        };
        runner.route_to_client(&ctx, endpoint).await
    }

    /// Dispatch a rewrite to the named runner, for the engine's request
    /// `request_id`.
    pub async fn prepare(
        &self,
        request_id: Option<&str>,
        addr: &str,
        cfg: &RunnerConfig,
        rewrite: SpecRewrite,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<crate::PrepareOutcome> {
        self.validate(addr, cfg)?;
        let runner = self
            .get(&cfg.runner)
            .ok_or_else(|| anyhow::anyhow!("runner {addr}: '{}' vanished", cfg.runner))?;
        let ctx = RunnerCtx {
            addr,
            fingerprint: &cfg.fingerprint,
            config: &cfg.config,
            visible_dirs: &self.visible_dirs,
            request_id,
            ctoken,
            tty,
        };
        Ok(crate::PrepareOutcome {
            rewrite: runner.prepare(&ctx, rewrite).await?,
            supplies_environment: runner.supplies_environment(),
        })
    }
}

/// The builtin identity runner.
///
/// Reachable by name for a runner target that deliberately opts out (a
/// per-package override of a workspace-wide default). The common local path
/// never gets here — it short-circuits in `prepare` before any resolution.
struct LocalRunner;

#[async_trait::async_trait]
impl ExecRunner for LocalRunner {
    fn name(&self) -> &str {
        "local"
    }

    fn shutdown_is_prompt(&self) -> bool {
        true
    }

    /// The target reads the presented files where heph renames them.
    fn pins_presented_files(&self) -> bool {
        false
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(&OnThisHost)
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        Ok(rewrite)
    }
}

/// The builtin static-rewrite runner: argv prefix plus environment.
struct WrapRunner;

#[async_trait::async_trait]
impl ExecRunner for WrapRunner {
    fn name(&self) -> &str {
        "wrap"
    }

    fn shutdown_is_prompt(&self) -> bool {
        true
    }

    /// The prefix runs here, on the paths the driver computed: the target
    /// reads the presented files where heph renames them.
    fn pins_presented_files(&self) -> bool {
        false
    }

    /// The prefix is a process on this host, and so is the target it runs.
    /// A prefix that moves the target somewhere else (`docker run …`) is
    /// opaque here: such a runner belongs in a runner of its own, which can
    /// answer for where it runs.
    fn host_route(&self) -> Option<&dyn HostRoute> {
        Some(&OnThisHost)
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        mut rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let cfg = WrapConfig::deserialize(ctx.config)
            .map_err(|e| anyhow::anyhow!("runner {}: parse wrap config: {e}", ctx.addr))?;

        if !cfg.prefix.is_empty() {
            // The prefix's head becomes the program; the original program
            // becomes its first argument. `program` is not merely argv[0] —
            // it is the path `execve` resolves — so it has to move.
            let mut argv: Vec<OsString> = Vec::with_capacity(cfg.prefix.len() + rewrite.args.len());
            for p in cfg.prefix.iter().skip(1) {
                argv.push(OsString::from(p));
            }
            argv.push(rewrite.program.clone().into_os_string());
            argv.append(&mut rewrite.args);
            rewrite.args = argv;
            let head = cfg
                .prefix
                .first()
                .ok_or_else(|| anyhow::anyhow!("runner {}: empty wrap prefix", ctx.addr))?;
            rewrite.program = std::path::PathBuf::from(head);
        }

        // The config's environment is the *base*, and the target's own values
        // go on top — the rule every runner follows: `session` puts the
        // request over the agent's environ, `oci` puts `docker exec -e` over
        // the image's env. A target that declares a variable gets what it
        // declared even when the environment has an opinion, and a runner
        // cannot silently replace a credential or scratch variable that
        // would otherwise be a refused collision.
        //
        // `PATH` is the exception, as everywhere: it is a list both sides
        // contribute to, so the runner's is handed back and `hexecrunner`
        // composes it behind the target's entries.
        let base = |key: &OsString, env: &[(OsString, OsString)]| {
            key == "PATH" || !env.iter().any(|(k, _)| k == key)
        };
        for (k, v) in &cfg.env {
            let k = OsString::from(k);
            if base(&k, &rewrite.env) {
                set_env(&mut rewrite.env, k, OsString::from(v));
            }
        }

        // Unhashed pull-through, only when the host actually has the variable.
        // Never overwrites something the config set, nor the target's own.
        for name in &cfg.runtime_pass_env {
            if cfg.env.contains_key(name) {
                continue;
            }
            let k = OsString::from(name);
            if base(&k, &rewrite.env)
                && let Some(v) = std::env::var_os(name)
            {
                set_env(&mut rewrite.env, k, v);
            }
        }

        Ok(rewrite)
    }
}

/// Set or replace a variable in a cleared-env list, preserving position on
/// replace so the resulting order is stable across runs.
pub(crate) fn set_env(env: &mut Vec<(OsString, OsString)>, key: OsString, value: OsString) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = value;
    } else {
        env.push((key, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::path::PathBuf;

    /// Set or clear a process env var for a test.
    ///
    /// Behind a helper so the `unsafe` sits in one place with one safety
    /// comment, rather than as bare statements the safety-comment lints
    /// disagree about at the tail of a function.
    fn set_test_env(key: &str, value: Option<&str>) {
        match value {
            // SAFETY: the test process is single-threaded with respect to the
            // environment — no other test in this crate reads or writes it.
            Some(v) => unsafe { std::env::set_var(key, v) },
            // SAFETY: as above.
            None => unsafe { std::env::remove_var(key) },
        }
    }

    fn rewrite() -> SpecRewrite {
        SpecRewrite {
            program: PathBuf::from("/bin/echo"),
            args: vec![OsString::from("hi")],
            env: vec![(OsString::from("A"), OsString::from("1"))],
            cwd: PathBuf::from("/sandbox"),
        }
    }

    fn cfg(runner: &str, config: serde_json::Value) -> RunnerConfig {
        RunnerConfig {
            version: 1,
            fingerprint: "fp".to_string(),
            runner: runner.to_string(),
            config,
        }
    }

    async fn run(c: &RunnerConfig, r: SpecRewrite) -> anyhow::Result<SpecRewrite> {
        let reg = RunnerRegistry::with_builtins();
        let ctoken = StdCancellationToken::new();
        reg.prepare(None, "//x:r", c, r, false, &ctoken)
            .await
            .map(|outcome| outcome.rewrite)
    }

    #[tokio::test]
    async fn local_is_the_identity() {
        let out = run(&cfg("local", serde_json::Value::Null), rewrite())
            .await
            .expect("local");
        assert_eq!(out.program, PathBuf::from("/bin/echo"));
        assert_eq!(out.args, vec![OsString::from("hi")]);
    }

    /// The prefix's head must become `program`, not just argv[0] — `program` is
    /// the path `execve` resolves, so leaving it pointing at the target's
    /// command would run the command and ignore the wrapper entirely.
    #[tokio::test]
    async fn wrap_moves_the_program_into_argv() {
        let out = run(
            &cfg(
                "wrap",
                serde_json::json!({"prefix": ["/usr/bin/devenv", "shell", "--"]}),
            ),
            rewrite(),
        )
        .await
        .expect("wrap");
        assert_eq!(out.program, PathBuf::from("/usr/bin/devenv"));
        assert_eq!(
            out.args,
            vec![
                OsString::from("shell"),
                OsString::from("--"),
                OsString::from("/bin/echo"),
                OsString::from("hi"),
            ]
        );
    }

    /// The rule every runner follows: the environment is the base and the
    /// target's own values go on top. `session` gets it from the agent, `oci`
    /// from `docker exec -e` over the image's env; `wrap` used to be the one
    /// runner where the config won — which let it silently replace a
    /// credential or scratch variable that would otherwise be a refused
    /// collision.
    #[tokio::test]
    async fn the_targets_own_env_wins_over_wraps() {
        let out = run(
            &cfg("wrap", serde_json::json!({"env": {"A": "2", "B": "3"}})),
            rewrite(),
        )
        .await
        .expect("wrap");
        assert_eq!(
            out.env,
            vec![
                (OsString::from("A"), OsString::from("1")),
                (OsString::from("B"), OsString::from("3")),
            ]
        );
    }

    /// `PATH` is a list both sides contribute to, so it is not "who wins": the
    /// runner's must still come back, for `hexecrunner` to compose it behind
    /// the target's entries.
    #[tokio::test]
    async fn wraps_path_is_handed_back_for_composition() {
        let mut r = rewrite();
        r.env
            .push((OsString::from("PATH"), OsString::from("/sandbox/bin")));
        let out = run(
            &cfg("wrap", serde_json::json!({"env": {"PATH": "/runner/bin"}})),
            r,
        )
        .await
        .expect("wrap");
        let path = out.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v);
        assert_eq!(path, Some(&OsString::from("/runner/bin")));
    }

    /// The pull-through is part of the environment's half too: a target that
    /// sets the variable keeps its value.
    #[tokio::test]
    async fn runtime_pass_env_does_not_outrank_the_targets_own() {
        set_test_env("XR_TEST_TARGET_WINS", Some("from-host"));
        let mut r = rewrite();
        r.env.push((
            OsString::from("XR_TEST_TARGET_WINS"),
            OsString::from("from-target"),
        ));
        let out = run(
            &cfg(
                "wrap",
                serde_json::json!({"runtime_pass_env": ["XR_TEST_TARGET_WINS"]}),
            ),
            r,
        )
        .await
        .expect("wrap");
        let got = out
            .env
            .iter()
            .find(|(k, _)| k == "XR_TEST_TARGET_WINS")
            .map(|(_, v)| v.clone());
        assert_eq!(got, Some(OsString::from("from-target")));
        set_test_env("XR_TEST_TARGET_WINS", None);
    }

    /// The unhashed pull-through must never overwrite the hashed value, or the
    /// cache key would describe an environment the target did not get.
    #[tokio::test]
    async fn runtime_pass_env_never_outranks_the_hashed_env() {
        set_test_env("XR_TEST_COLLIDE", Some("from-host"));
        let out = run(
            &cfg(
                "wrap",
                serde_json::json!({
                    "env": {"XR_TEST_COLLIDE": "from-config"},
                    "runtime_pass_env": ["XR_TEST_COLLIDE"]
                }),
            ),
            rewrite(),
        )
        .await
        .expect("wrap");
        let got = out
            .env
            .iter()
            .find(|(k, _)| k == "XR_TEST_COLLIDE")
            .map(|(_, v)| v.clone());
        assert_eq!(got, Some(OsString::from("from-config")));
        set_test_env("XR_TEST_COLLIDE", None);
    }

    #[tokio::test]
    async fn an_absent_runtime_pass_env_var_is_simply_not_set() {
        let out = run(
            &cfg(
                "wrap",
                serde_json::json!({"runtime_pass_env": ["XR_DEFINITELY_UNSET_9f2c"]}),
            ),
            rewrite(),
        )
        .await
        .expect("wrap");
        assert!(!out.env.iter().any(|(k, _)| k == "XR_DEFINITELY_UNSET_9f2c"));
    }

    /// A bad wrap config fails with the whole message pinned: the runner, what
    /// was being parsed, and serde's own words for an unknown key and a wrong
    /// type, whatever path the config takes into the deserializer.
    #[tokio::test]
    async fn a_bad_wrap_config_names_the_runner_and_the_fault() {
        for (config, want) in [
            (
                serde_json::json!({"pass_env": ["HOME"]}),
                "runner //x:r: parse wrap config: unknown field `pass_env`, expected one of \
                 `prefix`, `env`, `runtime_pass_env`",
            ),
            (
                serde_json::json!({"prefix": "sh"}),
                "runner //x:r: parse wrap config: invalid type: string \"sh\", expected a \
                 sequence",
            ),
        ] {
            let err = run(&cfg("wrap", config), rewrite())
                .await
                .expect_err("a bad wrap config must fail");
            assert_eq!(format!("{err:#}"), want);
        }
    }

    #[tokio::test]
    async fn an_unknown_runner_name_lists_the_known_ones() {
        let err = run(&cfg("devnev", serde_json::Value::Null), rewrite())
            .await
            .expect_err("typo must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("'devnev'"), "{msg}");
        assert!(msg.contains("local"), "{msg}");
        assert!(msg.contains("wrap"), "{msg}");
    }

    /// `with_builtins` inserts directly, so this is what catches a third
    /// builtin quietly shadowing one of these two.
    #[test]
    fn the_builtins_are_all_registered() {
        let reg = RunnerRegistry::with_builtins();
        assert_eq!(reg.names(), vec!["local", "wrap"]);
    }

    /// Every builtin runs the target as a process on this host, so it
    /// reaches both kinds of endpoint as they are: `session` included, which
    /// is what the devenv plugin's runner names. A runner that says nothing
    /// is taken to reach neither, naming itself in the reason.
    #[tokio::test]
    async fn builtins_reach_this_host_and_a_silent_runner_does_not() {
        struct Silent;
        #[async_trait::async_trait]
        impl ExecRunner for Silent {
            fn name(&self) -> &str {
                "silent"
            }
            async fn prepare(
                &self,
                _c: &RunnerCtx<'_>,
                r: SpecRewrite,
            ) -> anyhow::Result<SpecRewrite> {
                Ok(r)
            }
        }
        let endpoints = [
            ClientEndpoint::Loopback(std::net::SocketAddr::from(([127, 0, 0, 1], 8080))),
            ClientEndpoint::HelperSocket {
                path: PathBuf::from("/run/heph/cred.sock"),
                command: PathBuf::from("/usr/bin/heph"),
            },
        ];
        let ctoken = StdCancellationToken::new();
        let config = serde_json::json!({});
        let ctx = RunnerCtx {
            addr: "//r:r",
            fingerprint: "fp",
            config: &config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &ctoken,
            tty: false,
        };
        let reg = RunnerRegistry::with_builtins();
        let session: Arc<dyn ExecRunner> =
            Arc::new(crate::session::SessionRunner::new("/ws".into()));
        for runner in reg.by_name.values().chain([&session]) {
            for endpoint in &endpoints {
                assert_eq!(
                    runner.route_to_client(&ctx, endpoint).await,
                    ClientRoute::Direct,
                    "{} reaches {endpoint}",
                    runner.name()
                );
            }
        }
        let silent: &dyn ExecRunner = &Silent;
        for endpoint in &endpoints {
            match silent.route_to_client(&ctx, endpoint).await {
                ClientRoute::Unreachable { reason } => {
                    assert!(reason.contains("`silent`"), "{reason}");
                }
                other => panic!("a silent runner fails closed: {other:?}"),
            }
        }
    }

    #[test]
    fn a_duplicate_runner_name_is_rejected() {
        struct Dup;
        #[async_trait::async_trait]
        impl ExecRunner for Dup {
            fn name(&self) -> &str {
                "wrap"
            }
            async fn prepare(
                &self,
                _c: &RunnerCtx<'_>,
                r: SpecRewrite,
            ) -> anyhow::Result<SpecRewrite> {
                Ok(r)
            }
        }
        let mut reg = RunnerRegistry::with_builtins();
        let err = reg.register(Arc::new(Dup)).expect_err("duplicate");
        assert!(format!("{err:#}").contains("registered twice"), "{err:#}");
    }

    /// R-E3: the builtins run targets on the host's own paths, so a rename
    /// over a presented file reaches the target; a runner that says nothing
    /// is taken to pin it.
    #[test]
    fn which_runners_pin_presented_files() {
        struct Silent;
        #[async_trait::async_trait]
        impl ExecRunner for Silent {
            fn name(&self) -> &str {
                "silent"
            }
            async fn prepare(
                &self,
                _c: &RunnerCtx<'_>,
                r: SpecRewrite,
            ) -> anyhow::Result<SpecRewrite> {
                Ok(r)
            }
        }
        let mut reg = RunnerRegistry::with_builtins();
        let session = crate::session::SessionRunner::new("/ws".into());
        reg.register(Arc::new(session)).expect("register session");
        reg.register(Arc::new(Silent)).expect("register silent");
        let pins: Vec<(&str, bool)> = reg
            .names()
            .into_iter()
            .map(|n| (n, reg.get(n).is_some_and(|r| r.pins_presented_files())))
            .collect();
        assert_eq!(
            pins,
            vec![
                ("local", false),
                ("session", false),
                ("silent", true),
                ("wrap", false)
            ]
        );
    }
}
