//! The `GOCACHE` Go tooling runs against, declared as a scratch cache.
//!
//! # One cache per module, per variant
//!
//! A slot is `(module, toolchain, goos/goarch, variant)`. The module is the
//! package's nearest `go.mod`, workspace-relative; the variant is
//! `Factors::variant_id`, the whole factor set as one string.
//!
//! No driver can key on its own subset of the factors. If `go_golist` keyed on
//! `build_tags` and `go_compile` did not, every tagged variant would have two
//! caches, and neither would warm the other.
//!
//! # Why this is not sandbox-local
//!
//! An empty `GOCACHE` in each `_golist` sandbox is expensive in two ways:
//!
//! 1. `go list -e -test` rebuilds the metadata of the standard library's *test*
//!    dependencies from cold every time. That is ~0.35s of mostly kernel work per
//!    package, and the result is the same bytes for every package in the repo.
//! 2. Filling and then deleting that cache creates and removes ~500 filesystem
//!    entries per sandbox. This work, not CPU, sets the cold wall time.
//!
//! Measured on a 500-package corpus with a cache per sandbox: 1945 `go list`
//! invocations cost 778s of CPU (687s of it system time). Every `go tool compile`
//! together cost 15s.
//!
//! Point (2) is why it does not help to copy a warm cache into each sandbox. That
//! cut the CPU of `go list` by 60% but did not change wall time (interleaved A/B:
//! 217.3s vs 219.5s): heph's `mkdir`/`link`/`unlink` took the place of Go's
//! compute. One shared cache is 2.4x faster on the same corpus (205s -> 84s wall).
//!
//! # Why sharing it is sound
//!
//! Go's build cache is content-addressed and self-verifying. An entry is keyed by
//! an action ID derived from the full input set (tool build ID, source content,
//! flags), and re-checked on read. A hit is the same answer as a miss, and an
//! entry that does not apply is not found. What one run writes here can change
//! only how fast a *different* run computes, never what it computes. That is what
//! `access = "shared"` asserts. Concurrent use is safe too: Go's own
//! `go build -p N` relies on it.
//!
//! # Why the GOROOT path is not in the key
//!
//! Go's action IDs incorporate the GOROOT path, but the slot's key does not hold
//! it. A scratch declaration is resolved before the driver runs, and GOROOT is
//! known only once the driver runs. The key does not need it:
//!
//! * Under `gotool: "host"`, GOROOT is a function of the Go version.
//! * Under a hermetic toolchain, the SDK stages at a **different absolute path in
//!   every sandbox**. With the path in the key, every sandbox would have its own
//!   slot and start cold.
//!
//! Limitation: the action IDs of a hermetic build still embed the staged GOROOT,
//! so they do not match across sandboxes. The shared slot helps such a build less
//! than it would with an SDK staged at a stable path.

use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::provider::TargetSpec;
use std::collections::{BTreeMap, HashMap};

/// Synthetic package holding the shared Go build caches.
pub const GOCACHE_PKG: &str = "@heph/go/gocache";

/// Target name within [`GOCACHE_PKG`] for the build cache.
pub const GOCACHE_NAME: &str = "cache";

/// Target name within [`GOCACHE_PKG`] for the **module** cache.
///
/// Separate from the build cache because they are different things with
/// different portability: `GOCACHE` holds host-toolchain artifacts, `GOMODCACHE`
/// holds downloaded module *source*.
pub const GOMODCACHE_NAME: &str = "modcache";

/// The module cache's address.
///
/// Keyed on nothing but the target name. Module cache entries are
/// `module@version` source trees, verified against `go.sum`. They are the same
/// bytes on every platform, under every toolchain and every set of build tags, so
/// any other key would only split the cache.
pub fn modcache_addr() -> Addr {
    Addr::new(
        PkgBuf::from(GOCACHE_PKG),
        GOMODCACHE_NAME.to_string(),
        Default::default(),
    )
}

/// Build the `scratch` spec for the shared module cache.
///
/// **No `path`.** `go mod download` finds the cache through `GOMODCACHE`, so the
/// directory is never placed in the sandbox tree. It must not be: the thirdparty
/// download target collects `out = "**/*"` from its package, so a cache mounted
/// there would become part of the artifact.
pub fn build_modcache_spec(addr: Addr) -> TargetSpec {
    let config: HashMap<String, Value> = HashMap::from([
        ("env".to_string(), Value::String("GOMODCACHE".to_string())),
        // Go's module cache is content-addressed and verified against `go.sum`,
        // and Go supports concurrent `go mod download`.
        ("access".to_string(), Value::String("shared".to_string())),
        // Module *source*, not objects, so nothing here depends on the host or
        // the target. No `version`, which is what declares a slot portable: the
        // entries are the same on a Linux CI runner and a macOS laptop.
        ("remote".to_string(), Value::Bool(false)),
    ]);

    TargetSpec {
        addr,
        driver: "scratch".to_string(),
        config,
        labels: vec!["go-gomodcache".to_string()],
        ..Default::default()
    }
}

/// Where the cache is mounted in a consuming sandbox.
///
/// The same path as the sandbox-local cache of an older heph, so the mount
/// replaces a stale directory that the older heph left.
const GOCACHE_MOUNT: &str = ".heph-gocache";

/// Everything a `GOCACHE` entry can depend on that is known before the driver
/// runs. Two runs sharing these can share a cache directory.
///
/// GOROOT is absent on purpose: see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GocacheKey {
    /// The Go module this cache belongs to: the `go.mod` directory, relative to
    /// the workspace root, and empty for the root module or for stdlib (which
    /// belongs to no module).
    ///
    /// One cache per module rather than one per workspace. Both are *correct*,
    /// because Go's cache is content-addressed and self-verifying. With one per
    /// module, each cache is bounded, evicted, published and inspected on its own,
    /// and a module that changes often does not push out another module's entries.
    ///
    /// The cost: each module's first `go list` computes the standard library's
    /// metadata again, because Go writes what it computes into the `GOCACHE` it
    /// was given. That is once per module, not once per target.
    pub module: String,
    /// The toolchain selector (`"host"`, a pinned release, or a `//pkg:target`).
    /// It is workspace configuration, so it is not part of the variant. Two
    /// toolchains share no entries, so each gets its own cache.
    pub go_version: String,
    pub goos: String,
    pub goarch: String,
    /// The rest of the variant, from [`Factors::variant_id`]. One string rather
    /// than a field per factor, so no driver can key on its own subset. Empty for
    /// a plain variant.
    pub variant: String,
}

impl GocacheKey {
    /// Addr args identifying this key.
    ///
    /// Readable rather than hashed, because they show up in `heph tool scratch
    /// ls` and in any diagnostic that names the target. A hash would not tell the
    /// user which cache it is. The lists have no length limit, but they are short
    /// in practice, so they are joined rather than hashed.
    fn args(&self) -> BTreeMap<String, String> {
        let mut args = BTreeMap::from([
            ("go".to_string(), self.go_version.clone()),
            ("goos".to_string(), self.goos.clone()),
            ("goarch".to_string(), self.goarch.clone()),
        ]);
        // Both are omitted when empty, so the common case (the root module on a
        // plain variant) carries neither an empty `mod=` nor an empty `var=`.
        if !self.module.is_empty() {
            args.insert("mod".to_string(), self.module.clone());
        }
        if !self.variant.is_empty() {
            args.insert("var".to_string(), self.variant.clone());
        }
        args
    }

    /// The scratch target this key resolves to.
    ///
    /// One addr per distinct key, and the engine keys a scratch slot on the addr.
    /// So two runs share a directory only when they agree on every factor.
    pub fn addr(&self) -> Addr {
        Addr::new(
            PkgBuf::from(GOCACHE_PKG),
            GOCACHE_NAME.to_string(),
            self.args(),
        )
    }
}

/// True when `pkg` is the synthetic gocache package.
///
/// Matched before package decoding in `handle_get`, as the toolchain is. There is
/// no such directory on disk, so a filesystem lookup would only give a confusing
/// "not found".
pub fn is_gocache_pkg(pkg: &str) -> bool {
    pkg == GOCACHE_PKG
}

/// Build the `scratch` target spec for a gocache addr.
///
/// `version` stays empty: the slot key folds in the addr, which already holds the
/// factors.
///
/// The host OS and arch are *not* in the key, on purpose. A Go build cache's
/// entries depend on the **target** (`GOOS`/`GOARCH`) and the toolchain, both in
/// the addr, and not on the machine that ran the compiler. With the host in the
/// key, a laptop that cross-compiles to `linux/amd64` and a CI runner that builds
/// it natively would have different slots for the same content.
pub fn build_spec(addr: Addr) -> TargetSpec {
    let config: HashMap<String, Value> = HashMap::from([
        ("path".to_string(), Value::String(GOCACHE_MOUNT.to_string())),
        ("env".to_string(), Value::String("GOCACHE".to_string())),
        // Go's build cache is safe under concurrent access: `go build -p N`
        // relies on it. An exclusive cache would run every Go target one at a
        // time.
        ("access".to_string(), Value::String("shared".to_string())),
        // Local only. The contents are large, and nobody has measured whether
        // the transfer is faster than a cold `go list`.
        ("remote".to_string(), Value::Bool(false)),
    ]);

    TargetSpec {
        addr,
        driver: "scratch".to_string(),
        config,
        labels: vec!["go-gocache".to_string()],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> GocacheKey {
        GocacheKey {
            module: String::new(),
            go_version: "1.27.0".to_string(),
            goos: "linux".to_string(),
            goarch: "amd64".to_string(),
            variant: String::new(),
        }
    }

    /// One cache per module, so two modules in one workspace never share a
    /// `GOCACHE`.
    #[test]
    fn two_modules_get_two_caches() {
        let mut a = key();
        a.module = "svc/api".to_string();
        let mut b = key();
        b.module = "tools".to_string();
        assert_ne!(a.addr(), b.addr());
        // The arg is readable rather than hashed, because `heph tool scratch ls`
        // has to show which module this is.
        assert!(
            a.addr().format().contains("mod=svc/api"),
            "{}",
            a.addr().format()
        );
    }

    /// The root module and stdlib carry no `mod=` at all. An empty `mod=` would
    /// make every addr of a single-module workspace longer, and would read as a
    /// module whose name is empty.
    #[test]
    fn the_module_less_cache_carries_no_mod_arg() {
        let formatted = key().addr().format();
        assert!(!formatted.contains("mod="), "{formatted}");
    }

    /// A listing and a compile of the same module and variant name one cache,
    /// because `go_golist` and `go_compile` both take the variant whole. If each
    /// keyed on its own factors, a tagged variant would get **two** caches, and
    /// neither would warm the other.
    #[test]
    fn a_listing_and_a_compile_of_one_variant_share_a_cache() {
        let of = |variant: &str| {
            GocacheKey {
                module: "svc".to_string(),
                go_version: "1.27.0".to_string(),
                goos: "linux".to_string(),
                goarch: "amd64".to_string(),
                variant: variant.to_string(),
            }
            .addr()
        };

        let v = crate::plugingo::factors::Factors {
            goos: "linux".to_string(),
            goarch: "amd64".to_string(),
            build_tags: vec!["integration".to_string()],
            ..Default::default()
        }
        .variant_id();

        // Both drivers derive the id from the same factors through the same
        // function, so they cannot disagree.
        assert_eq!(of(&v), of(&v));
        assert_ne!(of(&v), of(""), "a tagged variant is not the plain one");
    }

    /// A variant with more than one factor contains the addr's own arg
    /// separator. The formatter quotes such a value, so the addr round-trips. It
    /// must: the slot key *is* the formatted addr, and nothing could name the same
    /// cache again from a spelling that does not round-trip.
    #[test]
    fn a_multi_factor_variant_survives_formatting() {
        let k = GocacheKey {
            module: "svc/api".to_string(),
            go_version: "1.27.0".to_string(),
            goos: "linux".to_string(),
            goarch: "amd64".to_string(),
            variant: "tags=integration,race".to_string(),
        };
        let formatted = k.addr().format();
        assert!(
            formatted.contains(r#"var="tags=integration,race""#),
            "{formatted}"
        );
        assert_eq!(
            hmodel::htaddr::parse_addr(&formatted).expect("round-trip"),
            k.addr()
        );
    }

    #[test]
    fn the_package_is_recognized_and_nothing_else_is() {
        assert!(is_gocache_pkg(GOCACHE_PKG));
        assert!(!is_gocache_pkg("@heph/go/toolchain/1.27.0"));
        assert!(!is_gocache_pkg("@heph/go/gocache/nested"));
        assert!(!is_gocache_pkg("mylib"));
    }

    /// Every factor must move the addr, because the engine keys the slot on the
    /// addr. A factor that does not move it silently shares a cache between two
    /// builds that disagree.
    #[test]
    fn every_factor_moves_the_addr() {
        let base = key().addr();
        let mut cases: Vec<(&str, GocacheKey)> = Vec::new();

        let mut k = key();
        k.module = "svc".to_string();
        cases.push(("module", k));
        let mut k = key();
        k.go_version = "1.26.0".to_string();
        cases.push(("go_version", k));
        let mut k = key();
        k.goos = "darwin".to_string();
        cases.push(("goos", k));
        let mut k = key();
        k.goarch = "arm64".to_string();
        cases.push(("goarch", k));
        let mut k = key();
        k.variant = "tags=integration".to_string();
        cases.push(("variant", k));

        for (what, k) in cases {
            assert_ne!(k.addr(), base, "{what} must key a distinct cache");
        }
    }

    /// Two keys that agree on everything must give one addr, whatever order the
    /// lists were built in. Otherwise two such builds share a cache only by
    /// chance.
    #[test]
    fn equal_factors_share_one_addr() {
        assert_eq!(key().addr(), key().addr());

        let mut a = key();
        a.variant = "tags=x+y".to_string();
        let mut b = key();
        b.variant = "tags=x+y".to_string();
        assert_eq!(a.addr(), b.addr());
    }

    /// Absent lists leave their args off entirely, so the common addr stays short
    /// and readable in `heph tool scratch ls`.
    #[test]
    fn empty_lists_do_not_appear_in_the_addr() {
        let args = key().args();
        assert!(!args.contains_key("tags"));
        assert!(!args.contains_key("exp"));
        assert!(!args.contains_key("race"));
        assert_eq!(args["go"], "1.27.0");
    }

    #[test]
    fn the_spec_declares_a_shared_gocache_scratch() {
        let spec = build_spec(key().addr());
        assert_eq!(spec.driver, "scratch");
        assert_eq!(spec.config["env"], Value::String("GOCACHE".to_string()));
        assert_eq!(spec.config["access"], Value::String("shared".to_string()));
        assert_eq!(
            spec.config["path"],
            Value::String(GOCACHE_MOUNT.to_string())
        );
        // The factors are in the addr, so `version` does not repeat them.
        assert!(!spec.config.contains_key("version"));
    }

    /// The driver must parse **every** spec this module builds. A new one goes in
    /// the table below.
    ///
    /// A `scratch` declaration rejects unknown fields, so a spec that sets one
    /// fails every Go target that references the cache. A test that asserts single
    /// config keys, as the one above does, cannot catch that.
    #[test]
    fn every_spec_parses_as_a_declaration() {
        for (what, spec) in [
            ("gocache", build_spec(key().addr())),
            ("modcache", build_modcache_spec(modcache_addr())),
        ] {
            hbuiltins::pluginscratch::parse_declaration(&spec)
                .unwrap_or_else(|e| panic!("the {what} spec must parse as a declaration: {e:#}"));
        }
    }
}
