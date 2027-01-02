//! Which types cross the interface at which place. This table is written by hand,
//! and the shapes of the types come from the fixture.

use hcore::htvalue::Value;
use hcore::htvalue::signature::FnSignature;
use hexecrunner::SpecRewrite;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hplugin::cache_backend::{BackendDecl, OpenRequest};
use hplugin::credential::sign_in::{
    ChoiceRequest, Chosen, CommandExit, LoginRequest, SignInDecl, SignInReport, SignInStatus,
};
use hplugin::credential::source::{
    Acquired, CommandOutput, CommandRequest, MaterialKindDecl, ProbeOutcome, Yield,
};
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, Claim, Material, MergeRequest, Merged,
    PluginCredentialDecl, PresentRequest, PresenterDecl, Rendered, RespondRequest, ServeRequest,
    ServeResponse,
};
use hplugin::driver::outputartifact::OutputArtifact;
use hplugin::driver::targetdef::{self, TargetDef, path};
use hplugin::driver::{
    CredentialMount, DeferredValue, DriverSchema, NetworkCheck, ScratchMount, TargetAddr, sandbox,
};
use hplugin::function::{DeclaredState, DeclaredTarget};
use hplugin::provider::{ListedFacts, MetaDecl, State, StateSchema, TargetSpec};
use plugin_test_fixture::fields;
use plugin_test_fixture::shape::{Shape, Shaped as _};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// A shape with a name of its own, whose fields are checked under that name. No
/// script can write it.
fn named(name: &'static str, of: fn() -> Shape) -> Shape {
    Shape::Named(name, of, None)
}

fn list(of: Shape) -> Shape {
    Shape::List(Box::new(of))
}

fn arms(of: Vec<(&'static str, Option<Shape>)>) -> Shape {
    Shape::Arms(of)
}

/// `fields`, and one more field, whose shape comes from no Rust type.
fn and(fields: Shape, name: &'static str, of: Shape) -> Shape {
    let Shape::Fields(mut all) = fields else {
        return fields;
    };
    all.push((name, of));
    Shape::Fields(all)
}

fn outcome() -> Shape {
    fields! { "value": Value, "targets": Vec<DeclaredTarget>, "states": Vec<DeclaredState> }
}

fn called() -> Shape {
    fields! { "pkg": String, "root": PathBuf, "positional": Vec<Value>,
    "named": BTreeMap<String, Value> }
}

/// One entry of an artifact: a file or a symlink.
fn entry() -> Shape {
    Shape::Sparse(vec![
        ("path", Shape::Leaf),
        ("x", Shape::Bool),
        ("size", Shape::Leaf),
        ("data", Shape::Leaf),
        ("to", Shape::Leaf),
    ])
}

fn content() -> Shape {
    let of = fields! { "streamed": bool, "byte_size": Option<u64> };
    and(of, "entries", list(named("entry", entry)))
}

fn artifact_meta() -> Shape {
    let kind = || arms(vec![("output", None), ("support", None), ("opaque", None)]);
    let of = fields! { "has_hashout": bool, "group": String };
    and(of, "kind", named("MetaKind", kind))
}

/// A build's result: its artifacts, with their content.
fn built() -> Shape {
    Shape::Fields(vec![
        ("artifacts", list(named("content", content))),
        ("support", list(named("content", content))),
        ("meta", list(named("ArtifactMeta", artifact_meta))),
    ])
}

fn asset() -> Shape {
    fields! { "root": PathBuf, "is_file": bool, "files": Json }
}

/// What every call of a source gets beside its own request.
fn asked_source(of: Shape) -> Shape {
    let all = fields! { "config": Json, "root": PathBuf, "state_dir": Option<PathBuf>,
    "kinds": Vec<MaterialKindDecl> };
    and(all, "of", of)
}

fn asked_runner(of: Shape) -> Shape {
    let all = fields! {
        "addr": String, "fingerprint": String, "config": Json, "tty": bool,
        "visible_dirs": Vec<PathBuf>, "request_id": Option<String>,
    };
    and(all, "of", of)
}

fn run_input() -> Shape {
    let of = fields! {
        "artifact_origin_id": String, "content": Json, "has_hashout": bool,
        "origin_id": String, "source_addr": Addr, "filters": Vec<String>,
        "annotations": BTreeMap<String, String>, "list": Option<Vec<u8>>,
        "unpack_root": PathBuf,
    };
    let kind = || arms(vec![("Dep", None), ("Support", None)]);
    and(of, "type", named("inputartifact::Type", kind))
}

fn foreground() -> Shape {
    fields! {
        "dispositions": Vec<(i32, String)>, "nofile": Option<u64>, "blocked": Vec<i32>,
        "has_handover": bool, "has_on_exit": bool, "pty_offered": bool,
    }
}

fn pty() -> Shape {
    Shape::Fields(vec![
        ("foreground", named("Foreground", foreground)),
        ("is_terminal", Shape::Solid),
    ])
}

fn stdio() -> Shape {
    arms(vec![
        ("Captured", None),
        ("Inherit", Some(named("Foreground", foreground))),
        ("Pty", Some(named("PtyStdio", pty))),
    ])
}

fn run_def_path() -> Shape {
    fields! { "content": path::Content, "collect": bool }
}

fn run_def_output() -> Shape {
    let paths = list(named("RunDefPath", run_def_path));
    and(fields! { "group": String }, "paths", paths)
}

/// The part of its def that a run can see, which is less than a [`TargetDef`].
fn run_def() -> Shape {
    let input = || {
        fields! {
            "ref": TargetAddr, "mode": targetdef::InputMode, "origin_id": String,
            "annotations": BTreeMap<String, String>, "hashed": bool, "runtime": bool,
            "is_runner": bool,
        }
    };
    let of = fields! {
        "addr": Addr, "raw_def": Json, "entrypoint": Option<targetdef::Entrypoint>,
        "hash": Vec<u8>, "transparent": bool,
    };
    let of = and(of, "inputs", list(named("RunDefInput", input)));
    let of = and(of, "outputs", list(named("RunDefOutput", run_def_output)));
    and(of, "support_files", list(named("RunDefPath", run_def_path)))
}

fn run() -> Shape {
    let of = fields! {
        "has_request_id": bool, "tree_root_path": PathBuf,
        "bare_inputs": usize, "has_hashin": bool, "has_stdin": bool, "has_stdout": bool,
        "has_stderr": bool, "request_sandbox_dir": PathBuf, "sandbox_dir": PathBuf,
        "sandbox_ws_dir": PathBuf, "sandbox_pkg_dir": PathBuf, "scratch": Vec<ScratchMount>,
        "credentials": Vec<CredentialMount>, "deferred": BTreeMap<String, DeferredValue>,
        "cwd": Option<PathBuf>, "base_env": Option<Vec<(OsString, OsString)>>, "args": Option<Vec<OsString>>,
        "winsize": Option<(u16, u16)>, "allotment": Option<BTreeMap<String, String>>,
        "endpoints": BTreeMap<String, u16>, "log_capture": bool,
    };
    let of = and(of, "ca_bundle", Shape::IfSet(Box::new(Shape::Leaf)));
    let of = and(of, "target", named("RunDef", run_def));
    let of = and(of, "stdio", named("RunStdio", stdio));
    and(of, "inputs", list(named("RunInput", run_input)))
}

fn spec_and_meta() -> Shape {
    fields! { "spec": TargetSpec, "meta": Option<MetaDecl> }
}

/// The calls of a provider and of a source that can call back into heph.
const PROVIDER: [&str; 2] = ["provider.get", "provider.list"];
const SOURCE: [&str; 4] = [
    "source.probe",
    "source.acquire",
    "source.login",
    "source.sign_in_status",
];

pub fn places() -> BTreeMap<&'static str, Shape> {
    let mut all = BTreeMap::new();
    let mut add = |place: &'static str, of: Shape| drop(all.insert(place, of));
    let nothing = || Shape::Nothing;

    add(
        "create",
        fields! { "name": String, "root": PathBuf, "home": PathBuf, "options": Json },
    );
    add("gone", nothing());

    // The tests of `host-api` check what the author of a host gets from these.
    let solid = |names: &[&'static str]| {
        let names = names.iter();
        Shape::Fields(names.map(|name| (*name, Shape::Solid)).collect())
    };
    add("host.check_requires", solid(&["plugin", "requires"]));
    let of_start = [
        "name", "version", "requires", "entries", "files", "options", "root",
    ];
    add("host.start", solid(&of_start));

    add("function.call", called());
    for at in [
        "function.call call_function",
        "function.call absorb",
        "create call_function",
        "heph function.call",
    ] {
        add(at, outcome());
    }
    add("heph asked function", called());
    add(
        "heph function.declaration",
        fields! { "doc": String, "signature": FnSignature },
    );

    add(
        "provider.get",
        fields! { "has_request_id": bool, "addr": Addr, "states": Vec<State> },
    );
    add("heph provider.get", spec_and_meta());
    let list = fields! { "has_request_id": bool, "package": String, "states": Vec<State> };
    add("provider.list", list);
    let listed = || fields! { "addr": Addr, "facts": ListedFacts };
    add("heph provider.list", named("ListResponse", listed));
    add("provider.list_packages", fields! { "prefix": String });
    add("heph provider.list_packages", Shape::Leaf);
    add(
        "provider.probe",
        fields! { "has_request_id": bool, "package": String },
    );
    add("heph provider.probe", Vec::<State>::shape());
    add(
        "heph provider.declaration",
        fields! { "name": String, "address_args": Vec<String>, "state_schema": Option<StateSchema> },
    );
    for at in PROVIDER {
        let get = at == "provider.get";
        add(
            if get {
                "provider.get query"
            } else {
                "provider.list query"
            },
            Vec::<Addr>::shape(),
        );
        add(
            if get {
                "provider.get states_under"
            } else {
                "provider.list states_under"
            },
            Vec::<State>::shape(),
        );
    }
    add("provider.get states_at", Vec::<State>::shape());
    add("provider.get note_dep", nothing());
    add("provider.get result", built());
    add("heph asked note_dep", Addr::shape());
    add("heph asked result", Addr::shape());
    add(
        "heph asked query",
        fields! { "matcher": Matcher, "extra_skip": Vec<String> },
    );
    add("heph asked states_under", Shape::Leaf);
    add("heph asked states_at", Shape::Leaf);

    add(
        "driver.parse",
        fields! { "has_request_id": bool, "spec": TargetSpec },
    );
    add("heph driver.parse", TargetDef::shape());
    add(
        "driver.apply_transitive",
        fields! { "has_request_id": bool, "def": TargetDef, "sandbox": sandbox::Sandbox },
    );
    add("heph driver.apply_transitive", TargetDef::shape());
    add(
        "heph driver.declaration",
        fields! { "name": String, "schema": DriverSchema,
        "supports_shell": bool, "streams_log": bool, "arms_run_clock": bool,
        "forwards_transitive": bool },
    );
    add(
        "driver.network_check",
        fields! { "has_request_id": bool, "target": TargetDef, "sandbox_dir": PathBuf,
        "ca_bundle": Option<PathBuf>, "tree_root_path": PathBuf, "cwd": Option<PathBuf>,
        "base_env": Option<Vec<(OsString, OsString)>>, "host": String, "helper": Vec<String>,
        "limit": u64 },
    );
    add("heph driver.network_check", NetworkCheck::shape());
    add("driver.run", run());
    add(
        "heph driver.run",
        fields! { "artifacts": Vec<OutputArtifact>, "host_paths": Vec<String> },
    );
    for at in [
        "driver.run stdin",
        "driver.run stdout",
        "driver.run stderr",
        "driver.run clock_start",
        "driver.run continue",
        "driver.run exited",
        "driver.run stop",
        "driver.run tty_close",
        "driver.run tty_write",
        "driver.run write_file",
        "driver.run signal",
        "driver.run tty_read",
        "driver.run tty_size",
    ] {
        add(at, Shape::Leaf);
    }
    add("driver.run prepare_exec", Shape::Leaf);
    add(
        "heph asked prepare_exec",
        fields! { "request_id": String, "addr": TargetAddr,
        "rewrite": SpecRewrite, "tty": bool },
    );
    add("driver.run asset", asset());
    add("function.call asset", asset());
    add("provider.get asset", asset());
    add("heph asked asset", Shape::Leaf);

    // An event crosses in its own serialized form. The fields are not checked
    // here, because `hook.rs` does not compile until it has every kind of event
    // with its fields.
    add("hook.events", Shape::Leaf);
    add("hook.close", nothing());

    add("runner.prepare", asked_runner(SpecRewrite::shape()));
    add("heph runner.prepare", SpecRewrite::shape());
    add("runner.start", asked_runner(nothing()));
    add("heph runner.start", nothing());
    add("runner.network", asked_runner(nothing()));
    let network = || {
        arms(vec![
            ("ThisMachine", Some(Shape::Leaf)),
            ("OtherMachine", None),
            ("Unknown", Some(Shape::Leaf)),
        ])
    };
    add("heph runner.network", named("Network", network));
    let endpoint = || {
        let helper = fields! { "path": PathBuf, "command": PathBuf };
        arms(vec![
            ("Loopback", Some(Shape::Leaf)),
            ("HelperSocket", Some(helper)),
        ])
    };
    add(
        "runner.route_to_client",
        asked_runner(named("ClientEndpoint", endpoint)),
    );
    let route = || arms(vec![("Direct", None), ("Unreachable", Some(Shape::Leaf))]);
    add("heph runner.route_to_client", named("ClientRoute", route));
    add(
        "heph runner.declaration",
        fields! { "supplies_environment": bool, "pins_presented_files": bool },
    );
    add("runner.shutdown", nothing());

    add("heph presenter.declaration", PresenterDecl::shape());
    add(
        "heph presenter.credential_decl",
        PluginCredentialDecl::shape(),
    );
    add("presenter.present", PresentRequest::shape());
    add("heph presenter.present", Rendered::shape());
    add("presenter.requires", Shape::Leaf);
    add("heph presenter.requires", Vec::<AcceptedField>::shape());
    add("presenter.check", CheckRequest::shape());
    add("heph presenter.check", Vec::<Claim>::shape());
    add("presenter.merge", MergeRequest::shape());
    add("heph presenter.merge", Merged::shape());
    add("presenter.respond", RespondRequest::shape());
    add("heph presenter.respond", Shape::Leaf);
    add("presenter.admit", ServeRequest::shape());
    add("heph presenter.admit", Admission::shape());
    add("presenter.serve", ServeRequest::shape());
    add("heph presenter.serve", ServeResponse::shape());

    add(
        "source.yields",
        fields! { "config": Json, "kinds": Vec<MaterialKindDecl> },
    );
    add("heph source.yields", Yield::shape());
    add("source.probe", asked_source(nothing()));
    add("heph source.probe", ProbeOutcome::shape());
    add("source.acquire", asked_source(nothing()));
    add("heph source.acquire", Acquired::shape());
    add("source.sign_in", fields! { "config": Json });
    add("heph source.sign_in", SignInDecl::shape());
    add("heph source.signs_in", fields! { "sign_in": bool });
    add("source.login", asked_source(LoginRequest::shape()));
    add("heph source.login", SignInReport::shape());
    add("source.sign_in_status", asked_source(nothing()));
    add("heph source.sign_in_status", SignInStatus::shape());
    for at in SOURCE {
        for (op, of) in [
            ("env", Option::<String>::shape()),
            ("resolves", Option::<PathBuf>::shape()),
            ("run_command", CommandOutput::shape()),
            ("choice", Option::<String>::shape()),
            ("state_read", Option::<Vec<u8>>::shape()),
            ("state_write", nothing()),
            ("state_remove", nothing()),
        ] {
            // The same code answers them in every call of a source.
            add(Box::leak(format!("{at} {op}").into_boxed_str()), of);
        }
    }
    add("source.login run_interactive", CommandExit::shape());
    add("source.login choose", Chosen::shape());
    add("heph asked env", Shape::Leaf);
    add(
        "heph asked resolves",
        fields! { "program": String, "runner": Option<String> },
    );
    add("heph asked run_command", CommandRequest::shape());
    add("heph asked run_interactive", CommandRequest::shape());
    add("heph asked choice", Shape::Leaf);
    add("heph asked choose", ChoiceRequest::shape());
    add("heph asked state_read", Shape::Leaf);
    add("heph asked state_write", Shape::Leaf);
    add("heph asked state_remove", Shape::Leaf);

    add("heph backend.declaration", BackendDecl::shape());
    add("backend.open", OpenRequest::shape());
    add("heph backend.open", fields! { "remedy": Option<String> });
    add(
        "backend.get_to_file",
        fields! { "key": String, "dest": PathBuf },
    );
    add("heph backend.get_to_file", fields_of_one::<Option<u64>>());
    add(
        "backend.put_from_file",
        fields! { "key": String, "src": PathBuf },
    );
    add("heph backend.put_from_file", nothing());
    add("backend.read_small", fields! { "key": String });
    add(
        "heph backend.read_small",
        fields_of_one::<Option<Vec<u8>>>(),
    );
    add(
        "backend.write_small",
        fields! { "key": String, "bytes": Vec<u8> },
    );
    add("heph backend.write_small", nothing());
    add("backend.exists", fields! { "key": String });
    add("heph backend.exists", Shape::Bool);
    add("backend.list_names", fields! { "prefix": String });
    add("heph backend.list_names", Vec::<String>::shape());
    add("backend.close", nothing());
    for at in [
        "backend.open material",
        "backend.get_to_file material",
        "backend.put_from_file material",
        "backend.read_small material",
        "backend.write_small material",
        "backend.exists material",
        "backend.list_names material",
    ] {
        add(at, Material::shape());
    }
    add("backend.get_to_file write", nothing());
    add("backend.put_from_file read", Shape::Leaf);
    add("heph asked material", Shape::Leaf);
    all
}

/// The shape of an answer that is one value, without fields around it.
fn fields_of_one<T: plugin_test_fixture::shape::Shaped>() -> Shape {
    T::shape()
}

/// Which of heph's lines hold which of the plugin's answers, by scenario and
/// label. The first entry that fits counts. `None` is for a line that is not
/// checked as an answer, such as one that the test itself writes.
pub const ANSWERS: &[(&str, &str, Option<&str>)] = &[
    ("*", "* wrote", None),
    ("*", "* exited", None),
    ("*", "heph stops it", None),
    ("run_output", "the output on disk", None),
    ("run_given", "the run's clock", None),
    ("run_given_full", "the run's clock", None),
    ("run_terminal", "read from the terminal", None),
    ("run_terminal", "the writers", None),
    ("run_*", "//*", Some("driver.run")),
    ("assets*", "//*", Some("driver.run")),
    ("assets*", "*", Some("function.call")),
    ("prepare_exec*", "//*", Some("driver.run")),
    ("cancel*", "//*", Some("driver.run")),
    // The scenario records only the part of these answers that identifies the
    // call.
    ("cancel*", "*", None),
    ("let_go", "*", None),
    ("timeout", "*", None),
    ("hooks", "*", None),
    ("callbacks", "*", None),
    // This scenario is about the requests. Other scenarios cover these answers.
    ("without_ids", "*", None),
    // These hold only errors. An answer appears only where an error was lost.
    ("failures*", "*", None),
    ("panics_of_heph*", "*", None),
    ("log*", "closed", None),
    ("log*", "heph holds them", None),
    ("log*", "refreshed", None),
    ("log*", "create", None),
    ("logs", "h", None),
    ("logs", "let_go", None),
    ("log_filter", "second", None),
    ("log_filter", "third", None),
    ("log_filter", "fourth", None),
    ("log*", "*", Some("function.call")),
    ("guests", "* answers", Some("function.call")),
    ("function_calls", "create", None),
    ("function_calls", "sealed", None),
    ("function*", "declaration", Some("function.declaration")),
    ("function*", "*", Some("function.call")),
    ("slice", "declaration", Some("provider.declaration")),
    ("slice", "//*", Some("provider.get")),
    ("slice", "*", Some("provider.probe")),
    ("provider", "declaration", Some("provider.declaration")),
    ("provider", "//*", Some("provider.get")),
    ("provider", "*", Some("provider.probe")),
    ("provider_full", "*", Some("provider.get")),
    ("provider_assets", "//*", Some("provider.get")),
    ("lists", "page*", Some("provider.list_packages")),
    ("lists", "*", Some("provider.list")),
    ("schemas", "provider", Some("provider.declaration")),
    ("schemas", "driver*", Some("driver.declaration")),
    ("schemas", "function*", Some("function.declaration")),
    ("drivers", "declaration*", Some("driver.declaration")),
    ("drivers", "*", Some("driver.parse")),
    ("drivers_full", "*", Some("driver.parse")),
    ("transitive", "*", Some("driver.apply_transitive")),
    ("transitive_full", "*", Some("driver.apply_transitive")),
    ("network_checks", "*", Some("driver.network_check")),
    ("runners", "says*", Some("runner.declaration")),
    ("runners", "//p:direct", Some("runner.route_to_client")),
    ("runners", "//p:none", Some("runner.route_to_client")),
    ("runners", "//p:empty", Some("runner.route_to_client")),
    ("runners", "*", Some("runner.prepare")),
    ("runner_panics", "*", None),
    ("runner_network", "start //*", Some("runner.start")),
    ("runner_network", "network //*", Some("runner.network")),
    ("runner_network", "*", None),
    (
        "presenters*",
        "credential_decl",
        Some("presenter.credential_decl"),
    ),
    ("presenters*", "declaration*", Some("presenter.declaration")),
    ("presenters*", "present *", Some("presenter.present")),
    ("presenters*", "requires *", Some("presenter.requires")),
    ("presenters*", "check *", Some("presenter.check")),
    ("presenters*", "merge *", Some("presenter.merge")),
    ("presenters*", "respond *", Some("presenter.respond")),
    ("presenters*", "admit *", Some("presenter.admit")),
    ("presenters*", "serve *", Some("presenter.serve")),
    ("materials*", "*", Some("source.acquire")),
    ("source*", "yields*", Some("source.yields")),
    ("source*", "Probe*", Some("source.probe")),
    ("source*", "Acquire*", Some("source.acquire")),
    ("source*", "Login*", Some("source.login")),
    ("source*", "Status*", Some("source.sign_in_status")),
    ("source*", "decl", Some("source.sign_in")),
    // `None` for a source that keeps no state.
    ("source*", "sign_in_decl", None),
    (
        "source_sign_in*",
        "a login that asks for nothing",
        Some("source.login"),
    ),
    ("source_sign_in*", "*", Some("source.signs_in")),
    ("source*", "*", Some("source.probe")),
    ("backend*", "declaration*", Some("backend.declaration")),
    ("backend*", "open*", Some("backend.open")),
    ("backend*", "get_to_file*", Some("backend.get_to_file")),
    ("backend*", "put_from_file*", Some("backend.put_from_file")),
    ("backend*", "read_small*", Some("backend.read_small")),
    ("backend*", "write_small*", Some("backend.write_small")),
    ("backend*", "exists*", Some("backend.exists")),
    ("backend*", "list_names*", Some("backend.list_names")),
];

/// A trait or struct, its source, and where each member is recorded.
type Members = (
    &'static str,
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

pub const MEMBERS: &[Members] = &[
    (
        "plugin/src/provider.rs",
        "trait",
        "Provider",
        &[
            ("list", "provider.list"),
            ("list_packages", "provider.list_packages"),
            ("get", "provider.get"),
            ("probe", "provider.probe"),
            ("config", "heph provider.declaration"),
            ("state_schema", "heph provider.declaration"),
            ("address_args", "heph provider.declaration"),
        ],
    ),
    (
        "plugin/src/provider.rs",
        "trait",
        "ProviderExecutor",
        &[
            ("result", "provider.get result"),
            ("query", "provider.get query"),
            ("note_dep", "provider.get note_dep"),
            ("states_under", "provider.get states_under"),
            ("states_at", "provider.get states_at"),
        ],
    ),
    (
        "driver-support/src/driver_managed.rs",
        "trait",
        "ManagedDriver",
        &[
            ("config", "heph driver.declaration"),
            ("schema", "heph driver.declaration"),
            ("parse", "driver.parse"),
            ("apply_transitive", "driver.apply_transitive"),
            ("run", "driver.run"),
            ("check_network", "driver.network_check"),
            ("supports_shell", "heph driver.declaration"),
            ("streams_log", "heph driver.declaration"),
            ("arms_run_clock", "heph driver.declaration"),
            ("forwards_transitive", "heph driver.declaration"),
        ],
    ),
    (
        "driver-support/src/driver_managed.rs",
        "struct",
        "ManagedRunRequest",
        &[
            ("request", "driver.run"),
            ("sandbox_dir", "driver.run"),
            ("sandbox_ws_dir", "driver.run"),
            ("sandbox_pkg_dir", "driver.run"),
            ("inputs", "driver.run"),
        ],
    ),
    (
        "plugin/src/driver.rs",
        "struct",
        "RunRequest",
        &[
            ("request_id", "driver.run"),
            // The plugin sends it when it asks heph for a runner.
            ("run_id", "driver.run prepare_exec"),
            ("target", "driver.run"),
            ("tree_root_path", "driver.run"),
            ("inputs", "driver.run"),
            ("hashin", "driver.run"),
            ("stdin", "driver.run"),
            ("stdout", "driver.run"),
            ("stderr", "driver.run"),
            ("sandbox_dir", "driver.run"),
            ("scratch", "driver.run"),
            ("credentials", "driver.run"),
            ("deferred", "driver.run"),
            ("options", "driver.run"),
            ("winsize", "driver.run"),
            ("allotment", "driver.run"),
            ("endpoints", "driver.run"),
            ("log_capture", "driver.run"),
            ("ca_bundle", "driver.run"),
            ("clock", "driver.run clock_start"),
        ],
    ),
    (
        "plugin/src/driver.rs",
        "struct",
        "NetworkCheckRequest",
        &[
            ("request_id", "driver.network_check"),
            ("target", "driver.network_check"),
            ("sandbox_dir", "driver.network_check"),
            ("ca_bundle", "driver.network_check"),
            ("tree_root_path", "driver.network_check"),
            ("cwd", "driver.network_check"),
            ("base_env", "driver.network_check"),
            ("host", "driver.network_check"),
            ("helper", "driver.network_check"),
            ("limit", "driver.network_check"),
        ],
    ),
    (
        "plugin/src/driver.rs",
        "struct",
        "RunOptions",
        &[
            ("cwd", "driver.run"),
            ("base_env", "driver.run"),
            ("args", "driver.run"),
            ("stdio", "driver.run"),
        ],
    ),
    (
        "plugin/src/eresult.rs",
        "struct",
        "ArtifactMeta",
        &[
            ("hashout", "provider.get result"),
            ("group", "provider.get result"),
            ("kind", "provider.get result"),
        ],
    ),
    (
        "plugin/src/hook.rs",
        "trait",
        "Hook",
        &[("on_event", "hook.events"), ("on_close", "hook.close")],
    ),
    (
        "execrunner/src/registry.rs",
        "trait",
        "ExecRunner",
        &[
            ("prepare", "runner.prepare"),
            ("supplies_environment", "heph runner.declaration"),
            ("pins_presented_files", "heph runner.declaration"),
            // heph asks a runner for a route only where this is `Some`.
            ("host_route", "runner.route_to_client"),
            ("start", "runner.start"),
            ("network", "runner.network"),
            ("shutdown", "runner.shutdown"),
        ],
    ),
    (
        "execrunner/src/registry.rs",
        "trait",
        "HostRoute",
        &[("route_to_client", "runner.route_to_client")],
    ),
    (
        "execrunner/src/lib.rs",
        "trait",
        "RunnerHost",
        &[("prepare", "driver.run prepare_exec")],
    ),
    (
        "plugin/src/credential.rs",
        "trait",
        "CredentialPresenter",
        &[
            ("declaration", "heph presenter.declaration"),
            ("present", "presenter.present"),
            ("requires", "presenter.requires"),
            ("check", "presenter.check"),
            ("merge", "presenter.merge"),
            ("respond", "presenter.respond"),
            ("admit", "presenter.admit"),
            ("serve", "presenter.serve"),
        ],
    ),
    (
        "plugin/src/credential/source.rs",
        "trait",
        "CredentialSource",
        &[
            ("yields", "source.yields"),
            ("probe", "source.probe"),
            ("acquire", "source.acquire"),
            ("sign_in", "heph source.signs_in"),
            ("sign_in_decl", "source.sign_in"),
        ],
    ),
    (
        "plugin/src/credential/source.rs",
        "trait",
        "SourceContext",
        &[
            ("root", "source.probe"),
            // It returns the lookup that answers `env`.
            ("env_lookup", "source.probe env"),
            ("env", "source.probe env"),
            ("kinds", "source.probe"),
            ("resolves", "source.probe resolves"),
            ("run_command", "source.probe run_command"),
            ("state_dir", "source.probe"),
            ("state_read", "source.probe state_read"),
            ("state_write", "source.probe state_write"),
            ("state_remove", "source.probe state_remove"),
            ("choice", "source.probe choice"),
        ],
    ),
    (
        "plugin/src/credential/sign_in.rs",
        "trait",
        "SignIn",
        &[
            ("decl", "source.sign_in"),
            ("login", "source.login"),
            ("status", "source.sign_in_status"),
        ],
    ),
    (
        "plugin/src/credential/sign_in.rs",
        "trait",
        "LoginContext",
        &[
            ("run_interactive", "source.login run_interactive"),
            ("choose", "source.login choose"),
        ],
    ),
    (
        "plugin/src/cache_backend.rs",
        "trait",
        "CacheBackendFactory",
        &[
            ("declaration", "heph backend.declaration"),
            ("open", "backend.open"),
        ],
    ),
    (
        "plugin/src/cache_backend.rs",
        "trait",
        "CacheBackend",
        &[
            ("get_to_file", "backend.get_to_file"),
            ("put_from_file", "backend.put_from_file"),
            ("read_small", "backend.read_small"),
            ("write_small", "backend.write_small"),
            ("exists", "backend.exists"),
            ("list_names", "backend.list_names"),
        ],
    ),
    (
        "plugin/src/cache_backend.rs",
        "trait",
        "BackendContext",
        &[("material", "backend.open material")],
    ),
    (
        "plugin/src/function.rs",
        "trait",
        "PluginFn",
        &[("call", "function.call")],
    ),
    (
        "plugin/src/function.rs",
        "trait",
        "FunctionCaller",
        &[("call", "function.call call_function")],
    ),
];

/// The ways in which any call can fail. The recording shows which parts of an
/// error arrive.
pub const WAYS: &[&str] = &[
    "text alone",
    "panic",
    "cancelled",
    "cycle",
    "exit code",
    "exit signal",
    "diagnostic",
    "artifacts",
    "write_back",
    "failure_out_not_kept",
    "fixes_not_written Refused",
    "hints",
    "after_process",
];

const NONE: &[&str] = &[];
const BACKEND: &[&str] = &["backend auth", "backend skip"];
const REFUSAL: &[&str] = &[
    "refusal ChoiceUnavailable",
    "refusal Choice",
    "refusal State",
    "refusal OutsideLogin",
];

/// The calls that cannot answer with an error: they can only panic.
pub const PANICS: &[&str] = &[
    "presenters.declaration",
    "backends.declaration",
    "backend.close",
    "hook.events",
    "hook.close",
    // Its two kinds of refusal are answers, not errors.
    "host.check_requires",
    "runner.route_to_client",
    "runner.shutdown",
];

/// The calls of [`PANICS`] that get a cancellation token. Their script can fail
/// with a cancellation.
pub const STOPS: &[&str] = &["runner.route_to_client"];

/// Each call that can answer with an error, and the ways to fail that only it
/// has.
pub const FAILS: &[(&str, &[&str])] = &[
    ("create", NONE),
    ("function.call", NONE),
    ("host.start", NONE),
    ("provider.get", NONE),
    ("provider.probe", NONE),
    ("provider.list", NONE),
    ("provider.list_packages", NONE),
    ("driver.parse", NONE),
    ("driver.apply_transitive", NONE),
    ("driver.network_check", NONE),
    (
        "driver.run",
        &["fixes_not_written WriteFailed", "fixes_not_written Unknown"],
    ),
    ("runner.prepare", NONE),
    ("runner.start", NONE),
    ("runner.network", NONE),
    ("presenter.present", NONE),
    ("presenter.requires", NONE),
    ("presenter.check", NONE),
    ("presenter.merge", NONE),
    ("presenter.respond", NONE),
    ("presenter.admit", NONE),
    ("presenter.serve", NONE),
    ("source.yields", NONE),
    ("source.sign_in", NONE),
    ("source.probe", REFUSAL),
    ("source.acquire", REFUSAL),
    ("source.login", REFUSAL),
    ("source.sign_in_status", REFUSAL),
    ("backend.open", BACKEND),
    ("backend.get_to_file", BACKEND),
    ("backend.put_from_file", BACKEND),
    ("backend.read_small", BACKEND),
    ("backend.write_small", BACKEND),
    ("backend.exists", BACKEND),
    ("backend.list_names", BACKEND),
    ("heph's note_dep", NONE),
    ("heph's result", NONE),
    ("heph's query", NONE),
    ("heph's states_under", NONE),
    ("heph's states_at", NONE),
    ("heph's function", NONE),
    ("heph's asset", NONE),
    ("heph's prepare_exec", NONE),
    ("heph's material", BACKEND),
    ("heph's resolves", REFUSAL),
    ("heph's run_command", REFUSAL),
    ("heph's choice", REFUSAL),
    ("heph's state_read", REFUSAL),
    ("heph's state_write", REFUSAL),
    ("heph's state_remove", REFUSAL),
    ("heph's run_interactive", REFUSAL),
    ("heph's choose", REFUSAL),
];
