/// The version an unpatched artifact reports: a local `cargo build`, a test
/// binary, or anything CI did not stamp. `hselfupdate` compares against it to
/// recognise a dev build.
pub const DEV_VERSION: &str = "v0.0.0-dev";

/// Width in bytes of the build-version slot. The "Build" job of the CI workflow
/// writes the version into the compiled artifact (`scripts/patch-slot.sh`).
/// [`FLAVOUR_SLOT_LEN`] is the same mechanism for the release flavour.
///
/// The version must not be an input of the compile, as with
/// `option_env!("HEPH_BUILD_VERSION")`. `version.sh` puts `git describe` and the
/// CI run number into it, so it changes on every push. Almost every workspace
/// crate depends on `core`, so each push would then compile most of them again:
/// that was about 68% of the compile time of the CI build job.
const VERSION_SLOT_LEN: usize = 64;

/// The initial content of the slot. The patch script finds the slot in the
/// compiled artifact by this marker and checks that there is only one. An
/// unpatched slot still starts with it, and [`parse_version_slot`] then returns
/// [`DEV_VERSION`].
const VERSION_SLOT_MARKER: &[u8] = b"HEPH_VERSION_SLOT_V1";

const _: () = assert!(
    VERSION_SLOT_MARKER.len() < VERSION_SLOT_LEN,
    "the version slot marker must fit within the slot, with room for a nul"
);

#[expect(
    clippy::indexing_slicing,
    reason = "const-evaluated at compile time: `i` is loop-bounded by \
              VERSION_SLOT_MARKER.len(), which a `const_assert` above keeps under \
              VERSION_SLOT_LEN — an out-of-bounds index fails the build, it can't panic at runtime"
)]
const fn version_slot_init() -> [u8; VERSION_SLOT_LEN] {
    let mut buf = [0u8; VERSION_SLOT_LEN];
    let mut i = 0;
    while i < VERSION_SLOT_MARKER.len() {
        buf[i] = VERSION_SLOT_MARKER[i];
        i += 1;
    }
    buf
}

#[used]
static VERSION_SLOT: [u8; VERSION_SLOT_LEN] = version_slot_init();

/// Read the content of a version slot: [`DEV_VERSION`] if it still has the
/// marker or is all zeros, otherwise the bytes up to the first nul, as UTF-8.
/// Separate from [`current`] so that tests can pass any slot content.
fn parse_version_slot(slot: &[u8; VERSION_SLOT_LEN]) -> &str {
    if slot.starts_with(VERSION_SLOT_MARKER) {
        return DEV_VERSION;
    }
    let end = slot.iter().position(|&b| b == 0).unwrap_or(slot.len());
    match slot.get(..end).and_then(|s| std::str::from_utf8(s).ok()) {
        // An all-zero slot is "stamped with nothing", which is not a version.
        Some("") | None => DEV_VERSION,
        Some(v) => v,
    }
}

/// This artifact's build version, e.g. `v0.1.0-build.5.1464+g36e65abc`, or
/// [`DEV_VERSION`] when it was never stamped. [`VERSION_SLOT_LEN`] says why the
/// version is patched in after the build and is not a compile-time constant.
///
/// The `OnceLock` gives callers a `&'static str`: [`std::ptr::read_volatile`]
/// returns the slot by value, so its bytes cannot be borrowed for `'static`.
/// [`flavour`] says why the read must be volatile.
pub fn current() -> &'static str {
    static CURRENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CURRENT.get_or_init(|| {
        // SAFETY: `VERSION_SLOT` is a valid, always-initialized `'static`
        // array; reading it by volatile load is always sound, it just forces an
        // actual memory access instead of the compile-time-known value.
        let slot = unsafe { std::ptr::read_volatile(&raw const VERSION_SLOT) };
        parse_version_slot(&slot).to_string()
    })
}

/// Width in bytes of the release-flavour slot. The "Build" job of the CI workflow
/// writes the flavour into the compiled binary (`scripts/patch-slot.sh`).
/// `heph version` and self-upgrade (`hselfupdate`) read it to tell the std and
/// debug flavours apart.
///
/// Both flavours of a release come from one compile (see the note on
/// `[profile.release]` in the root `Cargo.toml`), so a compile-time constant
/// would be the same in both. `strip` keeps this slot, because it is ordinary
/// `.rodata` and not a debug section or a symbol-table entry.
const FLAVOUR_SLOT_LEN: usize = 32;

/// The initial content of the slot. The patch script finds the slot in the
/// compiled binary by this marker and checks that there is only one. An unpatched
/// slot (a local `cargo build`, or any test binary) still starts with it, and
/// [`parse_flavour_slot`] then returns `""`, the std flavour.
const FLAVOUR_SLOT_MARKER: &[u8] = b"HEPH_FLAVOUR_SLOT_V1";

const _: () = assert!(
    FLAVOUR_SLOT_MARKER.len() < FLAVOUR_SLOT_LEN,
    "the flavour slot marker must fit within the slot, with room for a nul"
);

#[expect(
    clippy::indexing_slicing,
    reason = "const-evaluated at compile time: `i` is loop-bounded by \
              FLAVOUR_SLOT_MARKER.len(), which a `const_assert` below keeps under \
              FLAVOUR_SLOT_LEN — an out-of-bounds index fails the build, it can't panic at runtime"
)]
const fn flavour_slot_init() -> [u8; FLAVOUR_SLOT_LEN] {
    let mut buf = [0u8; FLAVOUR_SLOT_LEN];
    let mut i = 0;
    while i < FLAVOUR_SLOT_MARKER.len() {
        buf[i] = FLAVOUR_SLOT_MARKER[i];
        i += 1;
    }
    buf
}

#[used]
static FLAVOUR_SLOT: [u8; FLAVOUR_SLOT_LEN] = flavour_slot_init();

/// Read the content of a flavour slot: empty (std) if it still has the marker or
/// is all zeros, which is how CI stamps std. Otherwise the bytes up to the first
/// nul, as UTF-8. Separate from [`flavour`] so that tests can pass any slot
/// content.
fn parse_flavour_slot(slot: &[u8; FLAVOUR_SLOT_LEN]) -> &str {
    if slot.starts_with(FLAVOUR_SLOT_MARKER) {
        return "";
    }
    let end = slot.iter().position(|&b| b == 0).unwrap_or(slot.len());
    slot.get(..end)
        .and_then(|s| std::str::from_utf8(s).ok())
        .unwrap_or("")
}

/// This binary's release flavour: `""` for the default "std" build, or a name
/// like `"debug"`. [`FLAVOUR_SLOT_LEN`] says why the flavour is patched in after
/// the build and is not a compile-time constant.
///
/// The read of [`FLAVOUR_SLOT`] must be volatile. With a plain read, LLVM
/// replaces the immutable `static` by its known initial value (it does so in
/// this project's release profile). heph would then silently ignore what
/// `scripts/patch-slot.sh` wrote into the compiled file.
///
/// The volatile read returns the bytes by value, so this returns a `String` and
/// not a `&'static str`.
pub fn flavour() -> String {
    // SAFETY: `FLAVOUR_SLOT` is a valid, always-initialized `'static` array;
    // reading it by volatile load is always sound, it just forces an actual
    // memory access instead of the compile-time-known value.
    let slot = unsafe { std::ptr::read_volatile(&raw const FLAVOUR_SLOT) };
    parse_flavour_slot(&slot).to_string()
}

/// [`current`] with the release flavour, if any, added to the semver build
/// metadata. `heph version` and diagnostic banners show this. [`current`] itself
/// has no flavour, because the version pin of self-upgrade and telemetry need
/// the plain tag.
///
/// The version that CI stamps already has build metadata (a commit hash, e.g.
/// `v1.2.3+gcf0045d9`), and semver allows only one `+`. So the flavour is added
/// after a `.`: `v1.2.3+gcf0045d9.debug`.
pub fn reported() -> String {
    fold_flavour_into_version(current(), &flavour())
}

/// The text part of [`reported`]. It is separate so that a test can pass any
/// `version`: [`current`] is fixed for an artifact.
fn fold_flavour_into_version(version: &str, flavour: &str) -> String {
    if flavour.is_empty() {
        return version.to_string();
    }
    match version.split_once('+') {
        Some((core, build)) => format!("{core}+{build}.{flavour}"),
        None => format!("{version}+{flavour}"),
    }
}

/// A [semver](https://semver.org/) version decomposed into its segments.
///
/// `major`/`minor`/`patch` are the numeric core. `pre_release` is the dot-joined
/// pre-release identifiers (the `-` segment), `build` is the build metadata (the
/// `+` segment). Both are `None` when absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer<'a> {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre_release: Option<&'a str>,
    pub build: Option<&'a str>,
}

/// Parse a semver string into its segments. A leading `v` is allowed, because
/// heph stamps versions as e.g. `v0.0.0-dev`. Returns `None` if the numeric core
/// is malformed, and callers then leave the segments out.
pub fn parse(version: &str) -> Option<SemVer<'_>> {
    let version = version.strip_prefix('v').unwrap_or(version);

    // Build metadata (`+`) can itself contain `-`, so split it off before the
    // pre-release `-`.
    let (rest, build) = match version.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (version, None),
    };
    let (core, pre_release) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };

    let mut nums = core.split('.');
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next()?.parse().ok()?;
    let patch = nums.next()?.parse().ok()?;
    if nums.next().is_some() {
        return None;
    }

    Some(SemVer {
        major,
        minor,
        patch,
        pre_release: pre_release.filter(|s| !s.is_empty()),
        build: build.filter(|s| !s.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_version() {
        assert_eq!(
            parse("v1.2.3-alpha.1+build.7"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                pre_release: Some("alpha.1"),
                build: Some("build.7"),
            })
        );
    }

    #[test]
    fn parses_without_v_prefix() {
        assert_eq!(
            parse("10.20.30"),
            Some(SemVer {
                major: 10,
                minor: 20,
                patch: 30,
                pre_release: None,
                build: None,
            })
        );
    }

    #[test]
    fn parses_dev_default() {
        assert_eq!(
            parse(current()),
            Some(SemVer {
                major: 0,
                minor: 0,
                patch: 0,
                pre_release: Some("dev"),
                build: None,
            })
        );
    }

    #[test]
    fn build_metadata_may_contain_hyphen() {
        let v = parse("v1.0.0+exp-sha.5114f85").unwrap();
        assert_eq!(v.pre_release, None);
        assert_eq!(v.build, Some("exp-sha.5114f85"));
    }

    #[test]
    fn pre_release_only() {
        let v = parse("2.3.4-rc.1").unwrap();
        assert_eq!(v.pre_release, Some("rc.1"));
        assert_eq!(v.build, None);
    }

    #[test]
    fn rejects_malformed_core() {
        assert_eq!(parse("1.2"), None);
        assert_eq!(parse("1.2.3.4"), None);
        assert_eq!(parse("v1.x.3"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn flavour_is_empty_when_never_patched() {
        // Test binaries are never touched by `scripts/patch-slot.sh`.
        assert_eq!(flavour(), "");
        assert_eq!(reported(), current());
    }

    #[test]
    fn fold_flavour_into_version_appends_bare_when_no_build_metadata() {
        assert_eq!(fold_flavour_into_version("v1.2.3", "debug"), "v1.2.3+debug");
    }

    #[test]
    fn fold_flavour_into_version_joins_existing_build_metadata_with_a_dot() {
        // The version from CI already has a commit hash as build metadata. A
        // second `+` (`v1.2.3+gcf0045d9+debug`) is not valid semver.
        assert_eq!(
            fold_flavour_into_version("v1.2.3+gcf0045d9", "debug"),
            "v1.2.3+gcf0045d9.debug"
        );
    }

    #[test]
    fn fold_flavour_into_version_is_a_no_op_for_the_std_flavour() {
        assert_eq!(
            fold_flavour_into_version("v1.2.3+gcf0045d9", ""),
            "v1.2.3+gcf0045d9"
        );
        assert_eq!(fold_flavour_into_version("v1.2.3", ""), "v1.2.3");
    }

    #[test]
    fn parse_flavour_slot_unpatched_marker_is_empty() {
        assert_eq!(parse_flavour_slot(&flavour_slot_init()), "");
    }

    #[test]
    fn parse_version_slot_unpatched_marker_is_the_dev_sentinel() {
        assert_eq!(parse_version_slot(&version_slot_init()), DEV_VERSION);
    }

    #[test]
    fn parse_version_slot_reads_patched_value() {
        let stamped = b"v1.2.3-build.4.567+gabcdef0";
        let mut slot = [0u8; VERSION_SLOT_LEN];
        slot[..stamped.len()].copy_from_slice(stamped);
        assert_eq!(parse_version_slot(&slot), "v1.2.3-build.4.567+gabcdef0");
    }

    #[test]
    fn parse_version_slot_all_zero_is_the_dev_sentinel() {
        // An all-zero slot is not an empty version. An empty version does not
        // equal DEV_VERSION, so self-upgrade would treat an unstamped build as
        // a real release and try to upgrade it.
        assert_eq!(parse_version_slot(&[0u8; VERSION_SLOT_LEN]), DEV_VERSION);
    }

    #[test]
    fn the_version_slot_holds_a_realistic_ci_version() {
        // The slot has a fixed width, and `patch-slot.sh` fails the release
        // build if the value does not fit. `version.sh` makes
        // `<tag>-build.<n>.<run>+g<sha>`, so a long one of those must fit.
        let realistic = "v10.20.30-build.1234.56789+gabcdef01";
        assert!(
            realistic.len() < VERSION_SLOT_LEN,
            "{realistic} ({} bytes) must fit the {VERSION_SLOT_LEN}-byte slot",
            realistic.len()
        );
    }

    #[test]
    fn an_unpatched_build_reports_the_dev_sentinel() {
        // Test binaries are never touched by `scripts/patch-slot.sh`.
        assert_eq!(current(), DEV_VERSION);
    }

    #[test]
    fn parse_flavour_slot_reads_patched_value() {
        let mut slot = [0u8; FLAVOUR_SLOT_LEN];
        slot[..b"debug".len()].copy_from_slice(b"debug");
        assert_eq!(parse_flavour_slot(&slot), "debug");
    }

    #[test]
    fn parse_flavour_slot_all_zero_is_empty() {
        // CI's patch script writes all zeros for the "std" flavour.
        assert_eq!(parse_flavour_slot(&[0u8; FLAVOUR_SLOT_LEN]), "");
    }
}
