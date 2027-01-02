//! These tests record what crosses the plugin interface. For each scenario, they
//! compare the requests that the fixture plugin received and the answers that
//! heph got with the files in `recorded/`. The library is opened with a real
//! `dlopen`. A scenario ends by closing the plugin, and fails if an object is
//! left.
//!
//! Each scenario is played at every protocol number, with a heph that speaks up
//! to that number: see `recordings.rs`. Only the recording of the newest number
//! may change. To record an intended change, run
//! `HEPH_FIXTURE_UPDATE=1 cargo test -p plugin-test-fixture --test conformance`,
//! then read the diff of `recorded/`.

mod assets;
mod backend;
mod complete;
mod driver;
mod ending;
mod every_op;
mod failures;
mod functions;
mod guests;
mod harness;
mod hook;
mod host;
mod late;
mod link;
mod logs;
mod materials;
mod network;
mod presenter;
mod provider;
mod recordings;
mod run;
mod runner;
mod runner_json;
mod schemas;
mod secrets;
mod source;
mod terminal;
mod timeout;

use assets::{assets, assets_cancel, assets_let_go, assets_none, provider_assets};
use backend::{backend_files, backend_material, backend_secrets, backends, backends_let_go};
use driver::{drivers, drivers_full, transitive, transitive_full};
use ending::{cancel, cancel_answered, cancel_scope, cancel_terminal, let_go, run_panics};
use failures::{failures, failures_of_heph, panics_of_heph};
use functions::{function_calls, function_calls_let_go, function_calls_outcomes, functions};
use guests::guests;
use hook::hooks;
use link::Protocol;
use logs::{log_filter, log_secrets, logs};
use materials::materials;
use network::network_checks;
use presenter::{presenters, presenters_full};
use provider::{callbacks, lists, provider, provider_full, slice};
use run::{run_failures, run_failures_full, run_given, run_given_full};
use run::{run_output, run_output_full, without_ids};
use runner::{prepare_exec, prepare_exec_path, runner_network, runner_panics, runners};
use schemas::schemas;
use secrets::credential_secrets;
use source::{source_asks, source_sign_in, sources, sources_full, sources_let_go};
use terminal::{run_inherit, run_terminal};
use timeout::timeout;
use {anyhow::Context as _, link::Link, tokio::runtime::Runtime};

macro_rules! names {
    ($($scenario:ident,)*) => {
        /// Each scenario's name, which is its recording's.
        const SCENARIOS: &[&str] = &[$(stringify!($scenario)),*];
    };
}

/// Makes a module for one link. Each scenario is a test in it, which plays the
/// scenario at every number.
macro_rules! over {
    ($link:ident as $over:ident: $($scenario:ident,)*) => {
        mod $over {
            $(
                #[tokio::test(flavor = "multi_thread")]
                async fn $scenario() -> anyhow::Result<()> {
                    for number in super::harness::numbers(stringify!($scenario))? {
                        let played = super::$scenario(&super::$link { number }).await;
                        anyhow::Context::with_context(played, || super::at(number))?;
                    }
                    super::every_op::tell()
                }
            )*
        }
    };
}

/// Hands every scenario to macro `$to`, after `$first`.
macro_rules! scenarios { ($to:ident! $($first:tt)*) => { $to! { $($first)*
    slice,
    provider,
    provider_full,
    provider_assets,
    lists,
    callbacks,
    drivers,
    drivers_full,
    transitive,
    transitive_full,
    network_checks,
    run_given,
    run_given_full,
    without_ids,
    run_output,
    run_output_full,
    run_failures,
    run_failures_full,
    run_terminal,
    run_inherit,
    run_panics,
    cancel,
    cancel_answered,
    cancel_terminal,
    cancel_scope,
    let_go,
    timeout,
    prepare_exec_path,
    functions,
    function_calls,
    function_calls_outcomes,
    function_calls_let_go,
    guests,
    hooks,
    runners,
    runner_panics,
    runner_network,
    prepare_exec,
    presenters,
    presenters_full,
    backends,
    backend_files,
    backend_material,
    backends_let_go,
    backend_secrets,
    sources,
    sources_full,
    source_asks,
    source_sign_in,
    sources_let_go,
    credential_secrets,
    materials,
    schemas,
    assets,
    assets_none,
    assets_cancel,
    assets_let_go,
    logs,
    log_filter,
    log_secrets,
    failures,
    failures_of_heph,
    panics_of_heph,
}}}
scenarios!(names!);
scenarios!(over! Protocol as protocol:);

macro_rules! at_once {
    ($($scenario:ident,)*) => {
        /// Plays every scenario that has the number of `link`, all at once in
        /// this process. Each has its own thread and its own `runtime`.
        fn all_at(link: &dyn Link, runtime: fn() -> std::io::Result<Runtime>) -> anyhow::Result<()> {
            std::thread::scope(|threads| {
                let all = [$(
                    (stringify!($scenario), threads.spawn(move || {
                        if !harness::numbers(stringify!($scenario))?.contains(&link.number()) {
                            return Ok(());
                        }
                        let runtime = runtime().context("a runtime")?;
                        runtime.block_on($scenario(link))
                    })),
                )*];
                for (scenario, ended) in all {
                    let ended = ended.join().map_err(|_| anyhow::anyhow!("it panicked"));
                    ended.flatten().with_context(|| format!("the scenario {scenario}"))?;
                }
                Ok(())
            })
        }
    };
}
scenarios!(at_once!);

/// Runs [`all_at`] for every number, one after the other.
fn all_over<L: Link>(
    link: fn(u32) -> L,
    runtime: fn() -> std::io::Result<Runtime>,
) -> anyhow::Result<()> {
    for number in (1..=link::newest()?).rev() {
        all_at(&link(number), runtime).with_context(|| at(number))?;
    }
    Ok(())
}

fn at(number: u32) -> String {
    format!("with a heph that speaks up to protocol {number}")
}
