//! A value that crosses the plugin protocol has the same key as before it
//! crossed, and every mark of `protocol/marks.txt` is true.
//!
//! The marks are read from the file and from the schema, not from a list kept
//! here. Each field of a message is changed on the wire, one at a time, by its
//! type. The changed message goes through the converter and into heph's own key
//! functions. So a new mark is tested as soon as it is added, or the test fails
//! and names the field that it has no message for.

use super::super::*;
use super::test_engine;
use buffa::Message as _;
use buffa_descriptor::reflect::{
    DynamicMessage, MapKey, MapValue, ReflectMessage as _, ReflectMessageMut as _, Value as Wire,
};
use buffa_descriptor::{DescriptorPool, FieldKind, SingularKind};
use hcore::diagnostic::Span;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hcore::references::Template;
use hdriver_support::driver_managed::ManagedDriver as _;
use hdriver_support::driver_managed::content_hashout;
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::sandbox::{Dep, Env, EnvValue, Mode, Sandbox, Tool};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    CacheConfig, Entrypoint, FailureOutput, InputMode, InputOrigin, Output, SOURCE_MAP_ANNOTATION,
    TOOL_HINT_ANNOTATION, Workdir,
};
use hplugin::driver::{ApplyTransitiveRequest, MaxAgeLocal, ParseRequest, Resources, Timeout};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, FunctionSlot, PluginFn, PluginFnDef,
};
use hplugin::provider::{
    Approval, GetError, GetRequest, NoopExecutor, ProbeRequest, Provider as _, SpecSource, State,
    TargetMeta, TargetSpec,
};
use hplugin_abi::convert::{def, function, input, run, spec, value};
use hplugin_abi::feature::Features;
use hplugin_abi::protocol::{features, pb};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};

const PACKAGE: &str = "heph.protocol.";

/// Fields marked `keyed` that are in no key, although a change of them is
/// accepted. A field is also `keyed` when heph only uses it to decide what it
/// stores, serves or keeps, so the mark is right for most of these.
///
/// Each row says where heph reads the field, and why a result stored under the
/// key can't be wrong for a target that differs in this field alone. A row that
/// is not true fails the test.
const IN_NO_KEY: &[Exception] = &[
    Exception {
        field: "CacheConfig.enabled",
        only: None,
        why: "Harmless. It says whether a result is kept, and never what a run writes. With it \
              off, `result.rs` neither looks an entry up (`can_cache`) nor files one that lasts \
              (`use_tmp_cache`), so nothing is served that the key would have to tell apart. \
              Turned on again, it finds entries of the same key, which hold the same output.",
    },
    Exception {
        field: "CacheConfig.remote_enabled",
        only: None,
        why: "Harmless. It says whether the remote cache is asked and written \
              (`CacheConfig::remote`), and never what a run writes. An entry is right for \
              its key wherever it is kept.",
    },
    Exception {
        field: "CacheConfig.history",
        only: None,
        why: "Harmless. It says how many entries, each under a key of its own, the trim after a \
              write and `heph tool gc` leave (`defer_trim` in `result.rs`, `Decision::Trim` in \
              `gc.rs`). Fewer means more misses, and never another output.",
    },
    Exception {
        field: "CacheConfig.max_age_local_ms",
        only: None,
        why: "Harmless, and it could not work from inside the key. The age is checked at the \
              lookup, against the value that the def has now (`max_age_local::check`), so a \
              shorter one applies at once to an entry written under a longer one. In the key, an \
              edit of the age would drop entries that are still young enough.",
    },
    Exception {
        field: "Path.codegen_mode",
        only: None,
        why: "Harmless. It says what heph does with an output in the source tree after the run, \
              and not what the run writes. heph writes back by the mode of the def it has now, \
              also from a cached entry (`materialize_codegen_tree` in `result.rs`). An \
              IN_PLACE run stores a second entry, under the key of the tree as rewritten, which \
              needs the command to be idempotent, as `CODEGEN_MODE_IN_PLACE` says. `exec` \
              leaves the mode out of its def hash for the same reason \
              (`hash_outputs_sans_codegen`).",
    },
    Exception {
        field: "TargetDef.entrypoint",
        only: None,
        why: "Harmless. An entrypoint has no entry to be wrong: heph turns its cache off, \
              whatever the driver said (`result.rs`, after `apply_transitive`), and refuses it \
              as an input (`expand.rs`, `EntrypointAsInput`), so it is in no other key either. \
              A target that stops being one looks its key up as any target does, and nothing \
              was stored under it while it was one.",
    },
    Exception {
        field: "TargetDef.transparent",
        only: None,
        why: "Harmless. A transparent target never runs and stores nothing, and in the inputs \
              of whoever depends on it its members stand in its place (`expand.rs`; `inner_meta` \
              asserts that none is left). So its own key files nothing, and the consumers' keys \
              move with it: they hold the members' records in place of the target's.",
    },
    Exception {
        field: "Input.dep_name",
        only: None,
        why: "Harmless. The inputs of a transparent target are selected by it (`//p:t|lib`, \
              `group_select::select`), and as with `TargetDef.transparent` the consumers' keys \
              move with that: they hold the records of the members that they got. An approval \
              notice shows an input by it, before the run. A run finds it in its def, so a driver \
              whose run differs by a name has to have it in `origin_id` or in `TargetDef.def_hash`, \
              as it has to for `TargetDef.raw_def`.",
    },
    Exception {
        field: "Tool.id",
        only: None,
        why: TRANSITIVE_ID,
    },
    Exception {
        field: "Dep.id",
        only: None,
        why: TRANSITIVE_ID,
    },
    Exception {
        field: "OutputArtifactRef.name",
        only: None,
        why: "Harmless. It names the artifact's file in heph's store (`cache_entry_name`), and \
              the manifest finds it again by that. A dependent stages the paths that the \
              content has, by group.",
    },
    Exception {
        field: "RunOutput.host_paths",
        only: None,
        why: "Harmless. heph asks by it whether a stored result can still be served \
              (`host_paths.rs`), and what names the path is the content of an output, whose \
              hash is in the key.",
    },
];

/// Nothing that a function answers may hold a split reference.
const NONE: value::Templates = value::Templates::Refused;

const TRANSITIVE_ID: &str = "Harmless. It only names an entry of what a target passes on, and no \
     driver reads it: `exec` and `bash`, which alone take such entries as inputs, build the \
     input's `origin_id` from the list and the group (`fold_transitive_inputs` in `pluginexec`). \
     So a dependent sees no difference between two ids, and all that it does see of the entry, \
     its content, group, `hash` and `runtime`, is in its key.";

struct Exception {
    field: &'static str,
    /// The enum values that move no key. The other values of the field do.
    /// `None`: no change of the field moves a key.
    only: Option<&'static [&'static str]>,
    why: &'static str,
}

/// Fields that no message can change alone. They repeat what another field
/// says, and the receiver refuses a message where the two disagree. So two
/// messages with one key cannot differ in them.
const REFUSED_ALONE: &[(&str, &str)] = &[
    ("Template.parts", FOLLOWS_FROM_TEXT),
    ("TemplatePart.reference", FOLLOWS_FROM_TEXT),
    ("TemplatePart.text", FOLLOWS_FROM_TEXT),
    ("Reference.text", FOLLOWS_FROM_TEXT),
    (
        "Reference.kind",
        "`Reference.text`, which is keyed as a part of `Template.text`, has the form of its kind",
    ),
];
const FOLLOWS_FROM_TEXT: &str = "the parts have to spell `Template.text`, which is keyed";

// ---- Keys, by heph's own functions ----

/// Computes the keys that distinguish one build from another, as text to
/// compare.
struct Keys(
    Engine,
    #[expect(dead_code, reason = "held")] tempfile::TempDir,
);

impl Keys {
    fn new() -> Self {
        let (engine, dir) = test_engine();
        Self(engine, dir)
    }

    /// What `r` contributes. Every target here has its own content, so another
    /// address means another content.
    fn content(r: &Addr) -> Vec<ArtifactMeta> {
        let hashout = |of: &str| format!("{of} of {r}");
        vec![
            ArtifactMeta::output(hashout("unnamed"), ""),
            ArtifactMeta::output(hashout("g"), "g"),
            ArtifactMeta::support(hashout("support"), ""),
        ]
    }

    fn hashin(&self, driver: &str, def: &TargetDef) -> String {
        let contents: Vec<_> = def
            .inputs
            .iter()
            .filter(|i| i.hashed)
            .map(|i| (i, Self::content(&i.r#ref.r#ref)))
            .collect();
        let deps = contents
            .iter()
            .map(|(i, content)| (*i, DependentsKey::Hashout, &**content));
        let def = ExtendedTargetDef {
            target_def: Arc::new(def.clone()),
            applied_transitive: None,
            driver: driver.to_owned(),
            merged_transitives: Default::default(),
            references: Vec::new(),
        };
        self.0.hashin(&def, deps).expect("hashin")
    }

    /// The target's own key, and what the key of a dependent that asks for its
    /// source map holds about it.
    fn of_def(&self, driver: &str, def: &TargetDef) -> String {
        let own = self.hashin(driver, def);
        let entries: Arc<[ArtifactMeta]> = match def.dependents_key() {
            DependentsKey::Hashin => derived_entries(&own, def, "os", "arch"),
            DependentsKey::Hashout => Self::content(&def.addr).into(),
        };
        let mut from = dep(&def.addr.format(), InputMode::Tool, &[], (true, true));
        from.annotations
            .insert(SOURCE_MAP_ANNOTATION.to_owned(), "true".to_owned());
        let record = key_record(&from, &entries).expect("a record");
        format!("{own} {}", hex::encode(record))
    }

    /// Two keys. One is of the target that a spec makes, with a driver that
    /// hashes every option it is given. The other is of an `exec` target that
    /// takes what the spec passes on.
    fn of_spec(&self, spec: &TargetSpec) -> anyhow::Result<String> {
        let def = TargetDef {
            addr: spec.addr.clone(),
            hash: given(&spec.config),
            ..Default::default()
        };
        let own = self.of_def(&spec.driver, &def);
        let mut consumer = exec(&exec_spec("//c:c", &[]))?;
        if !spec.transitive.empty() {
            let req = ApplyTransitiveRequest {
                request_id: String::new(),
                target_def: consumer,
                sandbox: spec.transitive.clone(),
            };
            let token = hcore::hasync::StdCancellationToken::new();
            consumer =
                futures::executor::block_on(driver().apply_transitive(req, &token))?.target_def;
        }
        Ok(format!("{own} {}", self.of_def("exec", &consumer)))
    }

    /// What the key of a dependent holds about a target whose run gave this
    /// reply: the hashes in the manifest that heph stored for the target.
    fn of_run(&self, bytes: &[u8]) -> anyhow::Result<String> {
        let reply = pb::RunReply::decode_from_slice(bytes)?;
        let features = Features::new(features::ALL, |_| None);
        let mut run = match run::run_reply_from_pb(reply, &features)? {
            run::Ended::Passed(run) => run,
            run::Ended::Failed(_) => return Ok("nothing is stored".to_owned()),
        };
        for artifact in &mut run.artifacts {
            if artifact.hashout.is_empty() {
                artifact.hashout = content_hashout(&artifact.content)?;
            }
        }
        let addr = parse_addr("//r:r")?;
        let _rt = crate::engine::test_rt_enter();
        let stored = futures::executor::block_on(self.0.cache_locally_with_host_paths(
            &addr,
            "hashin",
            run.artifacts,
            &run.host_paths,
            false,
        ))?;
        let from = dep("//r:r", InputMode::Standard, &[], (true, true));
        let record = key_record(&from, &stored.manifest.artifacts_meta())?;
        Ok(hex::encode(record))
    }
}

/// The def hash of a driver whose output depends on every option.
fn given(config: &HashMap<String, Value>) -> Vec<u8> {
    fn put(v: &Value, out: &mut String) {
        use std::fmt::Write as _;
        let mut say = |kind: &str, text: String| {
            write!(out, "{kind} {} {text};", text.len()).expect("a String takes it");
        };
        match v {
            Value::String(s) => say("string", s.clone()),
            Value::Template(t) => say("string", t.text().to_owned()),
            Value::Bool(b) => say("bool", b.to_string()),
            Value::Float(f) => say("float", f.to_bits().to_string()),
            Value::Int(i) => say("int", i.to_string()),
            Value::Uint(u) => say("uint", u.to_string()),
            Value::Null() => say("null", String::new()),
            Value::List(items) => {
                say("list", items.len().to_string());
                items.iter().for_each(|item| put(item, out));
            }
            Value::Map(map) => {
                say("map", map.len().to_string());
                for (k, v) in map.iter().collect::<BTreeMap<_, _>>() {
                    put(&Value::String(k.clone()), out);
                    put(v, out);
                }
            }
        }
    }
    let mut out = String::new();
    put(&Value::Map(config.clone()), &mut out);
    out.into_bytes()
}

fn driver() -> hplugin_exec::pluginexec::Driver {
    hplugin_exec::pluginexec::Driver::new_exec()
}

/// The def of `spec` as the `exec` driver parses it, with its def hash.
fn exec(spec: &TargetSpec) -> anyhow::Result<TargetDef> {
    let req = ParseRequest {
        request_id: String::new(),
        target_spec: Arc::new(spec.clone()),
    };
    let token = hcore::hasync::StdCancellationToken::new();
    Ok(futures::executor::block_on(driver().parse(req, &token))?.target_def)
}

// ---- What crosses ----

fn s(text: &str) -> Value {
    Value::String(text.to_owned())
}

fn texts(of: &[(&str, &str)]) -> BTreeMap<String, String> {
    of.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn target(r: &str) -> TargetAddr {
    TargetAddr::parse(r, &PkgBuf::from("")).expect("a target addr")
}

fn dep(r: &str, mode: InputMode, notes: &[(&str, &str)], flags: (bool, bool)) -> Input {
    Input {
        r#ref: target(r),
        mode,
        origin_id: "o".to_owned(),
        annotations: texts(notes),
        hashed: flags.0,
        runtime: flags.1,
        origin: InputOrigin::Deps,
        dep_name: String::new(),
    }
}

fn path(content: Content, codegen_tree: CodegenMode, collect: bool) -> Path {
    Path {
        content,
        codegen_tree,
        collect,
    }
}

/// A def with every field set. It has two inputs, because a role goes with one
/// pair of `hashed` and `runtime`, so one input cannot have all the values.
fn full_def() -> TargetDef {
    let file = |p: &str| Content::FilePath(p.to_owned());
    let dir = |p: &str| Content::DirPath(p.to_owned());
    let glob = |p: &str| Content::Glob(p.to_owned());
    let staged = |runtime| {
        dep(
            "//a/b:d@k=v|g f",
            InputMode::Tool,
            &[
                ("note", "v"),
                (hdriver_support::stage::READ_ONLY_ANNOTATION, "true"),
                ("unpack_root", "tools"),
                (SOURCE_MAP_ANNOTATION, "true"),
                (TOOL_HINT_ANNOTATION, "declare it"),
            ],
            (true, runtime),
        )
    };
    let mut inputs = vec![staged(true), staged(false)];
    for input in &mut inputs {
        input.r#ref.filters = vec!["f".to_owned()];
        input.r#ref.output = Some("g".to_owned());
        input.dep_name = "lib".to_owned();
    }
    TargetDef {
        addr: parse_addr("//a/b:t@k=v").expect("an addr"),
        labels: vec!["l".to_owned()],
        raw_def: Arc::new(serde_json::json!({"cmd": "echo"})),
        inputs,
        outputs: vec![
            Output {
                group: String::new(),
                paths: vec![path(file("p/f"), CodegenMode::None, true)],
            },
            Output {
                group: "g".to_owned(),
                paths: vec![
                    path(dir("p/d"), CodegenMode::Copy, true),
                    path(glob("p/*.go"), CodegenMode::None, false),
                ],
            },
        ],
        failure_outputs: vec![FailureOutput {
            group: "r".to_owned(),
            paths: vec![file("p/r"), dir("p/s"), glob("p/*.png")],
        }],
        support_files: vec![path(file("s"), CodegenMode::None, true)],
        cache: CacheConfig {
            enabled: true,
            remote_enabled: true,
            history: 3,
            max_age_local: Some(MaxAgeLocal::from_millis(60_000).expect("an age")),
            dependents_key: DependentsKey::Hashin,
        },
        entrypoint: Some(Entrypoint::new(true, Workdir::Sandbox).with_pty()),
        pty: false,
        hash: vec![0xde, 0xad, 0],
        transparent: true,
        resources: Resources::try_from_pairs(texts(&[("cpu", "0.5"), ("memory", "2G")]))
            .expect("resources"),
        demand: Default::default(),
        timeout: Some(Timeout::from_millis(1000).expect("a timeout")),
        strict_references: true,
    }
}

/// Every kind of input that heph and its drivers make.
fn every_input() -> Vec<Input> {
    use hdriver_support::credential::CREDENTIAL_ANNOTATION as CREDENTIAL;
    use hdriver_support::scratch::SCRATCH_ANNOTATION as SCRATCH;
    use hdriver_support::stage::{
        READ_ONLY_ANNOTATION as READ_ONLY, STAGE_PER_FILE_ANNOTATION as PER_FILE,
    };
    let of = |notes: &[(&str, &str)], flags, origin| Input {
        origin,
        ..dep("//d:x", InputMode::Standard, notes, flags)
    };
    let all = (true, true);
    use InputOrigin as O;
    let mut inputs = vec![
        of(&[], all, O::Unspecified),
        of(&[("k", "v"), ("", "")], all, O::Deps),
        of(&[], (false, true), O::RuntimeDeps),
        of(&[], (true, false), O::HashDeps),
        of(&[], (true, false), O::Read),
        of(&[(READ_ONLY, "true")], all, O::Deps),
        of(&[(READ_ONLY, "false")], all, O::Deps),
        of(&[(READ_ONLY, "true"), (PER_FILE, "true")], all, O::Deps),
        of(&[("unpack_root", "dir_x")], all, O::Unspecified),
        of(&[(SOURCE_MAP_ANNOTATION, "true")], all, O::Deps),
        of(&[(SCRATCH, "true")], (false, false), O::Scratch),
        of(&[(CREDENTIAL, "true")], (false, false), O::Credentials),
        of(
            &[(crate::engine::deferred::DEFERRED_SRC_ANNOTATION, "")],
            all,
            O::Src,
        ),
        of(&[], (false, false), O::RuntimeRead),
        of(&[], (true, false), O::Runner),
        of(&[], all, O::Driver),
    ];
    inputs.extend(full_def().inputs);
    inputs
}

fn exec_spec(addr: &str, more: &[(&str, Value)]) -> TargetSpec {
    let mut config = HashMap::from([("run".to_owned(), s("true"))]);
    config.extend(more.iter().map(|(k, v)| (k.to_string(), v.clone())));
    TargetSpec {
        addr: parse_addr(addr).expect("an addr"),
        driver: "exec".to_owned(),
        config,
        ..Default::default()
    }
}

fn rich_sandbox() -> Sandbox {
    let env = |value, hash| Env {
        value,
        hash,
        append: false,
        append_prefix: String::new(),
    };
    let mut sandbox = Sandbox::default();
    sandbox.push_tool(Tool {
        r#ref: target("//t:t|g"),
        group: "tg".to_owned(),
        hash: true,
        id: "ti".to_owned(),
    });
    sandbox.push_dep(Dep {
        r#ref: target("//t:d|g"),
        mode: Mode::None,
        group: "dg".to_owned(),
        runtime: true,
        hash: true,
        id: "di".to_owned(),
    });
    sandbox.env = HashMap::from([
        (
            "LITERAL".to_owned(),
            env(EnvValue::Literal("l".to_owned()), true),
        ),
        // Cargo sets it for every test it runs, to `engine` on any machine, so its
        // value is in the def hash.
        ("CARGO_PKG_NAME".to_owned(), env(EnvValue::Pass, true)),
    ]);
    sandbox
}

/// A spec with every field set except templates, which only heph makes.
fn full_spec() -> TargetSpec {
    let config = [
        ("string", s("s")),
        ("bool", Value::Bool(true)),
        ("float", Value::Float(1.5)),
        ("int", Value::Int(-1)),
        ("uint", Value::Uint(1)),
        ("null", Value::Null()),
        ("map", Value::Map(HashMap::from([("k".to_owned(), s("v"))]))),
        ("list", Value::List(vec![s("v")])),
    ];
    let span = Span {
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 2,
    };
    TargetSpec {
        addr: parse_addr("//a/b:t@k=v").expect("an addr"),
        driver: "exec".to_owned(),
        config: config.map(|(k, v)| (k.to_owned(), v)).into(),
        labels: vec!["l".to_owned()],
        transitive: rich_sandbox(),
        approval: Approval {
            required: true,
            notice: vec!["n".to_owned()],
        },
        source: Some(SpecSource::checked("a/BUILD".into(), span).expect("a source")),
    }
}

fn template(text: &str) -> Value {
    Value::Template(Box::new(Template::of(text).expect("a template")))
}

/// One message with every field set, and the function that computes the key of
/// its content. `key` fails if the receiver refuses the message.
struct Root {
    message: &'static str,
    bytes: Vec<u8>,
    key: KeyOf,
}

type KeyOf = Box<dyn Fn(&[u8]) -> anyhow::Result<String>>;

fn roots() -> Vec<Root> {
    let keys = Arc::new(Keys::new());
    let from_provider = spec::target_spec_to_pb(&full_spec()).expect("goes out");
    let mut split = full_spec();
    split.config = HashMap::from([("t".to_owned(), template("a ${read://p:x} b"))]);
    let to_driver = spec::target_spec_to_pb_without_source(&split).expect("goes out");
    let meta = pb::TargetMeta {
        doc: pb::TargetDoc {
            text: Some("d".to_owned()),
            ..Default::default()
        }
        .into(),
        params: vec![pb::MetaParam {
            name: Some("x".to_owned()),
            default: Some("1".to_owned()),
            ..Default::default()
        }],
        attach: vec![pb::AttachEntry {
            files: vec!["a.go".to_owned()],
            ..Default::default()
        }],
        endpoints: vec![pb::EndpointDecl {
            name: Some("e".to_owned()),
            protocol: Some("tcp".to_owned()),
            port: Some(80),
            program_addr: Some("//p:p".to_owned()),
            ..Default::default()
        }],
        listed_args: vec!["v".to_owned()],
        ..Default::default()
    };
    let state = State {
        package: PkgBuf::from("a/b"),
        provider: "go".to_owned(),
        state: HashMap::from([("k".to_owned(), s("v"))]),
    };
    let files = run_files();
    vec![
        Root {
            message: "TargetDef",
            bytes: def::target_def_to_pb(&full_def())
                .expect("goes out")
                .encode_to_vec(),
            key: Box::new({
                let keys = Arc::clone(&keys);
                move |bytes| {
                    let def = def::target_def_from_pb(pb::TargetDef::decode_from_slice(bytes)?)?;
                    Ok(keys.of_def("exec", &def))
                }
            }),
        },
        // As a provider answers with it.
        Root {
            message: "TargetSpec",
            bytes: from_provider.encode_to_vec(),
            key: Box::new({
                let keys = Arc::clone(&keys);
                move |bytes| {
                    keys.of_spec(&spec::target_spec_from_pb(
                        pb::TargetSpec::decode_from_slice(bytes)?,
                    )?)
                }
            }),
        },
        // As a driver is sent it.
        Root {
            message: "TargetSpec",
            bytes: to_driver.encode_to_vec(),
            key: Box::new({
                let keys = Arc::clone(&keys);
                move |bytes| {
                    keys.of_spec(&spec::target_spec_from_pb_without_source(
                        pb::TargetSpec::decode_from_slice(bytes)?,
                    )?)
                }
            }),
        },
        Root {
            message: "TargetMeta",
            bytes: meta.encode_to_vec(),
            key: Box::new(key_of_params),
        },
        Root {
            message: "State",
            bytes: spec::state_to_pb(&state).expect("goes out").encode_to_vec(),
            key: Box::new(key_of_state),
        },
        Root {
            message: "RunReply",
            bytes: passed(&files).encode_to_vec(),
            key: Box::new({
                let keys = Arc::clone(&keys);
                move |bytes| {
                    // The files must exist for as long as keys are computed.
                    let _files = &files;
                    keys.of_run(bytes)
                }
            }),
        },
        Root {
            message: "RunReply",
            bytes: failed().encode_to_vec(),
            key: Box::new({
                let keys = Arc::clone(&keys);
                move |bytes| keys.of_run(bytes)
            }),
        },
        Root {
            message: "DeclaredTarget",
            bytes: declared_target().encode_to_vec(),
            key: Box::new(move |bytes| {
                let declared = pb::DeclaredTarget::decode_from_slice(bytes)?;
                let name = declared.name.clone().unwrap_or_default();
                let package = Called::new(pb::CallReply {
                    targets: vec![declared],
                    ..null_reply()
                })?;
                let (spec, meta) = package.target(&name)?;
                let schema = |_: &str| Some(driver().schema());
                match crate::engine::params::apply(spec, meta.as_deref(), "p", &[], schema) {
                    Ok(bound) => keys.of_spec(&bound),
                    Err(_refused) => Ok("never built".to_owned()),
                }
            }),
        },
        Root {
            message: "DeclaredState",
            bytes: pb::DeclaredState {
                provider: Some("go".to_owned()),
                state: [("k".to_owned(), text("v"))].into_iter().collect(),
                ..Default::default()
            }
            .encode_to_vec(),
            key: Box::new(|bytes| {
                let declared = pb::DeclaredState::decode_from_slice(bytes)?;
                let package = Called::new(pb::CallReply {
                    states: vec![declared],
                    ..null_reply()
                })?;
                let states = package.states()?;
                let [state] = &*states else {
                    anyhow::bail!("{} states", states.len());
                };
                Ok(made_from(state))
            }),
        },
    ]
}

// ---- What a run answers ----

/// The files that [`passed`] names, and the files that its changed paths name.
/// Each has its own content.
fn run_files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["file", "filex", "file1", "tar", "tarx", "tar1"] {
        let path = dir.path().join(name);
        if name.starts_with("file") {
            std::fs::write(&path, name).expect("write");
            continue;
        }
        let mut tar = hcore::hartifactcontent::tar::TarPacker::new();
        tar.create_raw(name.into(), "p/in_tar", false);
        tar.pack(std::fs::File::create(&path).expect("create"))
            .expect("pack");
    }
    dir
}

/// A run that passed, with an artifact of every form. No artifact gives its
/// hash: heph trusts a hash that the plugin gives and does not read the content.
fn passed(files: &tempfile::TempDir) -> pb::RunReply {
    use pb::output_artifact_ref::Content as Pb;
    let at = |name: &str| Some(files.path().join(name).to_str().expect("utf-8").to_owned());
    let artifact = |name: &str, content| pb::OutputArtifactRef {
        group: Some("g".to_owned()),
        name: Some(name.to_owned()),
        r#type: Some(pb::ArtifactType::Output.into()),
        content: Some(content),
        ..Default::default()
    };
    let output = pb::RunOutput {
        artifacts: vec![
            artifact(
                "f",
                Pb::from(pb::ContentFile {
                    source_path: at("file"),
                    out_path: Some("p/file".to_owned()),
                    ..Default::default()
                }),
            ),
            artifact(
                "r",
                Pb::from(pb::ContentRaw {
                    data: Some(b"raw".to_vec()),
                    path: Some("p/raw".to_owned()),
                    executable: Some(true),
                    ..Default::default()
                }),
            ),
            artifact("t", Pb::TarPath(at("tar").expect("a path"))),
        ],
        host_paths: vec!["/nix/store/a".to_owned()],
        ..Default::default()
    };
    pb::RunReply {
        outcome: Some(output.into()),
        ..Default::default()
    }
}

fn failed() -> pb::RunReply {
    let raw = pb::ContentRaw {
        data: Some(b"log".to_vec()),
        path: Some("log.txt".to_owned()),
        ..Default::default()
    };
    let failure = pb::RunFailure {
        error: pb::Error {
            frames: vec!["it failed".to_owned()],
            ..Default::default()
        }
        .into(),
        exit: pb::ExitStatus {
            status: Some(pb::exit_status::Status::Code(1)),
            ..Default::default()
        }
        .into(),
        artifacts: vec![pb::OutputArtifactRef {
            name: Some("log".to_owned()),
            r#type: Some(pb::ArtifactType::Log.into()),
            content: Some(raw.into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    pb::RunReply {
        outcome: Some(failure.into()),
        ..Default::default()
    }
}

// ---- What a function answers ----

fn text(text: &str) -> pb::Value {
    value::value_to_pb(&s(text), NONE).expect("goes out")
}

fn null_reply() -> pb::CallReply {
    let null = value::value_to_pb(&Value::Null(), NONE);
    pb::CallReply {
        value: null.expect("goes out").into(),
        ..Default::default()
    }
}

/// A target with every field set, the way a BUILD file would write it.
fn declared_target() -> pb::DeclaredTarget {
    let map = |of: Vec<(&str, Value)>| {
        Value::Map(of.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    };
    let transitive = map(vec![
        ("deps", map(vec![("g", Value::List(vec![s("//t:d")]))])),
        ("env", map(vec![("E", s("e"))])),
    ]);
    pb::DeclaredTarget {
        name: Some("t".to_owned()),
        driver: Some("exec".to_owned()),
        labels: vec!["l".to_owned()],
        transitive: value::value_to_pb(&transitive, NONE)
            .expect("goes out")
            .into(),
        approval: pb::Approval {
            required: Some(true),
            notice: vec!["n".to_owned()],
            ..Default::default()
        }
        .into(),
        config: [("run".to_owned(), text("echo ${param:x}"))]
            .into_iter()
            .collect(),
        doc: Some("d".to_owned()),
        params: vec![pb::MetaParam {
            name: Some("x".to_owned()),
            default: Some("1".to_owned()),
            ..Default::default()
        }],
        attach: vec![pb::AttachEntry {
            files: vec!["a.go".to_owned()],
            ..Default::default()
        }],
        endpoints: vec![pb::EndpointDecl {
            name: Some("e".to_owned()),
            protocol: Some("tcp".to_owned()),
            port: Some(80),
            program_addr: Some("//p:p".to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// The package `a/b`, as the provider of BUILD files reads it. Its BUILD file
/// only calls a function, whose answer is a given reply.
struct Called {
    provider: hplugin_buildfile::pluginbuildfile::Provider,
    _root: tempfile::TempDir,
}

/// A function that has its answer already. It gives it once: a package is
/// evaluated once.
struct Answer(std::sync::Mutex<Option<FnOutcome>>);

#[async_trait::async_trait]
impl PluginFn for Answer {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        let answer = self.0.lock().expect("lock").take();
        answer.context("called a second time")
    }
}

impl Called {
    fn new(reply: pb::CallReply) -> anyhow::Result<Self> {
        let outcome = function::outcome_from_pb(reply)?;
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("a/b"))?;
        std::fs::write(root.path().join("a/b/BUILD"), "heph.f.f()\n")?;
        let mut functions = FunctionRegistry::default();
        functions.insert(
            "f",
            vec![PluginFnDef {
                name: "f".to_owned(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::Any,
                },
                doc: String::new(),
                func: Arc::new(Answer(std::sync::Mutex::new(Some(outcome)))),
            }],
        )?;
        let _rt = crate::engine::test_rt_enter();
        let provider = hplugin_buildfile::pluginbuildfile::Provider::new(
            root.path().to_owned(),
            tokio::runtime::Handle::current(),
            FunctionSlot::new(),
        )
        .with_function_registry(Arc::new(functions));
        Ok(Self {
            provider,
            _root: root,
        })
    }

    fn target(&self, name: &str) -> anyhow::Result<(TargetSpec, Option<Arc<TargetMeta>>)> {
        let req = GetRequest {
            request_id: String::new(),
            addr: Addr::new(PkgBuf::from("a/b"), name.to_owned(), BTreeMap::new()),
            states: Vec::new(),
            executor: Arc::new(NoopExecutor),
        };
        let token = hcore::hasync::StdCancellationToken::new();
        let _rt = crate::engine::test_rt_enter();
        match futures::executor::block_on(self.provider.get(req, &token)) {
            Ok(got) => Ok((got.target_spec, got.meta)),
            Err(GetError::NotFound) => anyhow::bail!("{name} is not in the package"),
            Err(GetError::Other(e)) => Err(e),
        }
    }

    fn states(&self) -> anyhow::Result<Vec<State>> {
        let req = ProbeRequest {
            request_id: String::new(),
            package: PkgBuf::from("a/b"),
        };
        let token = hcore::hasync::StdCancellationToken::new();
        let _rt = crate::engine::test_rt_enter();
        Ok(futures::executor::block_on(self.provider.probe(req, &token))?.states)
    }
}

/// The def hash of a target whose option names the param `x`, after heph
/// replaced the name with the value. A target that heph refuses to bind has no
/// key and no result. This function gives that case a key of its own.
fn key_of_params(bytes: &[u8]) -> anyhow::Result<String> {
    let spec = exec_spec("//a:t", &[("run", s("echo ${param:x}"))]);
    let meta = pb::TargetMeta::decode_from_slice(bytes)?;
    let meta = spec::target_meta_from_pb(Some(meta), &spec.addr)?;
    let schema = |_: &str| Some(driver().schema());
    Ok(
        match crate::engine::params::apply(spec, meta.as_deref(), "p", &[], schema) {
            Ok(bound) => hex::encode(given(&bound.config)),
            Err(_refused) => "never built".to_owned(),
        },
    )
}

/// The def hash of a target that the provider `go` makes in `a/b`, from the
/// states that belong to `go` and to that package.
fn key_of_state(bytes: &[u8]) -> anyhow::Result<String> {
    let state = spec::state_from_pb(pb::State::decode_from_slice(bytes)?)?;
    Ok(made_from(&state))
}

fn made_from(state: &State) -> String {
    let its = state.package.as_str() == "a/b" && state.provider == "go";
    match its {
        true => hex::encode(given(&state.state)),
        false => "made without it".to_owned(),
    }
}

// ---- One change at a time ----

/// A message with one thing in it changed.
struct Change {
    /// The fields that hold the change, from the outermost: `TargetDef.inputs`,
    /// `Input.ref`, `TargetAddr.output`.
    fields: Vec<String>,
    /// How: an enum's new value by its name.
    how: String,
    message: DynamicMessage,
}

/// What a field's value becomes. `None`: the field is left out.
type NewValue = (Vec<String>, String, Option<Wire>);

fn name_of(message: &DynamicMessage) -> String {
    let pool = message.pool();
    let name = pool.message(message.message_index()).full_name();
    name.strip_prefix(PACKAGE).unwrap_or(name).to_owned()
}

/// Every change of one thing in `message`, however deep.
fn changes(message: &DynamicMessage) -> Vec<Change> {
    let pool = Arc::clone(message.pool());
    let of = name_of(message);
    let mut all = Vec::new();
    if of == "Template"
        && let Value::Template(t) = template("${src://p:y}")
    {
        // Its text and its parts have to agree, so they change together.
        all.push(Change {
            fields: vec!["Template.text".to_owned()],
            how: "another template".to_owned(),
            message: decode(
                &pool,
                "Template",
                &value::template_to_pb(&t).encode_to_vec(),
            ),
        });
    }
    let has = |name: &str| {
        let mut fields = pool.message(message.message_index()).fields().iter();
        fields.any(|f| f.name() == name && message.has(f))
    };
    if of == "RunReply" && has("output") {
        // Built by hand: the receiver refuses an empty failure, which has no
        // error.
        all.push(Change {
            fields: vec!["RunReply.failure".to_owned()],
            how: "a failed run".to_owned(),
            message: decode(&pool, "RunReply", &failed().encode_to_vec()),
        });
    }
    for field in pool.message(message.message_index()).fields() {
        let now = match message.has(field) {
            true => message.field_by_number(field.number()),
            false => None,
        };
        for (inside, how, value) in new_values(&pool, field.kind(), now) {
            let mut message = message.clone();
            match value {
                Some(value) => message.set(field, value),
                None => message.clear(field),
            }
            let mut fields = vec![format!("{of}.{}", field.name())];
            fields.extend(inside);
            all.push(Change {
                fields,
                how,
                message,
            });
        }
    }
    all
}

fn new_values(pool: &Arc<DescriptorPool>, kind: FieldKind, now: Option<&Wire>) -> Vec<NewValue> {
    let one = |how: &str, value| (Vec::new(), how.to_owned(), value);
    match (kind, now) {
        (FieldKind::Singular(kind), None) => first_values(pool, kind)
            .into_iter()
            .map(|(how, value)| one(&how, Some(value)))
            .collect(),
        (FieldKind::Singular(kind), Some(now)) => {
            let mut all = others(pool, kind, now);
            // A field with its default value means the same as a field that is
            // left out.
            let default = match now {
                Wire::Bool(b) => !b,
                Wire::String(s) => s.is_empty(),
                _ => false,
            };
            if !default {
                all.push(one("left out", None));
            }
            all
        }
        (FieldKind::List(kind), Some(Wire::List(items))) => {
            let mut all = vec![one(
                "one fewer",
                items
                    .split_last()
                    .map(|(_, rest)| Wire::List(rest.to_vec())),
            )];
            for (i, item) in items.iter().enumerate() {
                for (inside, how, value) in others(pool, kind, item) {
                    let value = value.map(|value| {
                        let mut items = items.clone();
                        items[i] = value;
                        Wire::List(items)
                    });
                    all.push((inside, format!("[{i}] {how}"), value));
                }
            }
            all
        }
        (FieldKind::Map { value: kind, .. }, Some(Wire::Map(map))) => {
            let mut all = Vec::new();
            for (key, value) in map.iter() {
                let rest = || {
                    let rest = map.iter().filter(|(k, _)| *k != key);
                    rest.map(|(k, v)| (k.clone(), v.clone()))
                };
                let with = |key: MapKey, value: &Wire| {
                    let entries = rest().chain([(key, value.clone())]).collect();
                    Some(Wire::Map(MapValue::from_entries(entries)))
                };
                let MapKey::String(name) = key else {
                    panic!("teach this test map keys of another type");
                };
                all.push(one(
                    &format!("without {name}"),
                    Some(Wire::Map(MapValue::from_entries(rest().collect()))),
                ));
                all.push(one(
                    &format!("{name} under another key"),
                    with(MapKey::String(format!("{name}x")), value),
                ));
                for (inside, how, value) in others(pool, kind, value) {
                    let value = value.and_then(|value| with(key.clone(), &value));
                    all.push((inside, format!("[{name}] {how}"), value));
                }
            }
            all
        }
        // An empty list or map has nothing to change. If it has a mark,
        // `never_tried` reports it.
        (FieldKind::List(_) | FieldKind::Map { .. }, _) => Vec::new(),
    }
}

/// What a value of this type can become, each always `Some`.
fn others(pool: &Arc<DescriptorPool>, kind: SingularKind, now: &Wire) -> Vec<NewValue> {
    let one = |how: &str, value| (Vec::new(), how.to_owned(), Some(value));
    match now {
        Wire::Bool(b) => vec![one("the other", Wire::Bool(!b))],
        Wire::I32(n) => vec![one("one more", Wire::I32(n + 1))],
        Wire::I64(n) => vec![one("one more", Wire::I64(n + 1))],
        Wire::U32(n) => vec![one("one more", Wire::U32(n + 1))],
        Wire::U64(n) => vec![one("one more", Wire::U64(n + 1))],
        Wire::F32(n) => vec![one("one more", Wire::F32(n + 1.0))],
        Wire::F64(n) => vec![one("one more", Wire::F64(n + 1.0))],
        Wire::String(s) => ["x", "1"]
            .map(|more| {
                one(
                    &format!("{more:?} added"),
                    Wire::String(format!("{s}{more}")),
                )
            })
            .into(),
        Wire::Bytes(b) => vec![one("a byte added", Wire::Bytes([&**b, b" "].concat()))],
        Wire::EnumNumber(_) => first_values(pool, kind)
            .into_iter()
            .filter(|(_, value)| value != now)
            .map(|(how, value)| one(&how, value))
            .collect(),
        Wire::Message(message) => changes(message)
            .into_iter()
            .map(|c| (c.fields, c.how, Some(Wire::Message(c.message))))
            .collect(),
        Wire::List(_) | Wire::Map(_) => panic!("a list in a list"),
    }
}

/// What a field that is not there, or an enum, can be set to.
fn first_values(pool: &Arc<DescriptorPool>, kind: SingularKind) -> Vec<(String, Wire)> {
    use buffa_descriptor::ScalarType as T;
    let set = |value| vec![("set".to_owned(), value)];
    match kind {
        SingularKind::Enum(of) => pool
            .enumeration(of)
            .values()
            .iter()
            .filter(|v| v.number() != 0)
            .map(|v| (v.name().to_owned(), Wire::EnumNumber(v.number())))
            .collect(),
        SingularKind::Message(of) => set(Wire::Message(DynamicMessage::new(Arc::clone(pool), of))),
        SingularKind::Scalar(T::String) => set(Wire::String("x".to_owned())),
        SingularKind::Scalar(T::Bytes) => set(Wire::Bytes(b"x".to_vec())),
        SingularKind::Scalar(T::Bool) => set(Wire::Bool(true)),
        SingularKind::Scalar(T::Double) => set(Wire::F64(1.0)),
        SingularKind::Scalar(T::Int32) => set(Wire::I32(1)),
        SingularKind::Scalar(T::Int64) => set(Wire::I64(1)),
        SingularKind::Scalar(T::Uint32) => set(Wire::U32(1)),
        SingularKind::Scalar(T::Uint64) => set(Wire::U64(1)),
        SingularKind::Scalar(other) => panic!("teach this test values of type {other:?}"),
    }
}

fn decode(pool: &Arc<DescriptorPool>, message: &str, bytes: &[u8]) -> DynamicMessage {
    let name = format!("{PACKAGE}{message}");
    let index = pool.message_index(&name).expect("a message of the schema");
    DynamicMessage::decode(Arc::clone(pool), index, bytes).expect("decodes")
}

// ---- Tests ----

/// A dependent's key holds the artifacts of a run sorted, so a plugin may list
/// them in any order.
#[test]
fn the_order_of_a_runs_artifacts_is_in_no_key() {
    let files = run_files();
    let keys = Keys::new();
    let reply = passed(&files);
    let mut turned = reply.clone();
    let Some(pb::run_reply::Outcome::Output(output)) = &mut turned.outcome else {
        panic!("it passed");
    };
    output.artifacts.reverse();
    let key = |reply: pb::RunReply| keys.of_run(&reply.encode_to_vec()).expect("a key");
    assert_eq!(key(reply), key(turned));
}

/// What was seen of one field.
#[derive(Default)]
struct Seen {
    /// Changes of the field itself, by whether the key moved.
    moved: BTreeSet<String>,
    unmoved: BTreeSet<String>,
    /// A change inside the message it holds was accepted, or moved the key.
    inside: bool,
    inside_moved: bool,
    refused: bool,
}

fn repo() -> PathBuf {
    FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn keyed_fields_move_the_key() {
    let schema = protogen::load(&repo()).expect("the schema");
    let marks = &schema.marks;
    let marked = |f: &String| marks.keyed.contains(f) || marks.not_keyed.contains(f);
    let pool = Arc::new(DescriptorPool::decode(&schema.set).expect("a pool"));

    let mut seen: BTreeMap<String, Seen> = BTreeMap::new();
    for root in roots() {
        let base = (root.key)(&root.bytes).expect("the unchanged message is taken");
        for change in changes(&decode(&pool, root.message, &root.bytes)) {
            // A field without a mark lies in a message that is only shown, and
            // counts as the field that holds it.
            let mut fields: Vec<String> = change.fields.into_iter().filter(marked).collect();
            let mut field = fields.pop().expect("a marked field");
            // A field is keyed only if the field that holds it is. For
            // example, what a failed run keeps is an artifact, but in no key.
            if marks.keyed.contains(&field)
                && let Some(at) = fields.iter().position(|f| marks.not_keyed.contains(f))
            {
                field = fields.swap_remove(at);
                fields.truncate(at);
            }
            let key = (root.key)(&change.message.encode_to_vec());
            let of = seen.entry(field).or_default();
            let Ok(key) = key else {
                of.refused = true;
                continue;
            };
            let moved = key != base;
            match moved {
                true => of.moved.insert(change.how),
                false => of.unmoved.insert(change.how),
            };
            for around in fields {
                let around = seen.entry(around).or_default();
                around.inside = true;
                around.inside_moved |= moved;
            }
        }
    }

    let mut wrong = Vec::new();
    let nothing = Seen::default();
    for field in marks.keyed.union(&marks.not_keyed) {
        let of = seen.get(field).unwrap_or(&nothing);
        let tried = !of.moved.is_empty() || !of.unmoved.is_empty() || of.inside;
        if REFUSED_ALONE.iter().any(|(f, _)| f == field) {
            if tried || !of.refused {
                wrong.push(format!("{field} is not refused when it changes alone"));
            }
            continue;
        }
        if !tried {
            wrong.push(format!(
                "{field} was never changed in a message that is taken"
            ));
            continue;
        }
        if marks.not_keyed.contains(field) {
            if !of.moved.is_empty() {
                wrong.push(format!("{field} is `not_keyed` and moves: {:?}", of.moved));
            }
            continue;
        }
        let Some(exception) = IN_NO_KEY.iter().find(|e| e.field == field) else {
            if !of.unmoved.is_empty() {
                wrong.push(format!("{field} is `keyed` and stays: {:?}", of.unmoved));
            } else if of.moved.is_empty() && !of.inside_moved {
                wrong.push(format!(
                    "{field} is `keyed` and nothing in it moves the key"
                ));
            }
            continue;
        };
        // By the enum value alone: in a list, `how` begins with the place.
        let values = |set: &BTreeSet<String>| -> BTreeSet<String> {
            let last = |how: &String| how.rsplit(' ').next().unwrap_or(how).to_owned();
            set.iter().map(last).collect()
        };
        let holds = match exception.only {
            None => of.moved.is_empty() && !of.unmoved.is_empty(),
            Some(only) => {
                let only: BTreeSet<String> = only.iter().map(|v| v.to_string()).collect();
                values(&of.unmoved) == only && values(&of.moved).is_disjoint(&only)
            }
        };
        if !holds {
            wrong.push(format!(
                "the exception for {field} no longer holds: moved by {:?}, not by {:?}. It \
                 said: {}",
                of.moved, of.unmoved, exception.why
            ));
        }
    }
    let excepted = IN_NO_KEY.iter().map(|e| e.field);
    for field in excepted.filter(|f| !marks.keyed.contains(*f)) {
        wrong.push(format!(
            "{field} has an exception and is not marked `keyed`"
        ));
    }
    for (field, why) in REFUSED_ALONE {
        if !marked(&field.to_string()) {
            wrong.push(format!("{field} is no marked field ({why})"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A short digest of a text of [`Keys`], long enough to distinguish the texts.
fn shortened(key: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(key);
    hex::encode(digest.first_chunk::<8>().expect("it is longer"))
}

/// The keys in [`a_def_that_crosses_keeps_its_keys`], in the order of its defs.
/// They are of the key format `k4`. One that differs is a miss in every cache.
const DEF_KEYS: [&str; 22] = [
    "53a157b3e02c99e6", // The empty def.
    "880d3146bcd8673c",
    "eb75251c2d3a27d5",
    "0651bd476a2826e7",
    "f0039bb6d7b75fd3", // From here on, each def has one input. This input has only an address.
    "eca827d0544bc474",
    "53a157b3e02c99e6", // Not hashed, so as the empty def.
    "621bb02bd0550edc", // Of `hash_deps`.
    "621bb02bd0550edc", // Of a `read`, which has the role of `hash_deps`.
    "550d5382a2848c8c",
    "f0039bb6d7b75fd3", // Staged as a copy, which is the default for an input.
    "0028f7b130659215",
    "07931c6050222c03",
    "909b47d36c6e983f",
    "53a157b3e02c99e6", // Not hashed.
    "53a157b3e02c99e6", // Not hashed.
    "6501366993eb08d4",
    "53a157b3e02c99e6", // Not hashed.
    "c5a4875828f717b7", // The runner: a role of its own, not that of `hash_deps`.
    "acc2a35ba72a8091", // The driver's own: a role of its own, not that of an input without a role.
    "818a349e8d529a83",
    "3c0d315a6a7b2326",
];

/// The keys in [`a_spec_that_crosses_keeps_its_def_hash`]. The def hash is the
/// `exec` driver's, so a change to that hash or to `COREUTILS_VERSION` moves
/// them.
const SPEC_KEYS: [&str; 3] = ["a0452cead237b00a", "3fe2712d6277d76d", "52bd6addbafd2ab3"];

/// The keys of a def that crossed the protocol are the keys of the original
/// def, and both are the keys recorded in [`DEF_KEYS`].
#[test]
fn a_def_that_crosses_keeps_its_keys() {
    let keys = Keys::new();
    let empty = TargetDef {
        addr: parse_addr("//:t").expect("an addr"),
        hash: b"h".to_vec(),
        ..Default::default()
    };
    let hashout = TargetDef {
        cache: CacheConfig::on(true),
        ..full_def()
    };
    let alone = every_input().into_iter().map(|input| TargetDef {
        inputs: vec![input],
        ..empty.clone()
    });
    let together = TargetDef {
        inputs: every_input(),
        ..full_def()
    };
    let (mut distinct, mut short) = (BTreeSet::new(), Vec::new());
    for def in [empty.clone(), full_def(), hashout, together]
        .into_iter()
        .chain(alone)
    {
        let key = keys.of_def("exec", &def);
        let sent = def::target_def_to_pb(&def).expect("goes out");
        let sent = pb::TargetDef::decode_from_slice(&sent.encode_to_vec()).expect("decodes");
        let new = def::target_def_from_pb(sent).expect("comes back");
        let notes = || Vec::from_iter(def.inputs.iter().map(|i| &i.annotations));
        assert_eq!(keys.of_def("exec", &new), key, "{:?}", notes());
        let names = |def: &TargetDef| Vec::from_iter(def.inputs.iter().map(|i| i.dep_name.clone()));
        assert_eq!(names(&new), names(&def));
        // No key has the name of an input.
        let mut unnamed = def.clone();
        for input in &mut unnamed.inputs {
            input.dep_name.clear();
        }
        assert_eq!(keys.of_def("exec", &unnamed), key, "{:?}", notes());
        short.push(shortened(&key));
        distinct.insert(key);
    }
    // 16 keys are different: the first 4, and 12 of the defs with one input.
    // The others are equal on purpose. An input that is not hashed adds nothing
    // to the empty def, `hash_deps` and `read` have one role, and an input
    // without a staging is COPIED. [`DEF_KEYS`] says which is which.
    assert_eq!(distinct.len(), 16, "{distinct:#?}");
    assert_eq!(short, DEF_KEYS, "{distinct:#?}");
}

/// The `exec` driver gives a spec the same def hash whether it crossed the
/// protocol or not. The same holds for a consumer of what the spec passes on.
#[test]
fn a_spec_that_crosses_keeps_its_def_hash() {
    let keys = Keys::new();
    let full = exec_spec(
        "//a/b:t@k=v",
        &[
            ("run", template("echo ${read://p:x}")),
            (
                "deps",
                Value::Map(HashMap::from([("g".to_owned(), s("//d:x"))])),
            ),
            ("tools", Value::List(vec![s("//d:t")])),
            ("env", Value::Map(HashMap::from([("K".to_owned(), s("v"))]))),
            ("out", Value::Map(HashMap::from([("o".to_owned(), s("f"))]))),
        ],
    );
    let passes_on = TargetSpec {
        transitive: rich_sandbox(),
        ..full.clone()
    };
    let specs = [full, passes_on, exec_spec("//:t", &[])];
    let (mut short, mut whole_keys) = (Vec::new(), Vec::new());
    for spec in specs {
        let sent = spec::target_spec_to_pb_without_source(&spec).expect("goes out");
        let sent = pb::TargetSpec::decode_from_slice(&sent.encode_to_vec()).expect("decodes");
        let new = spec::target_spec_from_pb_without_source(sent).expect("comes back");
        let key = |spec: &TargetSpec| {
            let def = exec(spec).expect("parses");
            let own = keys.of_def("exec", &def);
            let whole = keys.of_spec(spec).expect("a key");
            format!("{} {own} {whole}", hex::encode(def.hash))
        };
        let as_it_is = key(&spec);
        assert_eq!(key(&new), as_it_is);
        short.push(shortened(&as_it_is));
        whole_keys.push(as_it_is);
    }
    assert_eq!(short, SPEC_KEYS, "{whole_keys:#?}");
}

/// `convert` has its own copies of the names of heph's annotations, and turns
/// each annotation into a field. Each copy must be the name that heph reads.
#[test]
fn the_converter_knows_hephs_annotations_by_their_names() {
    for from in every_input() {
        let sent = input::input_to_pb(&from).expect("goes out");
        let left: Vec<_> = sent.annotations.keys().collect();
        let own: Vec<_> = from
            .annotations
            .keys()
            .filter(|k| matches!(k.as_str(), "k" | "" | "note"))
            .collect();
        assert_eq!(left, own);
    }
}
