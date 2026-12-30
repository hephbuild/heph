mod addr_util;
mod cc_toolchain;
mod delve;
mod deps;
mod driver_compile;
mod driver_download;
mod driver_format;
mod driver_golist;
mod driver_link;
mod driver_lint;
mod driver_lint_facts;
mod driver_lint_inspect;
mod driver_lint_std_facts;
mod driver_testmain;
mod embed;
pub(crate) mod errors;
mod factors;
mod gen_testmain;
pub mod gocache;
pub mod govet;
mod host_toolchain;
mod lint_staging;
mod listed;
mod module_fetch;
#[cfg(test)]
mod parse_pins;
mod parse_util;
mod pkg_analysis;
mod provider;
mod target_attached;
mod target_bin;
mod target_golist;
mod target_lib;
mod target_modfiles;
mod target_std;
mod target_test;
mod thirdparty;
mod tool_log;
mod toolchain;
mod toolchain_probe;
mod variant;

pub use driver_compile::GoCompileDriver;
pub use driver_download::GoDownloadDriver;
pub use driver_format::{GoFormatDriver, format_sources_pattern};
pub use driver_golist::GoGolistDriver;
pub use driver_link::GoLinkDriver;
pub use driver_lint::{GoLintDriver, GoLintFixDriver, GoLintGateDriver};
pub use driver_lint_facts::GoLintFactsDriver;
pub use driver_lint_inspect::GoLintInspectDriver;
pub use driver_lint_std_facts::GoLintStdFactsDriver;
pub use driver_testmain::GoTestmainDriver;
// For `plugingo-e2e`, which swaps in one finding a counting `go`
// (`with_host_path`).
pub use host_toolchain::GoHostToolchainDriver;
pub use plugin_sdk::WalkIgnore;
pub use provider::{Config, Provider};
// `DEFAULT_GO_VERSION` / `HOST` / `checksum_key` are re-exported for the
// `plugingo-e2e` harness: it must pin the same toolchain this provider does and
// render `checksums` keys exactly as the driver looks them up. It used to spell
// its own copies, which is a silent-failure shape — a checksum key that matches
// nothing is not an error, it downloads the SDK unverified (the driver only
// warns), so a drifted copy leaves the suite green while it tests an unverified
// toolchain.
pub use toolchain::{DEFAULT_GO_VERSION, GoToolchainDriver, HOST, checksum_key};
// The `std:install` prelude, for the `plugingo-e2e` test that runs it on a
// staged toolchain beside the managed drivers' GOROOT arithmetic (I7). A copy
// of the prelude there would test the copy.
pub use addr_util::go_run_prelude;
// A `package.bin`, for the test in `crates/e2e` that runs `go.testmain` on a
// machine without Go.
pub use pkg_analysis::{GoPackage, encode_go_package};
pub use toolchain::go_probe_env_shell;

pub mod runner;

/// Every driver the go plugin exports, each under the local name its
/// `config()` reports. `runner` is the environment every Go *tool* runs in
/// ([`runner::read_runner_option`]); it is not the generated test targets'.
/// The cdylib exports exactly this list, and in-process tests that stand the
/// plugin up take it from here rather than from a copy.
pub fn managed_drivers(
    runner: Option<String>,
) -> Vec<Box<dyn hdriver_support::driver_managed::ManagedDriver>> {
    vec![
        Box::new(GoGolistDriver::new().with_default_runner(runner.clone())),
        // Hermetic Go toolchain: downloads + extracts the pinned SDK that
        // backs every Go build/list/test target.
        Box::new(GoToolchainDriver),
        // `gotool = "host"` as a target, probed in the runner's environment.
        Box::new(host_toolchain::GoHostToolchainDriver::new().with_default_runner(runner.clone())),
        // A launcher toolchain's GOROOT, cached on this machine.
        Box::new(
            toolchain_probe::GoToolchainProbeDriver::new().with_default_runner(runner.clone()),
        ),
        Box::new(GoCompileDriver::new().with_default_runner(runner.clone())),
        // Binary and test-binary links: importcfg from per-lib groups, a fixed
        // environment, flags as argv.
        Box::new(GoLinkDriver::new().with_default_runner(runner.clone())),
        Box::new(GoDownloadDriver::new().with_default_runner(runner.clone())),
        Box::new(GoTestmainDriver),
        // Per-package go/analysis (vet) with serialized facts, nogo-style.
        Box::new(GoLintDriver::new().with_default_runner(runner.clone())),
        // The facts of a package nobody lints (third-party, config-less
        // modules), for the linted packages that import it.
        Box::new(GoLintFactsDriver::new().with_default_runner(runner.clone())),
        // The whole standard library's facts, one target per variant.
        Box::new(GoLintStdFactsDriver::new().with_default_runner(runner.clone())),
        // Gate: fails the build when a package's lint report has findings.
        Box::new(GoLintGateDriver::new()),
        // Fix: applies the report's suggested fixes back into source (codegen).
        Box::new(GoLintFixDriver::new()),
        // Inspect: what a package's lint enables and suppresses (A18).
        Box::new(GoLintInspectDriver::new().with_default_runner(runner.clone())),
        // Formatters (gofmt/gofumpt/goimports) via heph-govet's -format mode.
        Box::new(GoFormatDriver::fix().with_default_runner(runner.clone())),
        Box::new(GoFormatDriver::check().with_default_runner(runner)),
    ]
}
