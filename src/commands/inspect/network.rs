//! `heph inspect network`: which CAs were added to this machine, and what commands
//! get of them. The search is the engine's, so the report shows what a run does.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;
use hexecrunner::machine::settings::{AddedCa, CaSource, Found, MODE_ENV, Nothing};
use hexecrunner::machine::table::{MAIN_CA_VAR, PROXY_VARS};
use hexecrunner::machine::{OwnEnv, bundle, certs};

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::net_check::{self, CheckFailed, CheckResult, Lists, Report, names};
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::Engine;
use crate::engine::driver::{NetworkCheck, Timeout};
use crate::engine::execrunner_host::{NetworkOutcome, NetworkReport};
use crate::engine::network_check::{ConnectedFrom, NetworkAsk, NetworkChecked};
use crate::engine::request_state::RequestState;
use crate::htaddr::Addr;
use crate::tui::LogSink;
use crate::tui::session::SessionSlot;
use crate::tui::text::escape_control;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name). With it, the report also covers the
    /// runner of that target
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: Option<String>,
    /// Connect to this host as the target would, and show who signed its certificate
    /// (e.g. example.com:8443). Exits 0 only if the target accepts it
    #[arg(long, value_name = "HOST", value_parser = net_check::parse_host)]
    pub check: Option<String>,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<NetworkRecord>,
}

/// `heph inspect network --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct NetworkRecord {
    /// The target's address; null without one.
    target: Option<Addr>,
    /// The address of the target's runner; null if it has none.
    runner: Option<Addr>,
    /// What heph gives to a run in `runner`, or on this machine without one. The
    /// driver of `target` decides what its commands get of it, and through which
    /// variables.
    state: NetworkState,
    /// Why such a run gets nothing, for `runner_unanswered`,
    /// `plugin_cannot_receive` and `discovery_failed`; null for the others.
    reason: Option<String>,
    /// The CAs that are not among the system's public ones.
    added: Vec<AddedCaView>,
    /// The operating system's places where heph looked for added CAs.
    looked_in: Vec<String>,
    /// The proxy variables of heph's own environment.
    proxies: Vec<ProxyView>,
    /// The file with the public and the added CAs; null if such a run gets none.
    bundle: Option<String>,
    /// What came of `--check`; null without it.
    check: Option<CheckView>,
}

/// One connection to a server, made as the target would make it.
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct CheckView {
    /// The host, with its port if that is not 443.
    host: String,
    connected_from: CheckedFrom,
    result: CheckResult,
    /// Why `result` is not `verified`; null after a success.
    reason: Option<String>,
    /// What the user can do about it, for the text.
    #[serde(skip)]
    next: Option<String>,
    /// The file with the CAs that the target accepts; null if it has none.
    ca_file: Option<String>,
    /// The scheme, host and port of the proxy that the check went through; null
    /// without one.
    proxy: Option<String>,
    /// The variables of the target that the check did not have, sorted, because their
    /// values need a build or a sign-in.
    not_tested: Vec<String>,
    /// The certificates that the server sent, its own first.
    presented: Vec<PresentedView>,
    /// The CA that signed them, if it is in `ca_file`. Without a `ca_file`, if it is
    /// public or in the system's list. Null if there is none, or if heph cannot
    /// verify that it signed them.
    signed_by: Option<SignedByView>,
    /// `ca_file` has `signed_by`, but not the root CA above it. Some programs then
    /// refuse the certificate.
    lacks_root: bool,
    /// Without a `ca_file`: whether the system trusts the certificate. Null with
    /// one, without a certificate, from heph itself, or if heph cannot tell.
    system_trusts: Option<bool>,
}

/// Where a check connected from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum CheckedFrom {
    /// As a target without a runner does.
    ThisMachine,
    /// The target's runner.
    Runner,
    /// heph itself: the driver of the target starts no command to connect.
    Heph,
}

/// One entry of [`CheckView::presented`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct PresentedView {
    /// Null if heph cannot read a name from the certificate.
    name: Option<String>,
    /// The name of the CA that signed it. Null like `name`.
    issuer: Option<String>,
    sha256: String,
}

/// The CA of [`CheckView::signed_by`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct SignedByView {
    /// Null if heph cannot read a name from the certificate.
    name: Option<String>,
    sha256: String,
    /// Whether it is a public CA, which programs with a list of their own have too.
    public: bool,
    /// The same as in [`NetworkRecord::added`]; empty if it is not there.
    from: Vec<CaSourceView>,
}

/// What a run gets of the CAs added to this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum NetworkState {
    /// heph gives it [`NetworkRecord::bundle`].
    Given,
    NothingToAdd,
    Off,
    RunnerUnanswered,
    /// The commands in the target's runner run on another machine.
    OtherMachine,
    /// The plugin of the target's driver cannot receive the file.
    PluginCannotReceive,
    DiscoveryFailed,
}

/// A check, and how it connected.
#[derive(Debug)]
struct Checked {
    report: Report,
    from: CheckedFrom,
    /// See [`CheckView::not_tested`].
    not_tested: Vec<String>,
}

/// One entry of [`NetworkRecord::added`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct AddedCaView {
    /// Null if heph cannot read a name from the certificate.
    name: Option<String>,
    /// Of the certificate in DER form, in hex.
    sha256: String,
    from: Vec<CaSourceView>,
}

/// Where a CA comes from.
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct CaSourceView {
    kind: CaSourceKind,
    /// For `system`: one of [`NetworkRecord::looked_in`].
    place: Option<String>,
    /// For `variable` and `runner_variable`: the variable that names the file.
    variable: Option<String>,
    /// For `variable` and `runner_variable`: the file.
    path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum CaSourceKind {
    /// The operating system.
    System,
    /// A variable of heph's own environment.
    Variable,
    /// A variable of the target's runner.
    RunnerVariable,
    /// The target's runner, which gave the certificate itself and names no file.
    Runner,
    /// The runner that heph itself runs in.
    OuterRunner,
}

/// One entry of [`NetworkRecord::proxies`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ProxyView {
    variable: String,
    /// Its scheme, host and port; null if heph cannot read the value.
    url: Option<String>,
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    match &args.addr {
        Some(addr) => {
            let addr = parse_addr_arg(addr)?;
            bootstrap::block_on(of_target(addr, args.clone(), sink, session, global.clone()))?
        }
        None => bootstrap::block_on(of_machine(args, global))?,
    }
}

/// Loads no plugin, so that the report also works in a workspace whose plugins
/// need the network that the user wants to repair.
async fn of_machine(args: &Args, global: &GlobalOptions) -> anyhow::Result<()> {
    let engine = bootstrap::new_engine_without_plugins(global)?;
    let report = engine
        .network_report(None)
        .await
        .context("looking for the CAs added to this machine")?;
    let check = match &args.check {
        Some(host) => Some(check_from_host(&engine, host.clone(), &report.outcome).await?),
        None => None,
    };
    let record = record(None, report, engine.machine().own_env(), check);
    print(&args.out, &record, &output::never_cancelled)
}

/// Connect as a target without a runner, which gets the bundle and no proxy.
async fn check_from_host(
    engine: &Engine,
    host: String,
    gets: &NetworkOutcome,
) -> anyhow::Result<Checked> {
    // No process starts here, so only the variable that the check reads matters.
    let mut env = OwnEnv::new();
    if let NetworkOutcome::Bundle(bundle) = gets {
        env.insert(MAIN_CA_VAR.into(), bundle.into());
    }
    let lists = Lists::new(engine.machine().store());
    let report = tokio::task::spawn_blocking(move || net_check::check(&host, env, lists))
        .await
        .context("wait for the check")??;
    Ok(Checked {
        report,
        from: CheckedFrom::ThisMachine,
        not_tested: Vec::new(),
    })
}

/// How long a check may take where the target runs. The check itself ends within
/// [`net_check::LIMIT`]. The rest is for a runner that is slow to start a command.
const TARGET_LIMIT: Duration = Duration::from_secs(60);

/// Connect from where the target `addr` connects.
async fn check_from_target(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
    host: &str,
) -> anyhow::Result<Checked> {
    let heph = std::env::current_exe().context("find the program of heph")?;
    let heph = heph
        .to_str()
        .with_context(|| format!("the path {} is not UTF-8", heph.display()))?;
    let helper = [heph, net_check::SUBCOMMAND, host].map(str::to_string);
    let ask = NetworkAsk {
        host,
        helper: &helper,
        cwd: &std::env::current_dir().context("read the current directory")?,
        limit: Timeout::new(TARGET_LIMIT)?,
    };
    let checked = engine.check_network(rs, addr, ask).await?;
    let machine = engine.machine();
    let (env, store) = (machine.own_env().clone(), machine.store());
    let from_heph = {
        let host = host.to_string();
        move || net_check::check_from_heph(&host, env, store)
    };
    let host = host.to_string();
    tokio::task::spawn_blocking(move || read_checked(&host, checked, from_heph))
        .await
        .context("wait for the check")?
}

/// The check behind the engine's answer. `from_heph` connects from this process, if
/// the answer asks for it.
fn read_checked(
    host: &str,
    checked: NetworkChecked,
    from_heph: impl FnOnce() -> anyhow::Result<Report>,
) -> anyhow::Result<Checked> {
    let not_run = |why| Report::not_run(host, why);
    let mut not_tested = Vec::new();
    let report = match checked.came {
        NetworkCheck::FromHeph => from_heph()?,
        NetworkCheck::Ran { stdout, unset_env } => {
            not_tested = unset_env;
            match connects_another_way(&not_tested) {
                Some(why) => not_run(why)?,
                None => match net_check::read_report(&stdout) {
                    Ok(report) => report,
                    Err(e) => not_run(format!("{e:#}"))?,
                },
            }
        }
        NetworkCheck::Refused { reason, said } if said.trim().is_empty() => not_run(reason)?,
        NetworkCheck::Refused { reason, said } => {
            not_run(format!("{reason}\n{}", said.trim_end()))?
        }
    };
    let from = match checked.from {
        ConnectedFrom::ThisMachine => CheckedFrom::ThisMachine,
        ConnectedFrom::Runner(_) => CheckedFrom::Runner,
        ConnectedFrom::Heph => CheckedFrom::Heph,
    };
    Ok(Checked {
        report,
        from,
        not_tested,
    })
}

/// Why a target that also has the variables `unknown` connects in another way than
/// the check, or `None` if they change nothing.
fn connects_another_way(unknown: &[String]) -> Option<String> {
    let decides = |name: &&String| {
        let upper = name.to_ascii_uppercase();
        *name == "SSL_CERT_FILE" || upper == "NO_PROXY" || PROXY_VARS.contains(&&*upper)
    };
    let names: Vec<_> = unknown.iter().filter(decides).map(String::as_str).collect();
    (!names.is_empty()).then(|| {
        format!(
            "the target also gets {}, whose value needs a build or a sign-in, so the check \
             did not have it",
            names.join(", ")
        )
    })
}

async fn of_target(
    addr: Addr,
    args: Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let json = args.out.clone();
    run_engine_command_out(
        format!("Network {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    crate::tui::paused!(ctx, { json.null(&cancelled) })?;
                }
                return Err(missing);
            }
            let res = async {
                let report = engine.network_report(Some((&rs, &addr))).await?;
                let check = match &args.check {
                    Some(host) => Some(check_from_target(&engine, &rs, &addr, host).await?),
                    None => None,
                };
                anyhow::Ok((report, check))
            }
            .await;
            crate::commands::errors::finalize(&ctx, &rs, res, None, |(report, check)| {
                let own_env = engine.machine().own_env();
                let record = record(Some(addr.clone()), report, own_env, check);
                print(&json, &record, &cancelled)
            })
            .await
        },
    )
    .await
}

fn print(
    json: &output::JsonArgs<NetworkRecord>,
    record: &NetworkRecord,
    cancelled: output::Cancelled<'_>,
) -> anyhow::Result<()> {
    if json.enabled() {
        json.record(record, cancelled)?;
    } else {
        let text = text(record).context("writing the report")?;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(text.as_bytes())
            .context("printing the report")?;
    }
    match &record.check {
        Some(check) if !check.succeeded() => Err(CheckFailed.into()),
        _ => Ok(()),
    }
}

/// What the user can do after a check that did not succeed. `gets` is what heph
/// gives to the commands there.
fn next_step(check: &Report, from: CheckedFrom, gets: &NetworkOutcome) -> Option<String> {
    match check.result {
        CheckResult::NoBundle
            if check.system_trusts == Some(true)
                && matches!(gets, NetworkOutcome::Nothing(Nothing::ToAdd)) =>
        {
            Some(format!(
                "set {MODE_ENV}=on in the environment of heph. Targets then get the system's list \
                 of CAs."
            ))
        }
        // Another CA in the file would not help: heph accepts no such certificate.
        CheckResult::Untrusted | CheckResult::NoBundle
            if check.unknown_ca && check.presented.first().is_some_and(net_check::is_ca) =>
        {
            Some(
                "give the server a certificate that a CA signed and that is not itself a CA."
                    .to_string(),
            )
        }
        CheckResult::NoBundle
            if (check.unknown_ca || check.system_trusts == Some(true))
                && matches!(gets, NetworkOutcome::Nothing(Nothing::Off)) =>
        {
            Some(format!(
                "unset {MODE_ENV} in the environment of heph. Targets then get the CAs added to \
                 this machine."
            ))
        }
        CheckResult::Untrusted | CheckResult::NoBundle if check.unknown_ca => {
            let (_, issuer) = names(check.presented.last()?)?;
            let get = format!("get the CA {issuer:?} from your admin.");
            // The target can name a bundle of heph other than the one in the report. A
            // user must not edit any of them.
            let own = check.ca_file.as_deref();
            let own = own.filter(|f| !bundle::is_bundle_path(Path::new(f)));
            Some(match own {
                Some(file) => format!("{get} Add it to {file}, which SSL_CERT_FILE names."),
                // On macOS, the clients of heph do not read the variable.
                None if from == CheckedFrom::Heph => {
                    format!("{get} Add it to the system's trust store.")
                }
                None => format!(
                    "{get} Add it to the system's trust store, or set SSL_CERT_FILE to a file \
                     with it in the environment of heph."
                ),
            })
        }
        _ => None,
    }
}

fn check_view(checked: Checked, found: Option<&Found>, next: Option<String>) -> CheckView {
    let Checked {
        report,
        from: connected_from,
        not_tested,
    } = checked;
    let presented = report.presented.iter().map(|cert| {
        let (name, issuer) = names(cert).unzip();
        PresentedView {
            name,
            issuer,
            sha256: certs::hex(&certs::sha256(cert)),
        }
    });
    let presented = presented.collect();
    let signed_by = report.signed_by.map(|ca| {
        let sha = certs::sha256(&ca);
        let mut added = found.into_iter().flat_map(|f| &f.added);
        let added = added.find(|a| a.cert == ca);
        SignedByView {
            name: names(&ca).map(|(subject, _)| subject),
            sha256: certs::hex(&sha),
            public: report.signer_is_public,
            from: added.map_or_else(Vec::new, |a| a.from.iter().map(source_view).collect()),
        }
    });
    CheckView {
        host: report.host,
        connected_from,
        result: report.result,
        reason: report.detail,
        next,
        ca_file: report.ca_file,
        proxy: report.proxy,
        not_tested,
        presented,
        signed_by,
        lacks_root: report.lacks_root,
        system_trusts: report.system_trusts,
    }
}

impl CheckView {
    /// Whether the target would accept the certificate.
    fn succeeded(&self) -> bool {
        self.result == CheckResult::Verified
    }
}

fn record(
    target: Option<Addr>,
    report: NetworkReport,
    own_env: &OwnEnv,
    check: Option<Checked>,
) -> NetworkRecord {
    let proxies = proxies(own_env);
    let check = check.map(|c| {
        let next = next_step(&c.report, c.from, &report.outcome);
        check_view(c, report.found.as_ref(), next)
    });
    let NetworkReport {
        found,
        runner,
        outcome,
    } = report;
    let (state, reason, bundle) = match outcome {
        NetworkOutcome::Bundle(bundle) => (NetworkState::Given, None, Some(bundle)),
        NetworkOutcome::Nothing(Nothing::ToAdd) => (NetworkState::NothingToAdd, None, None),
        NetworkOutcome::Nothing(Nothing::Off) => (NetworkState::Off, None, None),
        NetworkOutcome::Nothing(Nothing::Unset) => {
            let why = "heph has no settings for the CAs of this machine".to_string();
            (NetworkState::DiscoveryFailed, Some(why), None)
        }
        NetworkOutcome::Nothing(Nothing::Failed(why)) => {
            (NetworkState::DiscoveryFailed, Some(why.to_string()), None)
        }
        NetworkOutcome::RunnerUnanswered(why) => {
            (NetworkState::RunnerUnanswered, Some(why.to_string()), None)
        }
        NetworkOutcome::OtherMachine => (NetworkState::OtherMachine, None, None),
        NetworkOutcome::PluginCannotReceive => {
            let why = "the plugin was built before heph could give a run its CAs, or its host \
                       cannot pass on the file. Update the plugin."
                .to_string();
            (NetworkState::PluginCannotReceive, Some(why), None)
        }
    };
    let (added, looked_in) = found.map_or_else(Default::default, |f| (f.added, f.looked_in));
    NetworkRecord {
        target,
        runner,
        state,
        reason,
        added: added.iter().map(added_view).collect(),
        looked_in,
        proxies,
        bundle: bundle.map(|b| b.display().to_string()),
        check,
    }
}

fn added_view(ca: &AddedCa) -> AddedCaView {
    AddedCaView {
        name: names(&ca.cert).map(|(subject, _)| subject),
        sha256: ca.sha256(),
        from: ca.from.iter().map(source_view).collect(),
    }
}

fn source_view(from: &CaSource) -> CaSourceView {
    let (kind, place, file) = match from {
        CaSource::Store(place) => (CaSourceKind::System, Some(place.clone()), None),
        CaSource::File { variable, path } => (CaSourceKind::Variable, None, Some((variable, path))),
        CaSource::RunnerFile { variable, path } => {
            (CaSourceKind::RunnerVariable, None, Some((variable, path)))
        }
        CaSource::Runner => (CaSourceKind::Runner, None, None),
        CaSource::OuterRunner => (CaSourceKind::OuterRunner, None, None),
    };
    CaSourceView {
        kind,
        place,
        variable: file.map(|(variable, _)| variable.clone()),
        path: file.map(|(_, path)| path.display().to_string()),
    }
}

fn proxies(own_env: &OwnEnv) -> Vec<ProxyView> {
    let names = PROXY_VARS
        .iter()
        .flat_map(|name| [(*name).to_string(), name.to_ascii_lowercase()]);
    names
        .filter_map(|variable| {
            let value = own_env.get(OsStr::new(&variable))?;
            (!value.is_empty()).then(|| ProxyView {
                variable,
                url: value.to_str().and_then(without_secrets),
            })
        })
        .collect()
}

/// The scheme, host and port of a proxy, or `None` if any part of a password
/// could be among them.
fn without_secrets(proxy: &str) -> Option<String> {
    let url = net_check::proxy_url(proxy)?;
    let host = url.host_str()?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{host}{port}", url.scheme()))
}

/// The report for a person.
fn text(record: &NetworkRecord) -> Result<String, std::fmt::Error> {
    let NetworkRecord {
        target,
        runner,
        state,
        reason,
        added,
        looked_in,
        proxies,
        bundle,
        check,
    } = record;
    let mut out = String::new();
    if let Some(target) = target {
        writeln!(out, "Target: {target}")?;
        match runner {
            Some(runner) => writeln!(out, "Runner: {runner}\n")?,
            None => writeln!(out, "Runner: none\n")?,
        }
    }
    // Not "the target": its driver can start no command, or ignore the file.
    let who = match (target, runner) {
        (Some(_), Some(_)) => "Runs in this runner",
        (Some(_), None) => "Runs on this machine",
        (None, _) => "Targets",
    };

    match state {
        NetworkState::Off => {
            writeln!(
                out,
                "{who} get no added CAs, because {MODE_ENV} is `off`. heph did not look for any."
            )?;
        }
        NetworkState::DiscoveryFailed => {
            writeln!(
                out,
                "{who} get no added CAs, because heph could not prepare them:"
            )?;
        }
        _ if added.is_empty() => {
            writeln!(
                out,
                "heph found no CAs added to this machine. It looked in:"
            )?;
            for place in looked_in {
                writeln!(out, "  {place}")?;
            }
            writeln!(
                out,
                "  the file that {MAIN_CA_VAR} names in the environment of heph"
            )?;
        }
        _ => {
            writeln!(out, "CAs added to this machine:")?;
            for ca in added {
                write_ca(&mut out, ca)?;
            }
        }
    }
    match state {
        NetworkState::NothingToAdd => writeln!(
            out,
            "\n{who} get no CA settings from heph. If this network needs a CA that is in the\n\
             system's own list, set {MODE_ENV}=on in the environment of heph."
        )?,
        NetworkState::RunnerUnanswered => {
            writeln!(out, "\n{who} get none of them, because of the runner:")?;
        }
        NetworkState::OtherMachine => writeln!(
            out,
            "\n{who} get none of them, because the runner runs them on another machine.\n\
             heph cannot read the CAs of that machine yet."
        )?,
        // Other targets in the same place can have a driver that receives the file.
        NetworkState::PluginCannotReceive => writeln!(
            out,
            "\nThe target gets no CAs from heph, because of the plugin of its driver:"
        )?,
        NetworkState::Given | NetworkState::Off | NetworkState::DiscoveryFailed => {}
    }
    if let Some(reason) = reason {
        for line in reason.lines() {
            writeln!(out, "  {line}")?;
        }
    }
    if let Some(bundle) = bundle {
        writeln!(
            out,
            "\n{who} get one file with the public and the added CAs:\n  {bundle}"
        )?;
        writeln!(
            out,
            "The driver of a target decides how its commands find the file."
        )?;
        if check.is_none() {
            writeln!(
                out,
                "To see whether {} accepts a server, add --check <host>.",
                if target.is_some() {
                    "the target"
                } else {
                    "a target"
                }
            )?;
        }
    }

    if !proxies.is_empty() {
        writeln!(out, "\nProxy variables in the environment of heph:")?;
    }
    for proxy in proxies {
        let url = proxy
            .url
            .as_deref()
            .unwrap_or("heph cannot read this value");
        writeln!(out, "  {}: {url}", proxy.variable)?;
    }
    let from_heph = check
        .as_ref()
        .is_some_and(|c| c.connected_from == CheckedFrom::Heph);
    let not_passed = !proxies.is_empty() && !from_heph;
    if not_passed {
        writeln!(out, "heph does not pass them to targets.")?;
    }

    if let Some(check) = check {
        let from = match (check.connected_from, runner) {
            (CheckedFrom::Heph, _) => "heph itself".to_string(),
            (CheckedFrom::Runner, Some(runner)) => format!("the runner {runner}"),
            (CheckedFrom::Runner | CheckedFrom::ThisMachine, _) => "this machine".to_string(),
        };
        writeln!(out, "\nCheck of {} from {from}:", check.host)?;
        let who = match target {
            _ if from_heph => "heph",
            Some(target) if runner.as_ref() == Some(target) => "A target in this runner",
            Some(_) => "The target",
            None => "Targets",
        };
        write_check(&mut out, check, who, not_passed)?;
    }
    // Some of it comes from a runner's output and from a server's certificates.
    Ok(escape_control(&out).into_owned())
}

/// `who` is what the check is for. `not_passed` is whether heph has a proxy that
/// targets do not get.
fn write_check(
    out: &mut String,
    check: &CheckView,
    who: &str,
    not_passed: bool,
) -> std::fmt::Result {
    let connected = check.result != CheckResult::NotRun;
    let from_heph = check.connected_from == CheckedFrom::Heph;
    if from_heph {
        writeln!(
            out,
            "  because the driver of the target starts no command to connect"
        )?;
    }
    match &check.proxy {
        Some(proxy) => writeln!(out, "  through the proxy {proxy}")?,
        None if not_passed && connected => writeln!(
            out,
            "  without a proxy: heph does not pass its own proxy to targets"
        )?,
        None if connected => writeln!(out, "  without a proxy")?,
        None => {}
    }
    if let Some(file) = check.ca_file.as_ref().filter(|_| connected) {
        writeln!(out, "  with the CA file {file}")?;
    }
    if !check.not_tested.is_empty() {
        writeln!(
            out,
            "  not tested, because the value needs a build or a sign-in: {}",
            check.not_tested.join(", ")
        )?;
    }

    if !check.presented.is_empty() {
        writeln!(out, "\nThe server sent:")?;
        for cert in &check.presented {
            let name = cert.name.as_deref().unwrap_or(NO_NAME);
            let issuer = cert.issuer.as_deref().unwrap_or(NO_NAME);
            writeln!(out, "  {name}\n    sha256 {}", cert.sha256)?;
            writeln!(out, "    signed by {issuer}")?;
        }
        match &check.signed_by {
            Some(ca) => {
                let list = match check.ca_file {
                    Some(_) => "the CA file",
                    None if ca.public => "the list of public CAs",
                    None => "the system's list of CAs",
                };
                writeln!(out, "\nThe CA that signed them is in {list}:")?;
                write_signer(out, ca)?;
            }
            // heph could not read the list.
            None if !connected => {}
            None if check.ca_file.is_some() => {
                writeln!(out, "\nThe CA that signed them is not in the CA file.")?;
            }
            // `SSL_CERT_DIR` can replace the system's list, and the result says more.
            None if from_heph => {}
            None => writeln!(
                out,
                "\nThe CA that signed them is not public, and not in the system's list of CAs."
            )?,
        }
    }

    let (s, not) = match who {
        "Targets" => ("", "do not"),
        _ => ("s", "does not"),
    };
    let host = &check.host;
    write!(out, "\nResult: ")?;
    match check.result {
        CheckResult::Verified => {
            writeln!(out, "{who} accept{s} the certificate of {host}.")?;
            if check.ca_file.is_none() && !from_heph {
                writeln!(
                    out,
                    "  {who} get{s} no CA file, so each tool uses its own list of CAs. The CA is\n  \
                     public, so such a list has it too."
                )?;
            }
            if check.lacks_root {
                writeln!(
                    out,
                    "  The CA file has the CA that signed it, but not the root CA above that one.\n  \
                     Some programs accept the certificate only if the file has the root too."
                )?;
            }
        }
        CheckResult::NotRun => {
            writeln!(
                out,
                "heph could not check {host} in the way that the target connects:"
            )?;
        }
        CheckResult::Untrusted => {
            writeln!(out, "{who} {not} accept the certificate of {host}:")?;
        }
        CheckResult::Unreachable => {
            writeln!(out, "The check got no TLS connection to {host}:")?;
        }
        CheckResult::ProxyRefused => {
            writeln!(out, "The proxy did not open a connection to {host}:")?;
        }
        CheckResult::NoBundle => {
            let trusts = match check.system_trusts {
                Some(true) => "This system trusts",
                Some(false) => "This system does not trust",
                None => "heph does not know whether this system trusts",
            };
            writeln!(
                out,
                "{who} get{s} no CA file, so each tool uses its own list of CAs.\n\
                 {trusts} the certificate of {host}, but a tool can decide otherwise:"
            )?;
        }
    }
    for line in check.reason.iter().flat_map(|r| r.lines()) {
        writeln!(out, "  {line}")?;
    }
    if let Some(next) = &check.next {
        writeln!(out, "\nNext: {next}")?;
    }
    Ok(())
}

fn write_signer(out: &mut String, ca: &SignedByView) -> std::fmt::Result {
    let name = ca.name.as_deref().unwrap_or(NO_NAME);
    writeln!(out, "  {name}\n    sha256 {}", ca.sha256)?;
    if ca.public {
        writeln!(out, "    a public CA")?;
    } else if ca.from.is_empty() {
        writeln!(
            out,
            "    not a public CA, and heph does not know where it comes from"
        )?;
    }
    write_sources(out, &ca.from)
}

/// Stands for the name of a certificate that heph cannot read.
const NO_NAME: &str = "(no readable name)";

fn write_ca(out: &mut String, ca: &AddedCaView) -> std::fmt::Result {
    let name = ca.name.as_deref().unwrap_or(NO_NAME);
    writeln!(out, "  {name}\n    sha256 {}", ca.sha256)?;
    write_sources(out, &ca.from)
}

fn write_sources(out: &mut String, from: &[CaSourceView]) -> std::fmt::Result {
    for from in from {
        let place = from.place.as_deref().unwrap_or_default();
        let variable = from.variable.as_deref().unwrap_or_default();
        let path = from.path.as_deref().unwrap_or_default();
        match from.kind {
            CaSourceKind::System => writeln!(out, "    from {place}")?,
            CaSourceKind::Variable => writeln!(
                out,
                "    from {path}, which {variable} names in the environment of heph"
            )?,
            CaSourceKind::RunnerVariable => writeln!(
                out,
                "    from {path}, which {variable} names in the environment of the runner"
            )?,
            CaSourceKind::Runner => writeln!(out, "    from the environment of the runner")?,
            CaSourceKind::OuterRunner => {
                writeln!(out, "    from the runner that heph itself runs in")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_is_shown_without_its_user_and_password() {
        for (value, shown) in [
            ("http://proxy.corp:3128", "http://proxy.corp:3128"),
            ("http://proxy.corp:3128/", "http://proxy.corp:3128"),
            ("proxy.corp:3128", "http://proxy.corp:3128"),
            ("me:s3cret@proxy.corp:3128", "http://proxy.corp:3128"),
            ("http://me:s3cret@proxy.corp:3128", "http://proxy.corp:3128"),
            ("http://me:s3c@ret@proxy.corp", "http://proxy.corp"),
            ("https://s3cret@[::1]:8443", "https://[::1]:8443"),
            (
                "socks5h://me:s3cret@proxy.corp:1080",
                "socks5h://proxy.corp:1080",
            ),
            (
                "http://proxy.corp:3128/s3cret?s3cret#s3cret",
                "http://proxy.corp:3128",
            ),
        ] {
            assert_eq!(without_secrets(value).as_deref(), Some(shown), "{value}");
        }
    }

    /// Without this, a password with a character that is not escaped shows in part
    /// as the host or the scheme.
    #[test]
    fn a_proxy_that_could_show_a_part_of_its_password_is_not_shown() {
        for value in [
            "",
            "http://",
            "http://me:s3cret",
            "http://me:12/s3cret@proxy.corp:3128",
            "http://pass/word@proxy.corp:3128",
            "http://pass?word@proxy.corp:3128",
            "http://pass#word@proxy.corp:3128",
            "http://pass\\word@proxy.corp:3128",
            "socks5://pass/word@proxy.corp:1080",
            "socks5://me%3Apassword%40proxy.corp",
            "me:pass://word@proxy.corp:3128",
            "password://proxy.corp:3128",
            "http:pass://word@proxy.corp",
            "http://proxy corp:3128",
        ] {
            assert_eq!(without_secrets(value), None, "{value}");
        }
    }

    #[test]
    fn both_cases_of_a_proxy_variable_are_listed_and_an_empty_one_is_not() {
        let env: OwnEnv = [
            ("https_proxy", "http://a:1"),
            ("HTTPS_PROXY", "::"),
            ("ALL_PROXY", ""),
        ]
        .map(|(k, v)| (k.into(), v.into()))
        .into();
        let got = proxies(&env);
        let got: Vec<_> = got
            .iter()
            .map(|p| (&*p.variable, p.url.as_deref()))
            .collect();
        assert_eq!(
            got,
            [("HTTPS_PROXY", None), ("https_proxy", Some("http://a:1"))]
        );
    }

    #[test]
    fn a_ca_that_the_runner_answers_with_has_the_runner_as_its_source() {
        let from = source_view(&CaSource::Runner);
        let json = serde_json::to_value(&from).expect("json");
        let want = serde_json::json!({
            "kind": "runner", "place": null, "variable": null, "path": null
        });
        assert_eq!(json, want);
        let mut text = String::new();
        write_sources(&mut text, &[from]).expect("text");
        assert_eq!(text, "    from the environment of the runner\n");
    }

    fn report(outcome: NetworkOutcome) -> NetworkReport {
        NetworkReport {
            found: None,
            runner: None,
            outcome,
        }
    }

    #[test]
    fn a_runner_that_does_not_say_its_network_is_the_reason_that_a_target_gets_nothing() {
        let target = crate::htaddr::parse_addr("//p:t").expect("addr");
        for (why, reason) in [
            ("it does not say", "it does not say"),
            ("no\nanswer", "no\n  answer"),
        ] {
            let report = report(NetworkOutcome::RunnerUnanswered(why.into()));
            let record = record(Some(target.clone()), report, &OwnEnv::new(), None);
            assert_eq!(record.state, NetworkState::RunnerUnanswered);
            let text = text(&record).expect("text");
            let end = format!("get none of them, because of the runner:\n  {reason}\n");
            assert!(text.ends_with(&end), "{text}");
        }
    }

    #[test]
    fn a_runner_on_another_machine_is_why_a_target_gets_nothing() {
        let target = crate::htaddr::parse_addr("//p:t").expect("addr");
        let report = report(NetworkOutcome::OtherMachine);
        let record = record(Some(target), report, &OwnEnv::new(), None);
        assert_eq!(record.state, NetworkState::OtherMachine);
        assert_eq!((&record.reason, &record.bundle), (&None, &None));
        let text = text(&record).expect("text");
        let end = "get none of them, because the runner runs them on another machine.\n\
                   heph cannot read the CAs of that machine yet.\n";
        assert!(text.ends_with(end), "{text}");
    }

    /// Without the reason, the user looks for the fault in the machine's CAs.
    #[test]
    fn a_plugin_that_cannot_receive_the_file_is_the_reason_that_a_target_gets_nothing() {
        let target = crate::htaddr::parse_addr("//p:t").expect("addr");
        let report = report(NetworkOutcome::PluginCannotReceive);
        let record = record(Some(target), report, &OwnEnv::new(), None);
        let json = serde_json::to_value(&record).expect("json");
        assert_eq!(json["state"], "plugin_cannot_receive");
        assert_eq!(json["bundle"], serde_json::Value::Null);
        let reason = json["reason"].as_str().expect("a reason");
        assert!(reason.ends_with("Update the plugin."), "{reason}");
        let text = text(&record).expect("text");
        let end = format!(
            "\nThe target gets no CAs from heph, because of the plugin of its driver:\n  {reason}\n"
        );
        assert!(text.ends_with(&end), "{text}");
    }

    /// The driver of the target can ignore the file, so the report does not promise it
    /// to the target.
    #[test]
    fn the_report_speaks_of_runs_and_not_of_the_target() {
        let addr = |a| crate::htaddr::parse_addr(a).expect("addr");
        for (runner, who) in [
            (None, "Runs on this machine"),
            (Some(addr("//p:r")), "Runs in this runner"),
        ] {
            let report = NetworkReport {
                runner,
                ..report(NetworkOutcome::Bundle("/b.pem".into()))
            };
            let record = record(Some(addr("//p:t")), report, &OwnEnv::new(), None);
            let text = text(&record).expect("text");
            let gets = format!("\n{who} get one file with the public and the added CAs:\n");
            assert!(text.contains(&gets), "{text}");
            assert!(!text.contains("The target gets"), "{text}");
        }
    }

    /// A check from this machine that had every variable.
    fn from_here(report: Report) -> Checked {
        Checked {
            report,
            from: CheckedFrom::ThisMachine,
            not_tested: Vec::new(),
        }
    }

    /// What the command reads for the engine's answer `came`.
    fn read(host: &str, came: NetworkCheck) -> Checked {
        let from = ConnectedFrom::ThisMachine;
        let from_heph = || anyhow::bail!("heph connects only if the engine says so");
        read_checked(host, NetworkChecked { from, came }, from_heph).expect("a report")
    }

    /// What [`net_check::main`] prints after a verified check.
    fn verified() -> String {
        let corp = tls_testkit::Interceptor::start().expect("start");
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, corp.ca_pem()).expect("write");
        let env: OwnEnv = [("SSL_CERT_FILE".into(), file.into())].into();
        let lists = Lists::new(Arc::new(hexecrunner::machine::store::SystemStore));
        let report = net_check::check(&corp.addr().to_string(), env, lists).expect("a report");
        assert_eq!(report.result, CheckResult::Verified, "{report:?}");
        net_check::line(&report).expect("a line")
    }

    /// Without this, a check passes with a CA file or a proxy that the target does
    /// not use.
    #[test]
    fn a_variable_that_the_check_did_not_have_is_no_success_if_it_changes_the_connection() {
        let stdout = verified();
        for (name, changes) in [
            ("SSL_CERT_FILE", true),
            ("HTTPS_PROXY", true),
            ("https_proxy", true),
            ("ALL_PROXY", true),
            ("no_proxy", true),
            ("ssl_cert_file", false),
            ("MY_HTTPS_PROXY", false),
            ("MY_SESSION_TOKEN", false),
        ] {
            let unset_env = vec![name.to_string(), "TOKEN".to_string()];
            let stdout = stdout.clone();
            let checked = read("a.corp", NetworkCheck::Ran { stdout, unset_env });
            let nothing = report(NetworkOutcome::Nothing(Nothing::ToAdd));
            let record = record(None, nothing, &OwnEnv::new(), Some(checked));
            let text = text(&record).expect("text");
            let named =
                format!("not tested, because the value needs a build or a sign-in: {name}, TOKEN");
            assert!(text.contains(&named), "{text}");
            let check = record.check.expect("a check");
            assert_eq!(check.not_tested, [name, "TOKEN"]);
            assert_eq!(check.succeeded(), !changes, "{name}");
            assert_eq!(check.result == CheckResult::NotRun, changes, "{name}");
            assert_eq!(check.reason.is_some(), changes, "{name}");
            if let Some(reason) = check.reason {
                assert!(reason.contains(&format!("gets {name},")), "{reason}");
            }
        }
    }

    #[test]
    fn a_check_that_did_not_run_where_the_target_runs_is_not_run() {
        let target = crate::htaddr::parse_addr("//p:t").expect("addr");
        let refused = |reason: &str, said: &str| NetworkCheck::Refused {
            reason: reason.to_string(),
            said: said.to_string(),
        };
        let ran = NetworkCheck::Ran {
            stdout: "welcome".to_string(),
            unset_env: Vec::new(),
        };
        for (came, reason) in [
            (refused("the runner is silent", ""), "the runner is silent"),
            (
                refused("exit 127", "no such file\n"),
                "exit 127\n  no such file",
            ),
            (
                refused("exit 1", "\x1b[2Jthe screen is empty"),
                "exit 1\n  \\x1b[2Jthe screen is empty",
            ),
            (ran, "the check printed no report"),
        ] {
            let check = read("a.corp:443", came);
            let report = report(NetworkOutcome::RunnerUnanswered("no answer".into()));
            let record = record(Some(target.clone()), report, &OwnEnv::new(), Some(check));
            let check = record.check.as_ref().expect("a check");
            assert_eq!(check.host, "a.corp");
            assert_eq!(check.result, CheckResult::NotRun);
            assert!(!check.succeeded());
            let text = text(&record).expect("text");
            let end = format!(
                "Result: heph could not check a.corp in the way that the target connects:\n  {reason}\n"
            );
            assert!(text.ends_with(&end), "{text}");
        }
    }

    /// Connects to `server` with `env`, where the CAs in `public` are public and the
    /// system has them too, and gives the text of the report. heph has a proxy.
    fn text_of_check(server: &str, env: OwnEnv, public: &str) -> String {
        let nothing = NetworkOutcome::Nothing(Nothing::ToAdd);
        text_of_check_with(server, env, [public, public, ""], nothing)
    }

    /// The same, with the public CAs, those of the system and those that it refuses
    /// apart. heph gives `gets` to targets.
    fn text_of_check_with(
        server: &str,
        env: OwnEnv,
        [public, system, denied]: [&str; 3],
        gets: NetworkOutcome,
    ) -> String {
        let lists = lists(public, system, denied);
        let check = from_here(net_check::check(server, env, lists).expect("a report"));
        text_with_proxy(None, gets, check)
    }

    fn text_with_proxy(target: Option<Addr>, gets: NetworkOutcome, check: Checked) -> String {
        let own_env = [("https_proxy".into(), "http://me:s3cret@p:1".into())].into();
        text(&record(target, report(gets), &own_env, Some(check))).expect("text")
    }

    /// The public CAs, those of the system and those that it refuses.
    fn lists(public: &str, system: &str, denied: &str) -> Lists {
        struct Store(hexecrunner::machine::store::OsCas);
        impl hexecrunner::machine::store::OsStore for Store {
            fn read(&self) -> anyhow::Result<hexecrunner::machine::store::OsCas> {
                Ok(self.0.clone())
            }
        }
        let cas = |pem: &str| match pem {
            "" => certs::CertSet::default(),
            pem => certs::parse(pem.as_bytes())
                .expect("a CA")
                .into_iter()
                .collect(),
        };
        Lists {
            public: cas(public),
            system: Arc::new(Store(hexecrunner::machine::store::OsCas {
                public: cas(system),
                denied: cas(denied),
                ..Default::default()
            })),
            own: None,
        }
    }

    /// heph's own clients give `verdict`, whatever the lists say.
    #[derive(Debug)]
    struct Clients(Result<(), rustls::Error>);

    impl rustls::client::danger::ServerCertVerifier for Clients {
        fn verify_server_cert(
            &self,
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            let verified = rustls::client::danger::ServerCertVerified::assertion();
            self.0.clone().map(|()| verified)
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("not for signatures".to_string()))
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("not for signatures".to_string()))
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            Vec::new()
        }
    }

    /// Only the verifier of heph's clients decides. Without this, the check disagrees
    /// with a download of heph.
    #[test]
    fn a_check_from_heph_itself_says_what_its_own_clients_do() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let issuer = format!("heph test interceptor {}", server.addr().port());
        let target = crate::htaddr::parse_addr("//p:t").expect("addr");
        let unknown = || Err(rustls::CertificateError::UnknownIssuer.into());
        let check = |verdict, system: &str| {
            let lists = Lists {
                own: Some(Arc::new(Clients(verdict))),
                ..lists("", system, "")
            };
            let checked = NetworkChecked {
                from: ConnectedFrom::Heph,
                came: NetworkCheck::FromHeph,
            };
            let connect = || net_check::check(&host, OwnEnv::new(), lists);
            let checked = read_checked(&host, checked, connect).expect("a report");
            assert_eq!(checked.report.system_trusts, None);
            let gets = NetworkOutcome::Nothing(Nothing::ToAdd);
            let text = text_with_proxy(Some(target.clone()), gets, checked);
            let head = format!(
                "\nCheck of {host} from heph itself:\n  because the driver of the target starts no \
                 command to connect\n  without a proxy\n"
            );
            let (search, of_check) = text.split_once(&head).expect("the head of the check");
            for not in ["heph does not pass", "s3cret"] {
                assert!(!text.contains(not), "{not}: {text}");
            }
            // The search reads the variable on every system. The clients do not.
            assert!(search.contains("SSL_CERT_FILE"), "{text}");
            assert!(!of_check.contains("SSL_CERT_FILE"), "{text}");
            text
        };

        let other = tls_testkit::Interceptor::start().expect("start");
        let text = check(Ok(()), other.ca_pem());
        let end = format!("\nResult: heph accepts the certificate of {host}.\n");
        assert!(text.ends_with(&end), "{text}");

        let refuses = format!("\nResult: heph does not accept the certificate of {host}:\n");
        let text = check(unknown(), other.ca_pem());
        assert!(text.contains(&refuses), "{text}");
        let end = format!(
            "\nNext: get the CA {issuer:?} from your admin. Add it to the system's trust store.\n"
        );
        assert!(text.ends_with(&end), "{text}");

        let text = check(unknown(), server.ca_pem());
        let end = format!("{refuses}  invalid peer certificate: UnknownIssuer\n");
        assert!(text.ends_with(&end), "{text}");
    }

    /// On Linux the variable replaces the system's list for heph's clients. On macOS
    /// they do not read it.
    #[test]
    fn a_ca_file_of_heph_counts_only_where_its_clients_read_it() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, server.ca_pem()).expect("write");
        let env = [("SSL_CERT_FILE".into(), file.clone().into())].into();
        let system = lists("", server.ca_pem(), "").system;
        let report = net_check::check_from_heph(&server.addr().to_string(), env, system);
        let report = report.expect("a report");
        // The clients read the variable of this process, which does not name the file.
        assert_eq!(report.result, CheckResult::Untrusted, "{report:?}");
        let shown = cfg!(target_os = "linux").then(|| file.display().to_string());
        assert_eq!(report.ca_file, shown);
    }

    /// Without this, nobody learns that a target can get the CAs of the system.
    #[test]
    fn a_ca_that_only_the_system_trusts_ends_with_the_setting_that_gives_it_to_targets() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let check = |gets| {
            let cas = ["", server.ca_pem(), ""];
            text_of_check_with(&host, OwnEnv::new(), cas, gets)
        };

        let text = check(NetworkOutcome::Nothing(Nothing::ToAdd));
        assert!(
            text.contains(&format!(
                "This system trusts the certificate of {host}, but"
            )),
            "{text}"
        );
        let end = "\nNext: set HEPH_ADDED_CAS=on in the environment of heph. Targets then \
                   get the system's list of CAs.\n";
        assert!(text.ends_with(end), "{text}");
    }

    /// Without this, the report tells the user to add a CA to the trust store, which
    /// changes nothing while heph gives targets no CAs.
    #[test]
    fn a_check_with_the_settings_off_ends_with_how_to_turn_them_on() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let other = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        for system in [server.ca_pem(), other.ca_pem()] {
            let off = NetworkOutcome::Nothing(Nothing::Off);
            let text = text_of_check_with(&host, OwnEnv::new(), ["", system, ""], off);
            let end = "\nNext: unset HEPH_ADDED_CAS in the environment of heph. Targets then \
                       get the CAs added to this machine.\n";
            assert!(text.ends_with(end), "{text}");
        }
    }

    /// Without this, the report tells the user to add a certificate that the check
    /// then refuses too.
    #[test]
    fn a_server_certificate_that_is_a_ca_is_not_one_to_add() {
        let server = tls_testkit::Interceptor::start_with(tls_testkit::Certs {
            server_is_ca: true,
            ..Default::default()
        });
        let server = server.expect("start");
        let other = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, other.ca_pem()).expect("write");
        let with_file = [("SSL_CERT_FILE".into(), file.into())].into();
        for env in [OwnEnv::new(), with_file] {
            let text = text_of_check(&host, env, other.ca_pem());
            let end = "\nNext: give the server a certificate that a CA signed and that is not \
                       itself a CA.\n";
            assert!(text.ends_with(end), "{text}");
        }
    }

    /// Without this, the report says that a public CA is not public, and that the user
    /// must get it.
    #[test]
    fn a_public_ca_that_this_system_refuses_is_public_and_not_one_to_get() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let other = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let cas = [server.ca_pem(), other.ca_pem(), server.ca_pem()];
        let nothing = NetworkOutcome::Nothing(Nothing::ToAdd);
        let text = text_of_check_with(&host, OwnEnv::new(), cas, nothing);
        let name = format!("heph test interceptor {}", server.addr().port());
        let signer = format!("\nThe CA that signed them is in the list of public CAs:\n  {name}\n");
        assert!(text.contains(&signer), "{text}");
        let end = format!("\n  this system refuses the CA {name:?} that signed it\n");
        assert!(text.ends_with(&end), "{text}");
    }

    /// Without this, nobody learns why a program that wants the root refuses a
    /// certificate that the check accepts.
    #[test]
    fn a_ca_file_without_the_root_is_accepted_with_a_warning() {
        let server = tls_testkit::Interceptor::start_with(tls_testkit::Certs {
            below_root: true,
            ..Default::default()
        });
        let server = server.expect("start");
        let host = server.addr().to_string();
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, server.ca_pem()).expect("write");
        let env = [("SSL_CERT_FILE".into(), file.into())].into();
        let text = text_of_check(&host, env, "");
        let end = format!(
            "\nResult: Targets accept the certificate of {host}.\n  \
             The CA file has the CA that signed it, but not the root CA above that one.\n  \
             Some programs accept the certificate only if the file has the root too.\n"
        );
        assert!(text.ends_with(&end), "{text}");
    }

    /// A target can name a bundle of heph other than the one that the report shows.
    /// Without this, the report tells the user to edit that file, which heph writes.
    #[test]
    fn a_check_never_says_to_edit_a_bundle_of_heph() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let other = tls_testkit::Interceptor::start().expect("start");
        let dir = tempfile::tempdir().expect("tempdir");
        let machine = dir.path().join(bundle::MACHINE_DIR);
        std::fs::create_dir(&machine).expect("make the folder");
        let path = |digit: &str| machine.join(format!("{}.pem", digit.repeat(64)));
        let (shown, used) = (path("a"), path("b"));
        std::fs::write(&used, other.ca_pem()).expect("write");

        let env = [("SSL_CERT_FILE".into(), used.clone().into())].into();
        let gets = NetworkOutcome::Bundle(shown);
        let text = text_of_check_with(&server.addr().to_string(), env, ["", "", ""], gets);
        let with = format!("  with the CA file {}\n", used.display());
        assert!(text.contains(&with), "{text}");
        let end = format!(
            "\nNext: get the CA \"heph test interceptor {}\" from your admin. Add it to the \
             system's trust store, or set SSL_CERT_FILE to a file with it in the environment \
             of heph.\n",
            server.addr().port()
        );
        assert!(text.ends_with(&end), "{text}");
    }

    #[test]
    fn a_public_ca_is_accepted_without_a_ca_file() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let text = text_of_check(&host, OwnEnv::new(), server.ca_pem());
        let end = format!(
            "\nResult: Targets accept the certificate of {host}.\n  \
             Targets get no CA file, so each tool uses its own list of CAs. The CA is\n  \
             public, so such a list has it too.\n"
        );
        assert!(text.ends_with(&end), "{text}");
        assert_eq!(server.wait_trusted(1), 1);
    }

    #[test]
    fn a_check_that_does_not_know_the_ca_ends_with_what_to_do() {
        let server = tls_testkit::Interceptor::start().expect("start");
        let other = tls_testkit::Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let get = format!(
            "\nNext: get the CA \"heph test interceptor {}\" from your admin. Add it to ",
            server.addr().port()
        );
        let text = text_of_check(&host, OwnEnv::new(), other.ca_pem());
        let end = format!(
            "{get}the system's trust store, or set SSL_CERT_FILE to a file with it in the \
             environment of heph.\n"
        );
        assert!(text.ends_with(&end), "{text}");

        // The target names its own file, so the system's store changes nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("ca.pem");
        std::fs::write(&file, other.ca_pem()).expect("write");
        let env = |file: &std::path::Path| [("SSL_CERT_FILE".into(), file.into())].into();
        let text = text_of_check(&host, env(&file), "");
        let end = format!("{get}{}, which SSL_CERT_FILE names.\n", file.display());
        assert!(text.ends_with(&end), "{text}");

        // Nobody knows whether a file that heph cannot read, or that does not exist,
        // has the CA.
        for file in [dir.path(), &dir.path().join("none.pem")] {
            let text = text_of_check(&host, env(file), "");
            assert!(!text.contains("Next: "), "{text}");
        }

        drop(server);
        let text = text_of_check(&host, OwnEnv::new(), "");
        assert!(text.contains("\nResult: "), "{text}");
        assert!(!text.contains("Next: "), "{text}");
        assert!(!text.contains("s3cret"), "{text}");
    }

    #[test]
    fn a_failed_search_shows_its_error_and_not_that_there_is_nothing() {
        let failed = NetworkOutcome::Nothing(Nothing::Failed("the disk is full".into()));
        let record = record(None, report(failed), &OwnEnv::new(), None);
        assert_eq!(record.state, NetworkState::DiscoveryFailed);
        let text = text(&record).expect("text");
        assert!(text.contains("could not prepare them:\n  the disk is full\n"));
        assert!(!text.contains("found no CAs"), "{text}");
    }
}
