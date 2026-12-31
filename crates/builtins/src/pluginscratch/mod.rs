//! The `scratch` driver: declares a named, mutable, non-hermetic cache directory
//! that persists across runs and is shared by every target referencing it.
//!
//! A scratch directory is state carried between runs to make a build *faster*.
//! One invariant holds, and everything else here follows from it:
//!
//! > A target must produce identical outputs whether its scratch directories are
//! > warm, cold, or absent. Losing one is always a slowdown and never a wrong
//! > answer.
//!
//! This driver is only the **declaration**. It has no inputs and no outputs, its
//! `run` does nothing, and it is never cached as a target. The storage, locking
//! and lineage are in the engine; see `docs/SCRATCH.md`.
//!
//! A scratch is a target, not a setting at each use site, so its settings exist
//! in exactly one place. Two consumers cannot disagree about a slot's `access` or
//! `version`. The addr also gives it a package, visibility and
//! `heph query revdeps`.

use crate::raw_file::hash_field;
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse, targetdef::TargetDef,
};
use hplugin::htspec::{FromSpecValue, Spec};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "scratch";

/// How concurrent consumers of one slot are ordered.
///
/// The engine holds a cross-process lock per slot. This decides whether a
/// consumer takes it for read or for write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Access {
    /// One consumer at a time. The safe default, for a read-modify-write cache
    /// that does not handle concurrent access itself.
    Exclusive,
    /// Concurrent consumers. Only for caches that are safe under concurrent access
    /// *by construction*, which heph cannot check.
    ///
    /// Go's build cache is an example. It is content-addressed and self-verifying,
    /// and `go build -p N` already accesses it concurrently. `Exclusive` would
    /// serialize an entire Go build.
    Shared,
}

/// Decoded by hand rather than with `#[derive(SpecEnum)]`, whose generic
/// "expected one of" error would not say what each mode means. The schema still
/// comes from the same table as the parse.
impl FromSpecValue for Access {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        Self::parse(&String::from_spec_value(v)?)
    }

    /// The spellings [`Access::parse`] accepts.
    fn spec_param_type() -> ParamType {
        ParamType::one_of(Self::ALL.map(Self::as_str))
    }
}

impl Access {
    /// Every mode. [`parse`](Self::parse) matches against these spellings and
    /// the schema lists them, so the two agree.
    const ALL: [Self; 2] = [Self::Exclusive, Self::Shared];

    fn parse(s: &str) -> anyhow::Result<Self> {
        Self::ALL
            .into_iter()
            .find(|a| a.as_str() == s)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown scratch `access` {s:?} — expected \"exclusive\" (one consumer at a \
                     time) or \"shared\" (concurrent; only for a cache that is safe under \
                     concurrent access by construction)"
                )
            })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Shared => "shared",
        }
    }
}

/// Config for a `scratch` target. `#[derive(Spec)]` provides the parser and the
/// LSP schema.
///
/// Every field describes **the cache**, never a particular consumer, so a
/// reference to a scratch takes no configuration at all.
#[derive(Spec, Debug)]
struct ScratchSpec {
    /// Where the directory is mounted in a consuming target's sandbox, relative to
    /// that target's cwd. It is the same for every consumer, because tools write
    /// absolute paths into their cache entries.
    ///
    /// **Optional.** Omit it when the tool finds the cache through `env` alone, as
    /// most tools do. Without a mount the directory is never placed in the tree, so
    /// no output can collect it and it can hide no dependency. Declare a `path`
    /// only when a tool needs a conventional location in its working directory.
    path: String,
    /// Environment variable a consumer reads the directory's path from. Defaults
    /// to `SCRATCH_<NAME>`. Set it to the tool's own variable (`GOCACHE`,
    /// `CCACHE_DIR`) so consumers need no wiring of their own.
    #[spec(ty = ParamType::String)]
    env: Option<String>,
    /// `"exclusive"` (default): one consumer at a time. `"shared"`: concurrent
    /// consumers, for a cache that is safe under concurrent access by construction.
    access: Option<Access>,
    /// **Everything** the contents depend on, beyond the declaring address. Two
    /// declarations with the same addr share a directory if and only if they
    /// agree here.
    ///
    /// heph does not guess. If a cache is specific to the host, say so with
    /// `heph.core.os()` / `heph.core.arch()`. If it is specific to a toolchain
    /// release, a target triple, or a set of build tags, put those in too. An
    /// empty `version` (the default) declares a cache portable across every
    /// machine. That is right for a content-addressed blob store or a
    /// package-manager download cache, and wrong for a compiler cache.
    ///
    /// Change it to start from a fresh, empty slot. That invalidates no cached
    /// result.
    ///
    /// ```python
    /// version = heph.core.os() + "/" + heph.core.arch()   # host-specific
    /// version = goos + "/" + goarch + "/" + go_version    # target-specific
    /// version = ""                                        # portable
    /// ```
    version: String,
    /// Whether the slot may be pulled from the remote cache automatically and
    /// published to it by `heph tool scratch push`.
    remote: bool,
    /// Per-slot size cap (e.g. `"10GiB"`). A slot over it is dropped whole, not
    /// trimmed, because heph cannot know which of a tool's entries matter most.
    /// Omit to use the configured default.
    #[spec(ty = ParamType::String)]
    max_size: Option<String>,
}

/// A parsed scratch declaration.
///
/// Public because the engine reads these settings when a consumer references the
/// target. It gets them from the *spec config* with [`parse_declaration`], not
/// from the target's `raw_def`, which is opaque to the host by contract.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScratchDef {
    /// Mount point, or empty for an env-var-only cache. See [`ScratchSpec::path`].
    pub path: String,
    pub env: String,
    pub access: Access,
    pub version: String,
    pub remote: bool,
    pub max_size: Option<String>,
}

/// Default environment-variable name for a scratch called `name`.
///
/// Mirrors pluginexec's `OUT_<GROUP>`/`SRC_<GROUP>` convention: uppercase, every
/// character outside `[A-Z0-9_]` replaced with `_`. The `SCRATCH_` prefix means
/// the result is always a valid POSIX name even when the target name starts with
/// a digit.
pub fn default_env_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    out.push_str("SCRATCH_");
    for c in name.chars() {
        let u = c.to_ascii_uppercase();
        out.push(if u.is_ascii_alphanumeric() || u == '_' {
            u
        } else {
            '_'
        });
    }
    out
}

/// Reject a mount path that would escape the sandbox or collide with its root.
///
/// Checked on the *declaration*, so it is reported once at the source rather than
/// once per consumer. A scratch mount is a symlink that points out of the sandbox.
/// An absolute or `..`-relative path would put that symlink anywhere on the
/// machine, and `.` would replace the target's whole workspace.
fn validate_path(path: &str) -> anyhow::Result<()> {
    if std::path::Path::new(path).is_absolute() {
        anyhow::bail!(
            "scratch `path` must be relative to the consuming target's cwd, got {path:?} — a \
             scratch is mounted inside the sandbox, not at an absolute location on the host"
        );
    }
    let mut depth = 0i32;
    for c in std::path::Path::new(path).components() {
        match c {
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    anyhow::bail!(
                        "scratch `path` must stay inside the sandbox workspace, got {path:?} — \
                         `..` would place the mount outside it"
                    );
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => depth += 1,
            // Unreachable for a relative path, but a prefix/root here would mean
            // the same escape as an absolute path.
            _ => anyhow::bail!("scratch `path` must be a plain relative path, got {path:?}"),
        }
    }
    if depth == 0 {
        anyhow::bail!(
            "scratch `path` must name a directory inside the sandbox workspace, got {path:?} — \
             mounting at the workspace root would replace the target's whole tree"
        );
    }
    Ok(())
}

/// Parse and validate a scratch declaration straight from a target spec.
///
/// The engine calls this when a consumer references a scratch. It needs the
/// declaration's `path`, `env` and `access` to mount and lock the directory, and
/// a `raw_def` is opaque to the host by contract. The host does see the spec
/// config. The driver uses this function too, so the host and the driver can
/// never disagree about what a declaration means.
pub fn parse_declaration(spec: &hplugin::provider::TargetSpec) -> anyhow::Result<ScratchDef> {
    let parsed = ScratchSpec::from(&spec.config).context("parse scratch config")?;
    ScratchDef::from_spec(parsed, &spec.addr.name)
}

impl ScratchDef {
    /// Parse and validate a declaration from its spec config.
    fn from_spec(spec: ScratchSpec, target_name: &str) -> anyhow::Result<Self> {
        // An absent path is the env-var-only form, not a malformed mount.
        if !spec.path.is_empty() {
            validate_path(&spec.path)?;
        }
        let access = spec.access.unwrap_or(Access::Exclusive);
        let env = match spec.env {
            Some(e) if e.trim().is_empty() => {
                anyhow::bail!("scratch `env` must not be empty — omit it to get `SCRATCH_<NAME>`")
            }
            Some(e) => e,
            None => default_env_name(target_name),
        };
        // Rejected here rather than ignored at acquisition. A cap that silently
        // does nothing is worse than no cap, because the author believes the
        // cache is bounded.
        if let Some(max) = &spec.max_size {
            hcore::units::parse_size(max).with_context(|| {
                format!("scratch `max_size` on {target_name}: {max:?} is not a size")
            })?;
        }
        Ok(Self {
            path: spec.path,
            env,
            access,
            version: spec.version,
            remote: spec.remote,
            max_size: spec.max_size,
        })
    }
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        ScratchSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let def = parse_declaration(&req.target_spec)
            .with_context(|| format!("scratch {}", req.target_spec.addr))?;

        // The def hash covers the declaration so that `heph inspect` and the
        // graph see a target that changes when its config does. It does NOT reach
        // any consumer's `hashin`: a scratch is referenced with `hashed: false`,
        // because a target's outputs must be identical whether its scratch is
        // warm, cold, or absent. Otherwise a `version` bump would rebuild every
        // consumer, and make no result more correct.
        //
        // The address is not in it, though it says which cache this is. The
        // engine's store takes the address from the target, never from this hash.
        let mut h = Xxh3::new();
        hash_field(&mut h, def.path.as_bytes());
        hash_field(&mut h, def.env.as_bytes());
        hash_field(&mut h, def.access.as_str().as_bytes());
        hash_field(&mut h, def.version.as_bytes());
        h.update(&[def.remote as u8]);
        // Unset is empty here: an empty `max_size` is refused.
        hash_field(&mut h, def.max_size.as_deref().unwrap_or("").as_bytes());
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                hash,
                // Never cached as a target (the default `CacheConfig::off()`):
                // there is nothing to cache. The engine's scratch store manages
                // the directory it names, with a lifetime of its own.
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
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        // Reachable, and not an error: `heph run //build:gocache` executes a
        // declaration like any other target. A target may have no outputs, so
        // this produces nothing and succeeds.
        //
        // Everything a scratch *does* happens in the engine, for the targets
        // that reference it.
        Ok(RunResponse::default())
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        self.run(req, ctoken).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::htvalue::Value;
    use hmodel::htaddr::Addr;
    use hmodel::htpkg::PkgBuf;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn ctoken() -> hcore::hasync::StdCancellationToken {
        hcore::hasync::StdCancellationToken::new()
    }

    fn parse(pairs: &[(&str, Value)], name: &str) -> anyhow::Result<ScratchDef> {
        let spec = ScratchSpec::from(&cfg(pairs))?;
        ScratchDef::from_spec(spec, name)
    }

    #[test]
    fn defaults_are_the_conservative_ones() {
        let d = parse(&[("path", s(".cache/go-build"))], "gocache").expect("parse");
        assert_eq!(d.path, ".cache/go-build");
        // Exclusive, because nothing says that the cache is safe under
        // concurrent access.
        assert_eq!(d.access, Access::Exclusive);
        // Not remote, because a host-specific cache restored onto the wrong host
        // can do worse than slow a build down.
        assert!(!d.remote);
        assert_eq!(d.version, "");
        assert_eq!(d.max_size, None);
    }

    #[test]
    fn env_defaults_to_scratch_upper_name() {
        let d = parse(&[("path", s("c"))], "go-cache").expect("parse");
        assert_eq!(d.env, "SCRATCH_GO_CACHE");
    }

    #[test]
    fn env_can_be_the_tools_own_variable() {
        let d = parse(&[("path", s("c")), ("env", s("GOCACHE"))], "gocache").expect("parse");
        assert_eq!(d.env, "GOCACHE");
    }

    #[test]
    fn a_max_size_that_is_not_a_size_is_rejected_at_the_declaration() {
        let err = parse(&[("max_size", s("plenty"))], "c").expect_err("must reject");
        let msg = format!("{err:#}");
        assert!(msg.contains("max_size"), "{msg}");
        // The author needs to see what they typed, not just that it was wrong.
        assert!(msg.contains("plenty"), "{msg}");
    }

    #[test]
    fn a_max_size_in_the_units_people_type_is_accepted() {
        for v in ["1024", "5GiB", "500MB", " 8 MiB "] {
            let d = parse(&[("max_size", s(v))], "c")
                .unwrap_or_else(|e| panic!("{v:?} must parse: {e:#}"));
            assert_eq!(d.max_size.as_deref(), Some(v));
        }
    }

    #[test]
    fn default_env_name_sanitizes_like_the_exec_group_convention() {
        assert_eq!(default_env_name("gocache"), "SCRATCH_GOCACHE");
        assert_eq!(default_env_name("go-cache"), "SCRATCH_GO_CACHE");
        assert_eq!(default_env_name("go.cache"), "SCRATCH_GO_CACHE");
        // A non-ASCII character becomes `_`: its bytes must not reach the name
        // of an environment variable.
        assert_eq!(default_env_name("café"), "SCRATCH_CAF_");
        // The prefix keeps a leading digit valid.
        assert_eq!(default_env_name("2fast"), "SCRATCH_2FAST");
    }

    #[test]
    fn access_parses_its_words() {
        let d = parse(&[("path", s("c")), ("access", s("shared"))], "n").expect("parse");
        assert_eq!(d.access, Access::Shared);
    }

    /// The schema lists exactly what the parser takes, so the LSP flags a typo
    /// and never a valid mode; `None` is the default.
    #[test]
    fn access_schema_is_the_literals_of_parsed_words() {
        let schema = ScratchSpec::schema();
        let ty = &schema
            .fields
            .iter()
            .find(|f| f.name == "access")
            .expect("access field")
            .ty;
        assert_eq!(
            *ty,
            ParamType::union(vec![
                ParamType::one_of(["exclusive", "shared"]),
                ParamType::Null
            ])
        );
        let d = parse(&[("path", s("c")), ("access", Value::Null())], "n").expect("None");
        assert_eq!(d.access, Access::Exclusive);
        for l in ty.literals() {
            parse(&[("path", s("c")), ("access", s(l))], "n")
                .unwrap_or_else(|e| panic!("schema lists {l:?}, parser refuses it: {e:#}"));
        }
        assert!(!ty.matches(&s("concurrent")));
    }

    /// `version` is the *whole* of a slot's identity beyond its addr, so the
    /// default has to be the portable one. If heph added the host silently, it
    /// would guess about a cache it knows nothing about. The os and arch could
    /// also never express a toolchain release, a target triple, or a set of
    /// build tags.
    #[test]
    fn version_is_empty_by_default_and_carries_whatever_the_author_puts_there() {
        assert_eq!(parse(&[("path", s("c"))], "n").expect("parse").version, "");
        // It is opaque: heph never parses or interprets it.
        let d = parse(
            &[("path", s("c")), ("version", s("linux/amd64/go1.27"))],
            "n",
        )
        .expect("parse");
        assert_eq!(d.version, "linux/amd64/go1.27");
    }

    #[test]
    fn an_unknown_access_says_what_the_options_mean() {
        let err = parse(&[("path", s("c")), ("access", s("concurrent"))], "n")
            .expect_err("unknown access must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("concurrent"), "{msg}");
        assert!(msg.contains("exclusive") && msg.contains("shared"), "{msg}");
    }

    /// The env-var-only form has no mount, so nothing is placed in the tree: no
    /// output can collect the directory, and it can hide no dependency.
    #[test]
    fn a_scratch_without_a_path_is_the_env_var_only_form() {
        let d = parse(&[("env", s("GOMODCACHE"))], "modcache").expect("parse");
        assert_eq!(d.path, "");
        assert_eq!(d.env, "GOMODCACHE");
    }

    /// To omit the path is a choice, but a malformed path is a mistake.
    #[test]
    fn a_given_path_is_still_validated() {
        for bad in ["/abs", "../escape", "."] {
            assert!(
                parse(&[("path", s(bad))], "n").is_err(),
                "{bad:?} must still be rejected"
            );
        }
    }

    /// The mount is a symlink out of the sandbox. An absolute path would let a
    /// BUILD file point it anywhere on the machine.
    #[test]
    fn an_absolute_path_is_rejected() {
        let err = parse(&[("path", s("/var/tmp/cache"))], "n").expect_err("absolute must fail");
        assert!(format!("{err:#}").contains("relative"));
    }

    #[test]
    fn a_path_escaping_the_workspace_is_rejected() {
        for p in ["../cache", "a/../../cache"] {
            let err = parse(&[("path", s(p))], "n").expect_err("escape must fail");
            assert!(
                format!("{err:#}").contains("inside the sandbox workspace"),
                "{p}"
            );
        }
    }

    /// `a/../b` never leaves the workspace, so it is allowed. The check refuses an
    /// escape, not a spelling.
    #[test]
    fn a_path_that_re_enters_is_allowed() {
        let d = parse(&[("path", s("a/../b"))], "n").expect("parse");
        assert_eq!(d.path, "a/../b");
    }

    /// Mounting at the workspace root would replace the target's whole tree with
    /// the cache directory.
    #[test]
    fn mounting_at_the_workspace_root_is_rejected() {
        for p in [".", "./", "a/.."] {
            let err = parse(&[("path", s(p))], "n").expect_err("root mount must fail");
            assert!(
                format!("{err:#}").contains("replace the target's whole tree"),
                "{p}"
            );
        }
    }

    #[test]
    fn an_empty_env_is_rejected_rather_than_silently_defaulted() {
        let err = parse(&[("path", s("c")), ("env", s("  "))], "n").expect_err("empty env");
        assert!(format!("{err:#}").contains("omit it"));
    }

    fn addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("build"), name.to_string(), Default::default())
    }

    async fn parse_def(pairs: &[(&str, Value)], name: &str) -> anyhow::Result<TargetDef> {
        use hplugin::driver::Driver as _;
        let spec = hplugin::provider::TargetSpec {
            addr: addr(name),
            driver: DRIVER_NAME.to_string(),
            config: cfg(pairs),
            labels: vec![],
            transitive: Default::default(),
            approval: Default::default(),
            source: None,
        };
        let res = Driver
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(spec),
                },
                &ctoken(),
            )
            .await?;
        Ok(res.target_def)
    }

    /// A declaration has nothing to build and nothing to cache. The engine does
    /// everything that a scratch *does*.
    #[tokio::test]
    async fn a_declaration_has_no_inputs_outputs_or_cache() {
        let def = parse_def(&[("path", s("c"))], "gocache")
            .await
            .expect("parse");
        assert!(def.inputs.is_empty());
        assert!(def.outputs.is_empty());
        assert!(def.support_files.is_empty());
        assert!(!def.cache.enabled);
        assert!(!def.cache.remote_enabled);
        assert!(!def.transparent);
        assert!(!def.hash.is_empty());
    }

    #[tokio::test]
    async fn the_def_hash_moves_with_every_declared_field() {
        let baseline = parse_def(&[("path", s("c"))], "n")
            .await
            .expect("parse")
            .hash;
        for (field, value) in [
            ("version", s("v2")),
            ("access", s("shared")),
            ("env", s("GOCACHE")),
            ("remote", Value::Bool(true)),
            ("max_size", s("1GiB")),
        ] {
            let hash = parse_def(&[("path", s("c")), (field, value)], "n")
                .await
                .expect("parse")
                .hash;
            assert_ne!(hash, baseline, "def hash must move for `{field}`");
        }
    }

    /// Two declarations whose fields join to the same text, but split it at
    /// different places, have different def hashes.
    #[tokio::test]
    async fn fields_do_not_run_together_in_the_def_hash() {
        for (a, b) in [
            (
                &[("path", s("c")), ("env", s("GOCACHE"))][..],
                &[("path", s("cGO")), ("env", s("CACHE"))][..],
            ),
            (
                &[("path", s("c")), ("env", s("Aexclusive"))][..],
                &[
                    ("path", s("c")),
                    ("env", s("A")),
                    ("access", s("exclusive")),
                    ("version", s("exclusive")),
                ][..],
            ),
        ] {
            let hash = |pairs| async move { parse_def(pairs, "n").await.expect("parse").hash };
            assert_ne!(hash(a).await, hash(b).await, "{a:?} and {b:?}");
        }
    }

    /// Two declarations differing only in package are different caches, which
    /// the engine's store tells apart by their address. The def hash holds the
    /// declaration alone.
    #[tokio::test]
    async fn the_addr_is_not_in_the_def_hash() {
        use hplugin::driver::Driver as _;
        let mk = |pkg: &str| {
            let spec = hplugin::provider::TargetSpec {
                addr: Addr::new(PkgBuf::from(pkg), "gocache".to_string(), Default::default()),
                driver: DRIVER_NAME.to_string(),
                config: cfg(&[("path", s("c"))]),
                labels: vec![],
                transitive: Default::default(),
                approval: Default::default(),
                source: None,
            };
            async move {
                Driver
                    .parse(
                        ParseRequest {
                            request_id: "t".to_string(),
                            target_spec: Arc::new(spec),
                        },
                        &ctoken(),
                    )
                    .await
                    .expect("parse")
                    .target_def
                    .hash
            }
        };
        assert_eq!(mk("go").await, mk("rust").await);
    }

    /// The engine executes any target it is asked for, a declaration too, and a
    /// target may have no outputs. The run must produce nothing and succeed.
    #[tokio::test]
    async fn running_a_declaration_produces_nothing_and_succeeds() {
        use hplugin::driver::Driver as _;
        let def = parse_def(&[("path", s("c"))], "gocache")
            .await
            .expect("parse");
        let request_id = "t".to_string();
        let mut req = RunRequest::new(&request_id, &def, "/tmp");
        req.tree_root_path = std::path::PathBuf::from("/");
        req.hashin = Some("h");
        let res = Driver
            .run(req, &ctoken())
            .await
            .expect("a declaration runs trivially");
        assert!(res.artifacts.is_empty());
        assert!(res.sandbox_cleanup.is_none());
    }
}
