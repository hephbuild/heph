//! What no scenario records, and why it cannot be recorded. An entry that is
//! recorded fails the test. `convert` is the module of `plugin-abi`.

/// A place, what it lacks, and why.
type Missing = (&'static str, &'static str, &'static str);

const NO_DEMAND: &str = "`convert/def.rs` leaves it behind: the engine works it out from \
    `resources`";
const NO_PTY: &str = "`convert/def.rs` leaves it behind: nothing in heph reads a def's `pty`, and \
    a run is given its terminal by the entrypoint";
const NO_LINK: &str = "the protocol has no link and no `append`: nothing in heph sets or reads one";
const NO_SOURCE: &str = "left out on purpose (`convert/spec.rs`), so that no def can depend on \
    where its target is declared";
const SOURCE_LOSES: &str = "stays behind: `convert/spec.rs` sends the file and the span alone";
const NO_ENDPOINTS: &str = "left out on purpose, since heph has put the ports into the values by \
    then";
const NO_WINSIZE: &str = "the protocol has none: heph gives it to a `--shell` alone, and that of a \
    loaded driver's target runs in a driver within heph";
const NEVER_SENT: &str = "heph never gives a run this, and refuses to send it (`convert/run.rs`, \
    and plugin-runtime `run.rs`)";
const ABSOLUTE: &str = "refused by `convert/network_check.rs`: the path of a check is absolute";
const AS_NONE: &str = "a path that is empty is none, and crosses as none (`convert/run.rs`)";
const FOREGROUND: &str = "the plugin's `Foreground` is one of plugin-sdk's own (`next/attached.rs`), \
    with an `on_exit` always and never a handover or an offer of a terminal: heph acts on those";

const IN_PROCESS: &str = "refused by `convert/run/artifact.rs`: an object of one process";
const NO_CPIO: &str = "refused by `convert/run/artifact.rs`: nothing in heph makes a cpio archive";
const OF_THE_FILE: &str = "left behind by `convert/run/artifact.rs`: heph packs the file itself, \
    and reads the executable bit from its mode";

const META: &str = "heph's own check, attach `lib.rs` `TargetMeta::check`: an empty doc is none, \
    a line 0 and a program that is no address are refused";
const NO_SHELL: &str = "the protocol has no op for it: a loaded driver's shell is the fallback of \
    driver-support `driver_managed.rs`";
const NEW_WORD: &str = "for an origin that only the other side has a word for: nothing sends it \
    here, and `convert/credential/source.rs` and plugin-runtime `library/logins.rs` test it";
const KNOWN_KINDS: &str = "for an artifact whose producer did not say what it is: heph does, of \
    each that it sends";
const NO_NAMESPACE: &str = "`convert/backend.rs` leaves it behind: heph hands a backend the whole \
    environment, and reads nothing of it";
const SECONDS: &str = "the end of a session crosses as seconds, so it is there or it is not";
const TEMPLATED: &str = "the protocol has no such field: only a presenter within heph can be";

const OF_HEPH: &str = "where a material came from is heph's own to know once a source has said it, \
    and `Material` has no field for it";
const NO_MATERIAL_YET: &str = "refused by `convert/credential/present.rs`: heph asks `admit` \
    before it obtains a material";
const HEPH_SAYS: &str = "heph always has one, and refuses to ask without it";
const NO_HOME: &str = "a plugin is not told heph's home: `CreateConfig` has a directory of the \
    plugin's own";
const NO_ID_IN_A_ROUTE: &str = "a question about a route is of no request";
const OF_NO_REQUEST: &str = "heph asks about the environment of a runner once, for every request and \
    command: `convert/runner.rs` leaves the request and the terminal out";
const IDS: &str = "heph names a request, or has none to name";
const WHOLE_OUTPUT: &str = "a runner input stands for the runner's whole output, so heph refuses \
    the rest of an address before it asks: `prepare_exec` records that at the plugin";

const DIAGNOSTIC_LOSES: &str = "`convert/diag.rs` leaves it behind, since heph knows the target it \
    asked about";
const NO_FILE: &str = "core `diagnostic.rs`: `SourceLoc::check_file` refuses an empty file";
const NAMES_PLUGIN: &str = "heph puts there the name it loaded the plugin under, whatever was sent; \
    at the plugin there is none";
const AS_TEXT: &str = "heph's own diagnostic crosses to a plugin as text (`error.proto`), so that \
    heph does not show it as the plugin's";
const HEPH_COLLECTS: &str = "heph collects the fixes and the `failure_out` of a run that failed \
    from its def, so a plugin has no field to say either (`RunFailure`)";
const ERROR_LOSES: &str = "`Error` has no field for it, so it is in the frames' text, or nowhere";
const ONLY_FROM_RUNS: &str = "`Error` has no field for it, and those of `RunFailure` only a \
    plugin's run sends";
const ENDS_THE_CALL: &str = "never reaches the plugin: it ends the source's call at heph \
    (plugin-runtime `source.rs`)";

/// What an error at the plugin never holds, and the types that only those facts
/// have.
const NOT_AT_THE_PLUGIN: &[(&str, &[&str])] = &[
    (
        ONLY_FROM_RUNS,
        &[
            ".after_process full",
            ".artifacts full",
            ".failure_out_not_kept full",
            ".fixes_not_written full",
            ".hints full",
            ".write_back full",
            "Content*",
            "FixesNotWrittenWhy::*",
            "OutputArtifact.*",
            "Type::*",
        ],
    ),
    (
        ENDS_THE_CALL,
        &[".refusal full", "ChoiceUnavailable.*", "HostRefusal::*"],
    ),
    (
        AS_TEXT,
        &[
            "diagnostic.location full",
            "diagnostic.restates_source true",
            "diagnostic.snippet empty",
            "diagnostic.snippet full",
            "diagnostic.truncated true",
        ],
    ),
];

/// What a material that crosses the interface never holds, at any place.
const NOT_IN_A_MATERIAL: &[&str] = &[
    "Material.env_digest empty",
    "Material.env_digest full",
    "Material.expiry_note full",
    "ExpiryNote::*",
    "NoJwtExp::*",
];

/// [`FIELDS`], and one for each of [`NOT_AT_THE_PLUGIN`] and [`NOT_IN_A_MATERIAL`].
pub fn fields() -> Vec<Missing> {
    let at_the_plugin = NOT_AT_THE_PLUGIN.iter().flat_map(|(why, whats)| {
        let all = whats.iter();
        all.map(|what| ("an error at the plugin", *what, *why))
    });
    let of_heph = ["backend.*", "presenter.*"].into_iter().flat_map(|place| {
        let all = NOT_IN_A_MATERIAL.iter();
        all.map(move |what| (place, *what, OF_HEPH))
    });
    let fields = FIELDS.iter().copied();
    fields.chain(at_the_plugin).chain(of_heph).collect()
}

const FIELDS: &[Missing] = &[
    ("create", ".home full", NO_HOME),
    (
        "*driver.apply_transitive",
        "targetdef::TargetDef.demand full",
        NO_DEMAND,
    ),
    (
        "*driver.apply_transitive",
        "targetdef::TargetDef.pty true",
        NO_PTY,
    ),
    (
        "*driver.apply_transitive",
        "targetdef::InputMode::Link",
        NO_LINK,
    ),
    (
        "*driver.parse",
        "targetdef::TargetDef.demand full",
        NO_DEMAND,
    ),
    ("*driver.parse", "targetdef::TargetDef.pty true", NO_PTY),
    ("*driver.parse", "targetdef::InputMode::Link", NO_LINK),
    (
        "driver.network_check",
        "targetdef::TargetDef.demand full",
        NO_DEMAND,
    ),
    (
        "driver.network_check",
        "targetdef::TargetDef.pty true",
        NO_PTY,
    ),
    (
        "driver.network_check",
        "targetdef::InputMode::Link",
        NO_LINK,
    ),
    ("driver.network_check", ".ca_bundle empty", ABSOLUTE),
    ("driver.network_check", ".cwd empty", ABSOLUTE),
    ("driver.run", "targetdef::InputMode::Link", NO_LINK),
    ("*", "sandbox::Env.append true", NO_LINK),
    ("*", "sandbox::Env.append_prefix full", NO_LINK),
    ("*", "sandbox::Mode::Link", NO_LINK),
    ("driver.parse", "TargetSpec.source full", NO_SOURCE),
    ("driver.parse", "SpecSource.*", NO_SOURCE),
    ("driver.parse", "CallArgs::*", NO_SOURCE),
    (
        "heph provider.get",
        "SpecSource.evaluated full",
        SOURCE_LOSES,
    ),
    ("heph provider.get", "SpecSource.content full", SOURCE_LOSES),
    ("heph provider.get", "SpecSource.args full", SOURCE_LOSES),
    ("heph provider.get", "CallArgs::*", SOURCE_LOSES),
    ("heph provider.get", "MetaDecl.doc empty", META),
    ("heph provider.get", "AttachDecl.line empty", META),
    ("heph provider.get", "EndpointDecl.program empty", META),
    (
        "heph provider.list",
        "ListedFacts.driver empty",
        "there is none: model `listed.rs` `with_driver` makes it unknown",
    ),
    ("driver.run", ".winsize full", NO_WINSIZE),
    ("driver.run", ".endpoints full", NO_ENDPOINTS),
    ("driver.run", ".allotment empty", NEVER_SENT),
    ("driver.run", "CredentialMount.netrc empty", AS_NONE),
    ("driver.run", ".cwd empty", NEVER_SENT),
    ("driver.run", ".has_hashin false", NEVER_SENT),
    ("driver.run", ".has_request_id false", NEVER_SENT),
    ("driver.run", "DeferredValue::NeedsSandbox*", NEVER_SENT),
    ("driver.run", "Foreground.has_on_exit false", FOREGROUND),
    ("driver.run", "Foreground.has_handover true", FOREGROUND),
    ("driver.run", "Foreground.pty_offered true", FOREGROUND),
    ("heph driver.run", "Content::CpioPath", NO_CPIO),
    ("heph driver.run", "Content::View", IN_PROCESS),
    ("heph driver.run", "Content::InProcess", IN_PROCESS),
    ("heph driver.run", "ContentFile.x true", OF_THE_FILE),
    (
        "heph driver.run",
        "ContentFile.passthrough true",
        OF_THE_FILE,
    ),
    ("heph driver.run", "ContentPath.owned true", OF_THE_FILE),
    ("heph driver.declaration", ".supports_shell true", NO_SHELL),
    (
        "heph asked prepare_exec",
        "TargetAddr.filters full",
        WHOLE_OUTPUT,
    ),
    (
        "heph asked prepare_exec",
        "TargetAddr.output empty",
        WHOLE_OUTPUT,
    ),
    (
        "heph asked prepare_exec",
        "TargetAddr.output full",
        WHOLE_OUTPUT,
    ),
    ("runner.prepare", ".request_id empty", IDS),
    ("runner.start", ".request_id empty", OF_NO_REQUEST),
    ("runner.start", ".request_id full", OF_NO_REQUEST),
    ("runner.start", ".tty true", OF_NO_REQUEST),
    ("runner.network", ".request_id empty", OF_NO_REQUEST),
    ("runner.network", ".request_id full", OF_NO_REQUEST),
    ("runner.network", ".tty true", OF_NO_REQUEST),
    (
        "runner.route_to_client",
        ".request_id empty",
        NO_ID_IN_A_ROUTE,
    ),
    (
        "runner.route_to_client",
        ".request_id full",
        NO_ID_IN_A_ROUTE,
    ),
    (
        "runner.route_to_client",
        ".tty true",
        "a question about a route has none: `convert/runner.rs` leaves it behind",
    ),
    ("provider.get result", "MetaKind::opaque", KNOWN_KINDS),
    (
        "heph backend.declaration",
        "BackendDecl.env_namespace full",
        NO_NAMESPACE,
    ),
    (
        "heph presenter.declaration",
        "PresenterDecl.templated true",
        TEMPLATED,
    ),
    (
        "heph source.login",
        "SignInReport.session_expires empty",
        SECONDS,
    ),
    (
        "heph source.login",
        "SignInReport.token_expires empty",
        SECONDS,
    ),
    (
        "heph source.sign_in_status",
        "SessionStatus.session_expires empty",
        SECONDS,
    ),
    (
        "heph source.sign_in_status",
        "SessionStatus.token_expires empty",
        SECONDS,
    ),
    ("heph source.login", "ChoiceFrom::Other", NEW_WORD),
    ("source.login choose", "ChoiceFrom::Other", NEW_WORD),
    ("presenter.admit", "Material.*", NO_MATERIAL_YET),
    (
        "presenter.admit",
        "ServeRequest.material full",
        NO_MATERIAL_YET,
    ),
    (
        "presenter.admit",
        "ServeRequest.material_error empty",
        NO_MATERIAL_YET,
    ),
    (
        "presenter.admit",
        "ServeRequest.material_error full",
        NO_MATERIAL_YET,
    ),
    ("presenter.respond", "RespondRequest.config null", HEPH_SAYS),
    ("an error at heph", "Content::CpioPath", NO_CPIO),
    ("an error at heph", "Content::View", IN_PROCESS),
    ("an error at heph", "Content::InProcess", IN_PROCESS),
    ("an error at heph", "ContentFile.x true", OF_THE_FILE),
    (
        "an error at heph",
        "ContentFile.passthrough true",
        OF_THE_FILE,
    ),
    ("an error at heph", "ContentPath.owned true", OF_THE_FILE),
    ("an error at heph", ".write_back full", HEPH_COLLECTS),
    ("an error at heph", ".fixes_not_written full", HEPH_COLLECTS),
    ("an error at heph", "FixesNotWrittenWhy::*", HEPH_COLLECTS),
    (
        "an error at heph",
        ".failure_out_not_kept full",
        HEPH_COLLECTS,
    ),
    ("an error at heph", ".hints full", ERROR_LOSES),
    ("an error at heph", ".after_process full", ERROR_LOSES),
    ("an error at heph", "diagnostic.plugin null", NAMES_PLUGIN),
    (
        "an error at the plugin",
        "diagnostic.plugin full",
        NAMES_PLUGIN,
    ),
    ("an error at *", "diagnostic.plugin empty", NAMES_PLUGIN),
    ("an error at *", "diagnostic.addr empty", DIAGNOSTIC_LOSES),
    ("an error at *", "diagnostic.addr full", DIAGNOSTIC_LOSES),
    ("an error at *", "diagnostic.location empty", NO_FILE),
];

const FOUND_BY_NAME: &str = "heph has it from what the plugin declares as it starts, and never asks; \
    the scenarios find the component by that name";
const ONLY_IN_PLUGIN: &str = "execrunner `lib.rs` asks it to choose among the engines of one \
    process, and the plugin's own answers (plugin-sdk `next/runs.rs`)";

pub const MEMBERS: &[Missing] = &[
    ("CacheBackendFactory", "name", FOUND_BY_NAME),
    ("CredentialPresenter", "name", FOUND_BY_NAME),
    ("CredentialSource", "name", FOUND_BY_NAME),
    ("ExecRunner", "name", FOUND_BY_NAME),
    (
        "ExecRunner",
        "shutdown_is_prompt",
        "for runners of heph's own process: a loaded one has the default of execrunner \
         `registry.rs`, false",
    ),
    ("Hook", "name", FOUND_BY_NAME),
    (
        "Hook",
        "drain",
        "the plugin's is never called, or `hooks` would say `drained`: plugin-runtime `hook.rs` has \
         one of its own, which waits for the event stream to end",
    ),
    (
        "NetworkCheckRequest",
        "run_id",
        "not a part of the fixture's journal: plugin-runtime `tests/library/driver_checks.rs` \
         starts a helper in a runner with it",
    ),
    (
        "ManagedDriver",
        "gets_ca_bundle",
        "heph answers it from the feature `run.ca_bundle`: plugin-runtime `driver.rs`",
    ),
    ("ManagedDriver", "run_shell", NO_SHELL),
    (
        "RunRequest",
        "source_map",
        "not a part of the fixture's journal: plugin-runtime `tests/library/runs.rs` has it",
    ),
    (
        "PluginFn",
        "as_any",
        "for functions of heph's own process: a loaded one has the default of plugin \
         `function.rs`, none",
    ),
    (
        "Provider",
        "source_index",
        "for providers of heph's own process: a loaded one has the default of plugin \
         `provider.rs`, none",
    ),
    ("RunnerHost", "alive", ONLY_IN_PLUGIN),
    (
        "RunnerHost",
        "prepare_command",
        "`prepare`, with the `PATH` put together: only plugin-sdk `next/runs.rs` has one of its own, \
         since heph does it there; `prepare_exec` records what comes of it",
    ),
    ("RunnerHost", "owns", ONLY_IN_PLUGIN),
];

/// The scenario `runner_panics` records what heph gets for each of these. It runs
/// them in a separate process.
const IN_A_CHILD: &str = "`runner_panics` or `runner_network` records it, without a journal";

pub const FAILURES: &[Missing] = &[
    ("runner.start", "panic", IN_A_CHILD),
    ("runner.network", "panic", IN_A_CHILD),
    ("runner.prepare", "panic", IN_A_CHILD),
    ("runner.route_to_client", "panic", IN_A_CHILD),
    ("runner.shutdown", "panic", IN_A_CHILD),
];
