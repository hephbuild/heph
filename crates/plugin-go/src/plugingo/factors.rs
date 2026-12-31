use hplugin::htspec::FromSpecValue;
use std::collections::BTreeMap;

/// Link buildmode: the equivalent of `go build -buildmode=`, limited to the two
/// modes that make sense for an executable heph links itself.
///
/// [`BuildMode::Exe`] is the default, matching what plain `go build` produces:
/// on Linux the binary is **statically linked** with no `PT_INTERP`, so it runs
/// in a `FROM scratch` image. [`BuildMode::Pie`] asks for a position-independent
/// executable. On Linux, Go always gives that one an interpreter
/// (`/lib/ld-linux-<arch>.so.1`), even with cgo disabled and internal linking.
///
/// Both modes link on every supported target. On darwin/arm64 the Go linker
/// upgrades `exe` to PIE unconditionally (`cmd/link`: "on these platforms,
/// everything is PIE"), so both modes produce a PIE Mach-O there.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub enum BuildMode {
    #[default]
    Exe,
    Pie,
}

/// A `go_compile` spec's `buildmode`: a [`BuildMode::NAMES`] spelling, or `""`
/// for the default `exe` (what a string-typed producer writes for "absent").
/// An unknown spelling is an error: a silent fallback would change the linkage
/// of the produced binary.
impl FromSpecValue for BuildMode {
    fn from_spec_value(v: &hcore::htvalue::Value) -> anyhow::Result<Self> {
        let s = String::from_spec_value(v)?;
        if s.is_empty() {
            return Ok(Self::default());
        }
        Self::parse(&s).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown `buildmode` `{s}` (allowed: {})",
                Self::NAMES.join(", ")
            )
        })
    }

    /// What [`from_spec_value`](Self::from_spec_value) takes: the names, and
    /// `""`.
    fn spec_param_type() -> hcore::htvalue::signature::ParamType {
        hcore::htvalue::signature::ParamType::one_of(Self::NAMES.iter().copied().chain([""]))
    }
}

impl BuildMode {
    /// Accepted spellings, for schema docs and "allowed: [...]" errors.
    pub const NAMES: &'static [&'static str] = &["exe", "pie"];

    /// Every mode; [`parse`](Self::parse) matches against their
    /// [`as_str`](Self::as_str) spellings.
    const ALL: [Self; 2] = [Self::Exe, Self::Pie];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// The schema type of a variant's `buildmode`: exactly [`Self::NAMES`],
    /// which is what the variant parser takes (it refuses `""`, unlike a
    /// `go_compile` spec's [`FromSpecValue`] decode).
    pub fn param_type() -> hcore::htvalue::signature::ParamType {
        hcore::htvalue::signature::ParamType::one_of(Self::NAMES.iter().copied())
    }

    /// The `-buildmode=` value handed to `go tool link`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exe => "exe",
            Self::Pie => "pie",
        }
    }

    /// Whether `go tool compile` / `go tool asm` need `-shared`.
    ///
    /// Mirrors cmd/go (`internal/work/init.go`): `-buildmode=pie` adds `-shared`
    /// to the codegen flags, `-buildmode=exe` does not. The two **must** agree:
    /// a `-shared` archive fails a non-PIE internal link with `cannot handle
    /// R_ARM64_TLS_IE (sym runtime.load_g) when linking internally`. The reverse
    /// (plain archives into a PIE link) works. So the std library links into
    /// either mode: `go install std` builds it under cmd/go's own defaults.
    pub fn needs_shared(self) -> bool {
        matches!(self, Self::Pie)
    }

    /// The mode a build with these coordinates must actually link in: `self`,
    /// except a **race** build on linux, which is forced to [`Self::Exe`].
    ///
    /// The race runtime needs a fixed address layout, and `go build` refuses
    /// `-buildmode=pie` with `-race` on linux outright ("-buildmode=pie not
    /// supported when -race is enabled on linux/amd64"). This plugin calls
    /// `go tool link`, which does **not** enforce that: it accepts the
    /// combination and emits a binary that dies at startup with
    /// "ThreadSanitizer failed to allocate". So the choice has to be made here.
    ///
    /// darwin supports pie+race, so a variant asking for `pie` there keeps it.
    ///
    /// Applied once, at variant resolution, so `Factors::buildmode` is already
    /// the effective mode everywhere downstream. `needs_shared` and the link's
    /// `-buildmode=` then agree, and neither has to know about race.
    pub fn for_race(self, goos: &str, race: bool) -> Self {
        if race && goos == "linux" {
            Self::Exe
        } else {
            self
        }
    }
}

/// Resolved build variant: the concrete set of Go toolchain factors a target
/// compiles/links under. Produced by resolving a [`VariantRef`] (`v`/`vp` addr
/// args) against the `variants` provider_state (see
/// [`crate::plugingo::variant`]).
///
/// **Cache correctness:** every field here affects build output, so every field
/// must be reflected in the compile/golist/lint cache keys (the `Go*Def::hash`
/// functions). GOOS/GOARCH/GOEXPERIMENT/CGO are set as process env in the driver
/// `run()` (never as hashed config keys), so they are hashed via those `Def`s;
/// gcflags land on the `go tool compile` command line; ldflags land on the link
/// script (hashed transitively by the exec driver's run-script hash); `buildmode`
/// lands on both: `-shared` on the compile (hashed by `GoCompileDef`) and
/// `-buildmode=` on the link script.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Factors {
    pub goos: String,
    pub goarch: String,
    /// `-tags` build tags (file selection). Sorted for determinism.
    pub build_tags: Vec<String>,
    /// `GOEXPERIMENT` values. Sorted for determinism.
    pub goexperiment: Vec<String>,
    /// Flags passed verbatim to `go tool compile` (the `-gcflags` equivalent).
    /// Order preserved, because flag semantics can be order-sensitive.
    pub gcflags: Vec<String>,
    /// Flags passed verbatim to `go tool link` (the `-ldflags` equivalent).
    /// Order preserved.
    pub ldflags: Vec<String>,
    /// Link buildmode. Drives both `go tool link -buildmode=` and whether the
    /// compile steps get `-shared`. The two must agree, see
    /// [`BuildMode::needs_shared`]. A race build on linux overrides whatever the
    /// variant declared, see [`BuildMode::for_race`].
    pub buildmode: BuildMode,
    /// Build with the race detector (`-race` on `go list`, `go tool compile` and
    /// `go tool link`). Not a variant field: it is selected by asking for a
    /// `*_race` target, and the addr carries it as `race=1` (see
    /// [`VariantRef::race`]).
    ///
    /// Every archive in the link, stdlib included, must be built with race
    /// instrumentation. So `race` keys the archive cache exactly like
    /// `goos`/`goarch` do.
    pub race: bool,
    /// The variant's **debug tree**: the build `dlv test` makes. Every compile
    /// carries exactly `-N -l`, the standard library's included, and every
    /// link keeps DWARF ([`Self::apply_debug_tree`]). Not a variant field: it is
    /// selected by a `test_debug`/`xtest_debug` target, and the addr carries it
    /// as `debug=1` (see [`VariantRef::debug`]), so `heph inspect` names why the
    /// tree exists.
    ///
    /// Applied at variant resolution, so when a spec is built, `gcflags` and
    /// `ldflags` already say what the debug build passes. This flag has two other
    /// uses. It tells the std install, which takes no variant gcflags, to compile
    /// with `-N -l` as well. And it keys the tree apart in [`Self::variant_id`].
    pub debug: bool,
}

/// The `go tool compile` flags that disable optimizations (`-N`) and inlining
/// (`-l`): what `dlv test` passes as `-gcflags=all=-N -l`.
pub const DEBUG_GCFLAGS: [&str; 2] = ["-N", "-l"];

/// The `go tool link` flags that keep the symbol table (`-s=false`) and DWARF
/// (`-w=false`), whatever a flag before them said: the linker reads its
/// arguments with Go's `flag` package, where the last setting of a flag wins.
/// `-s` is a `flag.Bool`; `-w` a bool-like `flag.Value` whose explicit `false`
/// also overrides the "`-s` implies `-w`" default (cmd/link/internal/ld/main.go).
pub const DEBUG_LDFLAGS: [&str; 2] = ["-s=false", "-w=false"];

impl Factors {
    /// Whether this machine runs what they build.
    pub fn is_host(&self) -> bool {
        self.goos == hcore::htplatform::os() && self.goarch == hcore::htplatform::arch()
    }

    /// Turn these factors into the variant's debug tree ([`Self::debug`]).
    ///
    /// `gcflags` become exactly [`DEBUG_GCFLAGS`]; the variant's own are
    /// dropped. That is what `dlv test` builds: it passes `-gcflags=all=-N -l`,
    /// and in `go build` the last matching `-gcflags` replaces earlier ones,
    /// `GOFLAGS`' included. Replacing also keeps `-l` meaning "inlining off":
    /// it is a *counted* flag in `cmd/compile`, so a variant's `-l` or `-l=4`
    /// followed by another `-l` would raise the inlining level instead.
    ///
    /// `ldflags` stay the variant's, followed by [`DEBUG_LDFLAGS`], so a
    /// variant that strips its binaries (`-s`, `-w`) still links a debug test
    /// binary delve can read.
    pub fn apply_debug_tree(&mut self) {
        self.debug = true;
        self.gcflags = DEBUG_GCFLAGS.map(str::to_string).to_vec();
        self.ldflags
            .extend(DEBUG_LDFLAGS.iter().map(|f| (*f).to_string()));
    }

    /// A readable identifier for everything in this variant *except* `goos` and
    /// `goarch`, which callers carry as their own addr args.
    ///
    /// It makes the shared Go caches "one per module per variant"
    /// (`plugingo::gocache`): every driver that wants the variant's cache passes
    /// this one string. If each driver picked its own subset of the factors, two
    /// drivers could pick different ones. One variant would then get two caches,
    /// and neither would warm the other.
    ///
    /// It is readable and not a hash, because `heph tool scratch ls` shows it,
    /// and a hash cannot tell the user which cache it is. It is empty for a plain
    /// variant, so the common case carries no arg at all.
    ///
    /// It holds the *whole* variant, including `gcflags`, `ldflags` and
    /// `buildmode`, although `go list` reads none of them and `ldflags` reach no
    /// compile. A cache split by a factor its entries do not depend on costs a
    /// cold start on a rare variant. Two drivers that disagree about which factors
    /// count cost a permanently split cache on every variant.
    pub fn variant_id(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.build_tags.is_empty() {
            parts.push(format!("tags={}", self.build_tags.join("+")));
        }
        if !self.goexperiment.is_empty() {
            parts.push(format!("exp={}", self.goexperiment.join("+")));
        }
        if !self.gcflags.is_empty() {
            parts.push(format!("gc={}", self.gcflags.join("+")));
        }
        if !self.ldflags.is_empty() {
            parts.push(format!("ld={}", self.ldflags.join("+")));
        }
        if self.buildmode != BuildMode::default() {
            parts.push(format!("mode={}", self.buildmode.as_str()));
        }
        if self.race {
            parts.push("race".to_string());
        }
        if self.debug {
            parts.push("debug".to_string());
        }
        parts.join(",")
    }
}

/// Whether a build for `goos` with race mode `race` needs cgo.
///
/// Only race builds do, and only off darwin. Go's `runtime/race` pulls in the
/// prebuilt TSan runtime. It is a **cgo** package everywhere except darwin,
/// where `race_darwin_<arch>.go` supplies the syso-derived symbol information
/// directly and no C toolchain is needed. So a darwin race build stays as
/// hermetic as an ordinary one (`CGO_ENABLED=0`, internal linking), while a
/// linux race build enables cgo and links externally.
///
/// Only the implementation differs: `test_race` behaves identically on all
/// three supported targets.
pub fn cgo_required(goos: &str, race: bool) -> bool {
    race && goos != "darwin"
}

/// `CGO_ENABLED` value for these coordinates. See [`cgo_required`].
pub fn cgo_enabled_value(goos: &str, race: bool) -> &'static str {
    if cgo_required(goos, race) { "1" } else { "0" }
}

impl Factors {
    /// `CGO_ENABLED` value this factor set builds under. See [`cgo_required`].
    pub fn cgo_enabled_value(&self) -> &'static str {
        cgo_enabled_value(&self.goos, self.race)
    }
}

/// The variant coordinate carried on a target address: the variant `name` (`v`
/// arg) plus the `pkg` that defines it (`vp` arg; `""` = workspace root).
///
/// User-facing targets are addressed with `v` only; the provider resolves the
/// closest ancestor package defining that variant to fill in `pkg`. Every
/// internal / dependency target the provider emits carries the full `{v, vp}`
/// pair so the variant resolves identically no matter which subtree the target
/// lives in (see [`crate::plugingo::variant::resolve`]). `vp` is passed unchanged
/// down the whole dependency graph so the entire binary shares one factor set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VariantRef {
    pub name: String,
    pub pkg: String,
    /// Race-detector build (see [`Factors::race`]). Part of the coordinate, not
    /// of the variant: a `test_race` target puts `race=1` on every dependency
    /// address. So the whole graph (first-party, thirdparty and stdlib) resolves
    /// to race-instrumented archives, distinct from the ordinary ones under the
    /// same variant name.
    pub race: bool,
    /// Debug tree (see [`Factors::debug`]). Part of the coordinate, like
    /// `race`: a `test_debug` target puts `debug=1` on its binary's address, and
    /// from there on every archive beneath it, standard library included. So the
    /// tree is built apart from the ordinary one, and every debug run of the
    /// variant shares it.
    pub debug: bool,
}

impl VariantRef {
    pub fn new(name: impl Into<String>, pkg: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            pkg: pkg.into(),
            race: false,
            debug: false,
        }
    }

    /// This coordinate with the race flag set to `race`.
    pub fn with_race(mut self, race: bool) -> Self {
        self.race = race;
        self
    }

    /// This coordinate with the debug flag set to `debug`.
    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// The coordinate whose `_golist` answers this one's: the debug flag
    /// dropped. `go list` reads no gcflags or ldflags, so the debug tree lists
    /// its packages through the ordinary tree's `_golist` targets, already
    /// built by the `:test` it debugs, instead of listing them all again.
    pub fn listing(&self) -> Self {
        self.clone().with_debug(false)
    }

    /// Encode as addr args `{v, vp}`, plus `race=1` for a race build. `vp` is
    /// always emitted (even empty, for the root package) so a present `vp` key
    /// unambiguously marks a fully-resolved internal address vs. a bare user
    /// `@v=` address.
    ///
    /// `race` is emitted **only when set**. A `race=0` would change the address of
    /// every ordinary target, and miss every archive cached under the address
    /// without it.
    pub fn to_args(&self) -> BTreeMap<String, String> {
        let mut args = BTreeMap::new();
        args.insert("v".to_string(), self.name.clone());
        args.insert("vp".to_string(), self.pkg.clone());
        if self.race {
            args.insert(RACE_ARG.to_string(), "1".to_string());
        }
        // Like `race`, only when set: an ordinary address is unchanged.
        if self.debug {
            args.insert(DEBUG_ARG.to_string(), "1".to_string());
        }
        args
    }
}

/// Addr arg carrying the debug-tree flag down the dependency graph. `debug=1`
/// is the only accepted value; the key is absent on an ordinary build.
pub const DEBUG_ARG: &str = "debug";

/// Read the `debug` addr arg. Absent → `false`; `1` → `true`; anything else
/// is an error, for the reason [`race_from_args`] gives.
pub fn debug_from_args(args: &BTreeMap<String, String>) -> anyhow::Result<bool> {
    match args.get(DEBUG_ARG) {
        None => Ok(false),
        Some(v) if v == "1" => Ok(true),
        Some(other) => anyhow::bail!(
            "invalid `{DEBUG_ARG}` addr arg `{other}` (the only accepted value is `1`); \
             a test under delve is the `test_debug`/`xtest_debug` target"
        ),
    }
}

/// Addr arg carrying the race flag down the dependency graph. `race=1` is the
/// only accepted value; the key is absent on an ordinary build.
pub const RACE_ARG: &str = "race";

/// Read the `race` addr arg. Absent → `false`; `1` → `true`; anything else is an
/// error. Otherwise a typo (`race=true`, `race=yes`) would silently build without
/// instrumentation and report a clean run.
pub fn race_from_args(args: &BTreeMap<String, String>) -> anyhow::Result<bool> {
    match args.get(RACE_ARG) {
        None => Ok(false),
        Some(v) if v == "1" => Ok(true),
        Some(other) => anyhow::bail!(
            "invalid `{RACE_ARG}` addr arg `{other}` (the only accepted value is `1`); \
             a race test is the `test_race`/`xtest_race` target, a race binary \
             (macOS only) is `build@{RACE_ARG}=1`"
        ),
    }
}

pub fn current_goos() -> String {
    // Go's GOOS naming matches the canonical (Go/OCI) convention.
    hcore::htplatform::os().to_string()
}

pub fn current_goarch() -> String {
    // Go's GOARCH naming matches the canonical (Go/OCI) convention.
    hcore::htplatform::arch().to_string()
}

#[cfg(test)]
mod tests {
    /// The plain variant carries nothing, so the common workspace's cache addr
    /// stays short and an empty `var=` never appears.
    #[test]
    fn a_plain_variant_has_an_empty_id() {
        assert_eq!(Factors::default().variant_id(), "");
    }

    /// Every factor must move the id. A factor that does not makes two variants
    /// share one cache silently.
    #[test]
    fn every_factor_moves_the_variant_id() {
        let base = Factors::default().variant_id();
        let mut cases: Vec<(&str, Factors)> = Vec::new();

        cases.push((
            "build_tags",
            Factors {
                build_tags: vec!["integration".to_string()],
                ..Default::default()
            },
        ));
        cases.push((
            "goexperiment",
            Factors {
                goexperiment: vec!["arenas".to_string()],
                ..Default::default()
            },
        ));
        cases.push((
            "gcflags",
            Factors {
                gcflags: vec!["-N".to_string()],
                ..Default::default()
            },
        ));
        cases.push((
            "ldflags",
            Factors {
                ldflags: vec!["-s".to_string()],
                ..Default::default()
            },
        ));
        cases.push((
            "buildmode",
            Factors {
                buildmode: BuildMode::Pie,
                ..Default::default()
            },
        ));
        cases.push((
            "race",
            Factors {
                race: true,
                ..Default::default()
            },
        ));
        cases.push((
            "debug",
            Factors {
                debug: true,
                ..Default::default()
            },
        ));

        for (what, f) in cases {
            assert_ne!(f.variant_id(), base, "{what} must move the variant id");
        }
    }

    /// Callers carry `goos`/`goarch` as their own addr args. With them in the id
    /// too, each would be in the addr twice.
    #[test]
    fn the_variant_id_excludes_goos_and_goarch() {
        let f = Factors {
            goos: "darwin".to_string(),
            goarch: "arm64".to_string(),
            ..Default::default()
        };
        assert_eq!(f.variant_id(), "");
    }

    /// Two variants with the same factors get one id, so they share one cache.
    #[test]
    fn equal_variants_share_one_id() {
        let a = Factors {
            build_tags: vec!["x".to_string(), "y".to_string()],
            race: true,
            ..Default::default()
        };
        let b = a.clone();
        assert_eq!(a.variant_id(), b.variant_id());
    }

    use super::*;

    #[test]
    fn test_variant_ref_to_args() {
        let vref = VariantRef::new("release", "app");
        let args = vref.to_args();
        assert_eq!(args.get("v").map(String::as_str), Some("release"));
        assert_eq!(args.get("vp").map(String::as_str), Some("app"));
    }

    #[test]
    fn test_variant_ref_root_pkg_emits_empty_vp() {
        let vref = VariantRef::new("release", "");
        let args = vref.to_args();
        assert_eq!(args.get("vp").map(String::as_str), Some(""));
    }

    // The compile's `-shared` and the link's `-buildmode=` must agree. A
    // `-shared` archive cannot be linked into a non-PIE executable: the link
    // fails with `cannot handle R_ARM64_TLS_IE (sym runtime.load_g)`. If the two
    // disagree, no Go binary links.
    #[test]
    fn shared_is_required_exactly_for_pie() {
        assert!(BuildMode::Pie.needs_shared());
        assert!(!BuildMode::Exe.needs_shared());
    }

    // `NAMES` feeds the "allowed: …" errors and the state schema. It must list
    // exactly what `parse` accepts and what `as_str` emits.
    #[test]
    fn buildmode_names_roundtrip_through_parse() {
        for name in BuildMode::NAMES {
            let mode = BuildMode::parse(name).unwrap_or_else(|| panic!("`{name}` must parse"));
            assert_eq!(mode.as_str(), *name);
        }
        // And the other direction: no mode parses that `NAMES` leaves out.
        assert_eq!(
            BuildMode::ALL.map(BuildMode::as_str).as_slice(),
            BuildMode::NAMES
        );
        assert!(BuildMode::parse("c-archive").is_none());
        assert!(BuildMode::parse("").is_none());
        assert_eq!(
            BuildMode::param_type(),
            hcore::htvalue::signature::ParamType::one_of(["exe", "pie"])
        );
    }

    #[test]
    fn buildmode_defaults_to_exe() {
        assert_eq!(Factors::default().buildmode, BuildMode::Exe);
    }

    // ---- race ----

    /// The addr args of an ordinary target do not mention race. Caches hold
    /// archives under the address without it, and a `race=0` would miss them all.
    #[test]
    fn non_race_variant_ref_emits_no_race_arg() {
        let args = VariantRef::new("dev", "app").to_args();
        assert_eq!(args.keys().collect::<Vec<_>>(), vec!["v", "vp"]);
        assert!(!args.contains_key(RACE_ARG));
    }

    #[test]
    fn race_variant_ref_emits_race_arg() {
        let args = VariantRef::new("dev", "app").with_race(true).to_args();
        assert_eq!(args.get(RACE_ARG).map(String::as_str), Some("1"));
        // Race leaves the variant coordinate itself unchanged.
        assert_eq!(args.get("v").map(String::as_str), Some("dev"));
        assert_eq!(args.get("vp").map(String::as_str), Some("app"));
    }

    #[test]
    fn race_from_args_reads_the_flag() {
        assert!(!race_from_args(&BTreeMap::new()).unwrap());
        assert!(race_from_args(&VariantRef::new("d", "").with_race(true).to_args()).unwrap());
    }

    /// A typo must be an error. Treating `race=true` as "no race" would build
    /// without instrumentation and report a clean run, and the user could not
    /// detect that.
    #[test]
    fn race_from_args_rejects_anything_but_one() {
        for bad in ["true", "yes", "0", ""] {
            let args = BTreeMap::from([(RACE_ARG.to_string(), bad.to_string())]);
            let err = race_from_args(&args).expect_err("must reject `{bad}`");
            assert!(
                err.to_string().contains("test_race"),
                "the error should point at the supported way in: {err}"
            );
        }
    }

    /// darwin's `runtime/race` is pure Go plus a syso, so a darwin race build
    /// needs no C toolchain. Everywhere else it is a cgo package. Only a race
    /// build enables cgo.
    #[test]
    fn cgo_only_for_a_non_darwin_race_build() {
        assert!(cgo_required("linux", true));
        assert!(!cgo_required("darwin", true));
        assert!(!cgo_required("linux", false));
        assert!(!cgo_required("darwin", false));
        assert_eq!(cgo_enabled_value("linux", true), "1");
        assert_eq!(cgo_enabled_value("darwin", true), "0");
        assert_eq!(cgo_enabled_value("linux", false), "0");
    }

    /// A linux race build must not link PIE. `go build` refuses the combination,
    /// but `go tool link` accepts it and emits a binary that dies at startup with
    /// "ThreadSanitizer failed to allocate". The override wins over an explicit
    /// `buildmode = "pie"` in the variant, because that binary cannot run.
    #[test]
    fn linux_race_is_forced_off_pie() {
        assert_eq!(BuildMode::Pie.for_race("linux", true), BuildMode::Exe);
        assert_eq!(BuildMode::Exe.for_race("linux", true), BuildMode::Exe);
    }

    /// darwin supports pie+race, and an ordinary build keeps exactly the mode its
    /// variant asked for.
    #[test]
    fn for_race_leaves_every_other_case_alone() {
        assert_eq!(BuildMode::Pie.for_race("darwin", true), BuildMode::Pie);
        assert_eq!(BuildMode::Pie.for_race("linux", false), BuildMode::Pie);
        assert_eq!(BuildMode::Pie.for_race("darwin", false), BuildMode::Pie);
        assert_eq!(BuildMode::Exe.for_race("darwin", true), BuildMode::Exe);
    }

    /// Forcing `exe` must also drop `-shared` from the compile. Otherwise the
    /// archives do not link.
    #[test]
    fn forcing_exe_for_race_also_drops_shared() {
        assert!(!BuildMode::Pie.for_race("linux", true).needs_shared());
        assert!(BuildMode::Pie.for_race("darwin", true).needs_shared());
    }

    #[test]
    fn factors_expose_the_cgo_rule() {
        let f = Factors {
            goos: "linux".into(),
            goarch: "arm64".into(),
            race: true,
            ..Default::default()
        };
        assert_eq!(f.cgo_enabled_value(), "1");
    }

    /// Two factor sets that differ only in race are different cache keys.
    #[test]
    fn race_changes_factor_identity() {
        let base = Factors {
            goos: "linux".into(),
            goarch: "amd64".into(),
            ..Default::default()
        };
        let racy = Factors {
            race: true,
            ..base.clone()
        };
        assert_ne!(base, racy);
    }

    /// `debug=1` is on the addr only when set, so an ordinary address, and
    /// every cache key beneath it, is unchanged.
    #[test]
    fn debug_variant_ref_emits_debug_arg_only_when_set() {
        let plain = VariantRef::new("host", "");
        assert!(!plain.to_args().contains_key(DEBUG_ARG));
        let debug = plain.clone().with_debug(true);
        assert_eq!(
            debug.to_args().get(DEBUG_ARG).map(String::as_str),
            Some("1")
        );
        assert_eq!(debug.listing(), plain, "listing drops the debug flag");
        assert!(debug_from_args(&debug.to_args()).unwrap());
        assert!(!debug_from_args(&plain.to_args()).unwrap());
        let bogus = BTreeMap::from([(DEBUG_ARG.to_string(), "true".to_string())]);
        assert!(debug_from_args(&bogus).is_err());
    }
}
