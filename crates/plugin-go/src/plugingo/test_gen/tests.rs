//! `test_gen` through the provider's own `list` and `get`, over an executor
//! that serves a fixed `_golist` and counts how often it is asked.

use super::*;
use crate::plugingo::pkg_analysis::{GoPackage, encode_go_package};
use crate::plugingo::{Config, Provider, WalkIgnore};
use futures::future::BoxFuture;
use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::parse_strings;
use hmodel::htmatcher::Matcher;
use hplugin::eresult::{ArtifactMeta, EResult};
use hplugin::provider::{
    GetError, GetRequest, GetResponse, ListRequest, ListResponse, Provider as _, TargetSpec,
};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const PKG: &str = "render";

// ---- values and states ----

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn list(items: &[&str]) -> Value {
    Value::List(items.iter().map(|i| s(i)).collect())
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    )
}

fn state(pkg: &str, entries: &[(&str, Value)]) -> State {
    State {
        package: PkgBuf::from(pkg),
        provider: "go".to_string(),
        state: entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    }
}

/// `provider_state(provider = "go", test = {"gen": <value>})` in `pkg`.
fn gen_state(pkg: &str, value: Value) -> State {
    state(pkg, &[("test", map(&[("gen", value)]))])
}

fn recursive(mut s: State) -> State {
    s.state.insert("recursive".to_string(), Value::Bool(true));
    s
}

fn out(patterns: &[&str]) -> Value {
    map(&[("out", list(patterns))])
}

fn golden() -> Value {
    map(&[
        ("out", list(&["testdata/*.golden"])),
        ("env", map(&[("UPDATE_GOLDEN", s("1"))])),
    ])
}

fn here() -> Value {
    map(&[
        ("goos", s(&current_goos())),
        ("goarch", s(&current_goarch())),
    ])
}

fn elsewhere() -> Value {
    map(&[("goos", s("plan9")), ("goarch", s("mips"))])
}

fn variants(entries: &[(&str, Value)]) -> State {
    state("", &[("variants", map(entries))])
}

fn host() -> State {
    variants(&[("host", here())])
}

// ---- provider ----

struct Artifact(Vec<u8>);

impl Content for Artifact {
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        Ok(Box::new(Cursor::new(self.0.clone())))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(std::iter::once(Ok(WalkEntry {
            path: PathBuf::from("package.bin"),
            kind: WalkEntryKind::File {
                size: self.0.len() as u64,
                data: Box::new(Cursor::new(self.0.clone())),
                x: false,
            },
        }))))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok("hashout".to_string())
    }
}

/// Serves `package` for every `_golist`, and `declared` as the states of the
/// whole workspace.
struct Executor {
    package: GoPackage,
    golists: Arc<AtomicUsize>,
    reads: Reads,
    declared: Vec<State>,
}

/// The packages whose states were asked for, as `at <pkg>` or `under <pkg>`.
type Reads = Arc<Mutex<Vec<String>>>;

impl ProviderExecutor for Executor {
    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async move {
            ensure!(addr.name == "_golist", "unexpected {}", addr.format());
            self.golists.fetch_add(1, Ordering::Relaxed);
            let bytes = encode_go_package(&self.package)?;
            Ok(Arc::new(EResult {
                artifacts_meta: vec![ArtifactMeta::opaque("hashout")].into(),
                artifacts: vec![Arc::new(Artifact(bytes)) as Arc<dyn Content>],
                support_artifacts: vec![],
            }))
        })
    }

    fn query<'a>(
        &'a self,
        _m: &'a Matcher,
        _skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async { bail!("no query expected") })
    }

    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        let read = format!("under {}", prefix.as_str());
        self.reads.lock().expect("reads").push(read);
        let mut states = self.declared.clone();
        states.retain(|s| is_below(s.package.as_str(), prefix.as_str()));
        Box::pin(async move { Ok(states) })
    }

    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        let read = format!("at {}", pkg.as_str());
        self.reads.lock().expect("reads").push(read);
        let states = hplugin::provider::states_declared_at(self.declared.clone(), pkg);
        Box::pin(async move { Ok(states) })
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    provider: Provider,
    package: GoPackage,
    golists: Arc<AtomicUsize>,
    reads: Reads,
    pkg: String,
}

impl Fixture {
    /// Package `pkg` with these test files, as `go list` reports them.
    fn in_package(pkg: &str, test: &[&str], xtest: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("go.mod"), "module example.com/m\ngo 1.22\n")
            .expect("go.mod");
        std::fs::create_dir_all(dir.path().join(pkg)).expect("package dir");
        std::fs::write(dir.path().join(pkg).join("a.go"), "package a\n").expect("a.go");
        let mut walks = WalkIgnore::default();
        walks.dir_prefixes = vec![".heph".to_string()];
        let config = Config::default().with_skip(&walks, &[]).expect("config");
        let runtime = tokio::runtime::Handle::current();
        let provider =
            Provider::with_config(dir.path().to_path_buf(), config, runtime).expect("provider");
        let owned = |files: &[&str]| files.iter().map(|f| (*f).to_string()).collect();
        Self {
            package: GoPackage {
                import_path: format!("example.com/m/{pkg}"),
                dir: Some(dir.path().join(pkg).to_string_lossy().into_owned()),
                name: Some("a".to_string()),
                go_files: vec!["a.go".to_string()],
                test_go_files: owned(test),
                xtest_go_files: owned(xtest),
                ..Default::default()
            },
            dir,
            provider,
            golists: Arc::default(),
            reads: Reads::default(),
            pkg: pkg.to_string(),
        }
    }

    fn new(test: &[&str], xtest: &[&str]) -> Self {
        Self::in_package(PKG, test, xtest)
    }

    fn internal() -> Self {
        Self::new(&["a_test.go"], &[])
    }

    fn executor(&self, states: &[State]) -> Arc<dyn ProviderExecutor> {
        Arc::new(Executor {
            package: self.package.clone(),
            golists: Arc::clone(&self.golists),
            reads: Arc::clone(&self.reads),
            declared: states.to_vec(),
        })
    }

    fn golists(&self) -> usize {
        self.golists.load(Ordering::Relaxed)
    }

    /// The states an engine hands a request: those of the package's ancestry.
    fn ancestry(&self, states: &[State]) -> Vec<State> {
        states
            .iter()
            .filter(|s| is_below(&self.pkg, s.package.as_str()))
            .cloned()
            .collect()
    }

    async fn get_addr(&self, addr: Addr, states: &[State]) -> Result<GetResponse, GetError> {
        let req = GetRequest {
            request_id: "test".to_string(),
            addr,
            states: self.ancestry(states),
            executor: self.executor(states),
        };
        self.provider.get(req, &StdCancellationToken::new()).await
    }

    fn addr(&self, target: &str) -> Addr {
        let (name, args) = match target.split_once("@v=") {
            Some((name, v)) => (name, BTreeMap::from([("v".to_string(), v.to_string())])),
            None => (target, BTreeMap::new()),
        };
        Addr::new(PkgBuf::from(self.pkg.as_str()), name.to_string(), args)
    }

    /// `target` is a name, or `name@v=variant`.
    async fn get(&self, target: &str, states: &[State]) -> Result<GetResponse, GetError> {
        self.get_addr(self.addr(target), states).await
    }

    async fn spec(&self, target: &str, states: &[State]) -> TargetSpec {
        self.get(target, states).await.expect(target).target_spec
    }

    async fn error(&self, target: &str, states: &[State]) -> String {
        match self.get(target, states).await {
            Err(GetError::Other(e)) => format!("{e:#}"),
            Err(GetError::NotFound) => panic!("{target} is not found, not an error"),
            Ok(r) => panic!("{target} resolved: {:?}", r.target_spec.config),
        }
    }

    async fn missing(&self, target: &str, states: &[State]) -> bool {
        matches!(self.get(target, states).await, Err(GetError::NotFound))
    }

    async fn listed(&self, states: &[State]) -> Vec<ListResponse> {
        let req = ListRequest {
            request_id: "test".to_string(),
            package: PkgBuf::from(self.pkg.as_str()),
            states: self.ancestry(states),
            executor: self.executor(states),
        };
        self.provider
            .list(req, &StdCancellationToken::new())
            .await
            .expect("list")
            .collect::<anyhow::Result<Vec<_>>>()
            .expect("entries")
    }

    /// The `test_gen` entries `list` emits, `name` or `name@v=variant`.
    async fn listed_gen(&self, states: &[State]) -> Vec<String> {
        let mut out: Vec<String> = self
            .listed(states)
            .await
            .into_iter()
            .filter(|r| r.addr.name.contains("test_gen"))
            .map(|r| match r.addr.args.get("v") {
                Some(v) => format!("{}@v={v}", r.addr.name),
                None => r.addr.name.clone(),
            })
            .collect();
        out.sort();
        out
    }
}

fn strings(v: &Value) -> Vec<String> {
    parse_strings(v).expect("strings")
}

fn field(spec: &TargetSpec, key: &str) -> Value {
    spec.config.get(key).cloned().unwrap_or(Value::Null())
}

fn group(spec: &TargetSpec, key: &str, group: &str) -> Vec<String> {
    match field(spec, key) {
        Value::Map(m) => m.get(group).map(strings).unwrap_or_default(),
        other => panic!("`{key}` is {other:?}"),
    }
}

fn env(spec: &TargetSpec, key: &str) -> BTreeMap<String, String> {
    as_written(BTreeMap::from_spec_value(&field(spec, key)).expect(key)).collect()
}

fn pairs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

// ---- the target ----

/// `test = {…}` with every knob a run has, and `extra`.
fn every_knob(extra: &[(&str, Value)]) -> State {
    let mut entries = vec![
        ("env", map(&[("A", s("env")), ("B", s("env"))])),
        (
            "runtime_env",
            map(&[("B", s("runtime")), ("R", s("runtime"))]),
        ),
        ("pass_env", list(&["B", "HOST"])),
        ("runtime_pass_env", list(&["*"])),
        ("pre_run", list(&["echo hi"])),
        ("runner", s("//tools:runner")),
        ("resources", map(&[("cpu", Value::Int(2))])),
    ];
    entries.extend(extra.iter().cloned());
    state(PKG, &[("test", map(&entries))])
}

#[tokio::test]
async fn gen_state_does_not_change_test_specs() {
    let f = Fixture::new(&["a_test.go"], &["b_test.go"]);
    let broken = map(&[("outs", Value::Int(3))]);
    for value in [golden(), out(&["../x"]), broken, Value::Int(1)] {
        for knobs in [true, false] {
            let with = |extra: &[(&str, Value)]| {
                if knobs {
                    every_knob(extra)
                } else {
                    state(PKG, &[("test", map(extra))])
                }
            };
            let plain = [host(), with(&[])];
            let states = [host(), with(&[("gen", value.clone())])];
            for name in ["test", "xtest", "test_race"] {
                let target = format!("{name}@v=host");
                let a = f.spec(&target, &plain).await;
                let b = f.spec(&target, &states).await;
                assert_eq!(a.config, b.config, "{target}");
                assert_eq!((a.driver, a.labels), (b.driver, b.labels), "{target}");
            }
        }
    }
}

#[tokio::test]
async fn test_gen_spec_matches_test() {
    let f = Fixture::internal();
    let mine = map(&[
        ("out", list(&["testdata/*.golden"])),
        ("env", map(&[("B", s("gen")), ("UPDATE_GOLDEN", s("1"))])),
    ]);
    let states = [host(), every_knob(&[("gen", mine)])];
    let test = f.spec("test@v=host", &states).await;
    let got = f.spec("test_gen", &states).await;

    for key in ["runner", "resources", "runtime_pass_env"] {
        assert!(test.config.contains_key(key), "{key}");
        assert_eq!(field(&test, key), field(&got, key), "{key}");
    }
    // The host's `B` would be hashed and then replaced by `gen.env`'s.
    assert_eq!(strings(&field(&test, "pass_env")), ["B", "HOST"]);
    assert_eq!(strings(&field(&got, "pass_env")), ["HOST"]);
    for g in ["bin", "data"] {
        assert!(!group(&test, "deps", g).is_empty(), "{g}");
        assert_eq!(group(&test, "deps", g), group(&got, "deps", g), "{g}");
    }
    assert_eq!(
        group(&got, "deps", "gen"),
        ["//@heph/introspect:outputs".to_string()]
    );
    // `gen.env` is in both maps, over the package's own. `plugin-exec`'s
    // `gen_env_wins_and_is_hashed` has the rest: such a value is in the key, and
    // wins over whatever the host passes.
    assert_eq!(
        env(&got, "env"),
        pairs(&[("A", "env"), ("B", "gen"), ("UPDATE_GOLDEN", "1")])
    );
    assert_eq!(
        env(&got, "runtime_env"),
        pairs(&[("B", "gen"), ("R", "runtime"), ("UPDATE_GOLDEN", "1")])
    );
    assert_eq!(
        strings(&field(&got, "run")),
        ["echo hi", "mkdir -p testdata", "./test_binary -test.v"]
    );
    assert_eq!(group(&got, "out", "gen"), ["testdata/*.golden"]);
    assert_eq!(field(&got, "codegen"), s("in_place"));
}

#[tokio::test]
async fn gen_without_env_is_allowed() {
    let f = Fixture::internal();
    let states = [host(), gen_state(PKG, out(&["testdata/*.golden"]))];
    let resp = f.get("test_gen", &states).await.expect("resolves");
    assert!(!resp.target_spec.config.contains_key("env"));
    assert!(!resp.target_spec.config.contains_key("runtime_env"));
    let doc = |r: &GetResponse| {
        let meta = r.meta.as_ref().expect("meta");
        meta.doc.as_ref().expect("doc").title().to_string()
    };
    assert_eq!(doc(&resp), "writes testdata/*.golden; gen.env: none");

    let resp = f
        .get("test_gen", &[host(), gen_state(PKG, golden())])
        .await
        .expect("resolves");
    assert_eq!(
        doc(&resp),
        "writes testdata/*.golden; gen.env: UPDATE_GOLDEN"
    );
}

/// `gen.env` takes a deferred value, as `test.env` does.
#[tokio::test]
async fn gen_env_takes_a_reference() {
    let read = "${read://tools:version}";
    let env_and_out = map(&[
        ("env", map(&[("V", s(read))])),
        ("out", list(&["testdata/*.golden"])),
    ]);
    let per_variant = map(&[("variants", map(&[("host", env_and_out.clone())]))]);
    for (at, written) in [("gen", env_and_out), ("gen.variants.host", per_variant)] {
        let run = match gen_of(&[gen_state(PKG, written)], PKG, &[]).expect(at) {
            Some(Gen::Shared(run)) => run,
            Some(Gen::PerVariant(mut runs)) => runs.remove("host").expect("host"),
            None => panic!("{at}: no `gen`"),
        };
        assert_eq!(run.env, pairs(&[("V", read)]), "{at}");
    }
}

#[tokio::test]
async fn test_gen_listed_facts() {
    let f = Fixture::internal();
    let states = [host(), gen_state(PKG, golden())];
    let spec = f.spec("test_gen", &states).await;
    let entry = f
        .listed(&states)
        .await
        .into_iter()
        .find(|r| r.addr.name == TEST_GEN)
        .expect("listed");
    assert_eq!(entry.addr, spec.addr);
    assert_eq!(spec.labels, ["test-gen"]);
    let want = hplugin::provider::ListedFacts::default()
        .with_labels(spec.labels.iter().map(String::as_str))
        .with_attach_hint(std::iter::empty::<&str>())
        .with_family(false)
        .with_driver(spec.driver.as_str())
        .with_has_codegen(true)
        .with_has_copy(false);
    assert_eq!(entry.facts, want);
}

#[tokio::test]
async fn listing_test_gen_runs_no_go_list() {
    let f = Fixture::internal();
    let states = [host(), gen_state(PKG, golden())];
    assert_eq!(f.listed_gen(&states).await, ["test_gen"]);
    assert_eq!(f.golists(), 0);
}

#[tokio::test]
async fn no_gen_declines_before_go_list() {
    let f = Fixture::new(&["a_test.go"], &["b_test.go"]);
    let states = [host(), every_knob(&[])];
    for target in ["test_gen", "test_gen@v=host", "test_gen@v=nope"] {
        assert!(f.missing(target, &states).await, "{target}");
    }
    let renamed = Addr::new(
        PkgBuf::from(PKG),
        XTEST_BINARY_TARGET.to_string(),
        VariantRef::new("host", "").to_args(),
    );
    assert!(matches!(
        f.get_addr(renamed, &states).await,
        Err(GetError::NotFound)
    ));
    assert_eq!(f.golists(), 0);
}

#[tokio::test]
async fn no_gen_means_no_test_gen() {
    let f = Fixture::internal();
    let off = state(PKG, &[("test", Value::Bool(false))]);
    // One that is `recursive` above does not reach past `test = False` either.
    let above = recursive(gen_state("", golden()));
    // One that is not stays in its own package.
    let parent = gen_state("", golden());
    for states in [
        vec![host()],
        vec![host(), every_knob(&[])],
        vec![host(), above, off],
        vec![host(), parent],
    ] {
        assert!(f.listed_gen(&states).await.is_empty(), "{states:?}");
        assert!(f.missing("test_gen", &states).await, "{states:?}");
    }
    assert_eq!(f.golists(), 0);
}

#[tokio::test]
async fn gen_state_merges() {
    let shared = recursive(gen_state(
        "",
        map(&[
            ("env", map(&[("A", s("root")), ("B", s("root"))])),
            ("out", list(&["z/*.x"])),
        ]),
    ));
    let first = gen_state(
        PKG,
        map(&[
            ("env", map(&[("B", s("first")), ("C", s("first"))])),
            ("out", list(&["b/*.x", "./a//*.x"])),
        ]),
    );
    let second = gen_state(
        PKG,
        map(&[
            ("env", map(&[("C", s("second"))])),
            ("out", list(&["a/*.x"])),
        ]),
    );
    // Deeper first, to show that depth decides and not the order.
    let merged = gen_of(&[first, second, shared], PKG, &[]).expect("checks");
    let Some(Gen::Shared(run)) = merged else {
        panic!("{merged:?}");
    };
    assert_eq!(
        run.env,
        pairs(&[("A", "root"), ("B", "first"), ("C", "second")])
    );
    let texts: Vec<&str> = run.out.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, ["a/*.x", "b/*.x", "z/*.x"]);

    let per = |entries: &[(&str, Value)]| map(&[("variants", map(entries))]);
    let states = [
        recursive(gen_state("", map(&[("env", map(&[("A", s("shared"))]))]))),
        gen_state(
            PKG,
            per(&[(
                "oss",
                map(&[
                    ("out", list(&["oss/*.x"])),
                    ("env", map(&[("A", s("oss"))])),
                ]),
            )]),
        ),
        gen_state(
            PKG,
            per(&[
                (
                    "oss",
                    map(&[
                        ("out", list(&["oss/*.y"])),
                        ("env", map(&[("B", s("later"))])),
                    ]),
                ),
                ("ent", map(&[("out", list(&["ent/*.x"]))])),
            ]),
        ),
    ];
    let merged = gen_of(&states, PKG, &[]).expect("checks");
    let Some(Gen::PerVariant(runs)) = merged else {
        panic!("{merged:?}");
    };
    assert_eq!(runs["oss"].env, pairs(&[("A", "oss"), ("B", "later")]));
    assert_eq!(runs["oss"].out.len(), 2);
    assert_eq!(runs["ent"].env, pairs(&[("A", "shared")]));
}

#[tokio::test]
async fn test_gen_per_kind_of_test_files() {
    let states = [host(), gen_state(PKG, golden())];
    let args = VariantRef::new("host", "").to_args();
    let addr = |name: &str| Addr::new(PkgBuf::from(PKG), name.to_string(), args.clone());

    let spec = Fixture::internal().spec("test_gen", &states).await;
    assert_eq!(group(&spec, "deps", "bin"), [addr("build_test").format()]);

    let spec = Fixture::new(&[], &["b_test.go"])
        .spec("test_gen", &states)
        .await;
    assert_eq!(group(&spec, "deps", "bin"), [addr("build_xtest").format()]);
    assert_eq!(
        strings(&field(&spec, "run")).last().map(String::as_str),
        Some("./test_binary -test.v")
    );

    let both = Fixture::new(&["a_test.go"], &["b_test.go"]);
    let spec = both.spec("test_gen", &states).await;
    assert_eq!(
        group(&spec, "deps", "bin"),
        [
            addr("build_test").format(),
            addr(XTEST_BINARY_TARGET).format()
        ]
    );
    let run = strings(&field(&spec, "run"));
    assert!(
        run.contains(&"./xtest_binary -test.v || xrc=$?".to_string()),
        "{run:?}"
    );
    let renamed = both
        .get_addr(addr(XTEST_BINARY_TARGET), &states)
        .await
        .expect("resolves")
        .target_spec;
    assert_eq!(renamed.driver, "relocate");
    assert_eq!(field(&renamed, "dep"), s(&addr("build_xtest").format()));
    assert_eq!(field(&renamed, "rename"), s("render/xtest_binary"));
    assert!(
        !both
            .listed_gen(&states)
            .await
            .contains(&XTEST_BINARY_TARGET.to_string()),
        "the renamed binary is internal"
    );

    // The root package has no directory in front of the renamed file.
    let root = Fixture::in_package("", &["a_test.go"], &["b_test.go"]);
    let states = [host(), gen_state("", golden())];
    let renamed = Addr::new(PkgBuf::from(""), XTEST_BINARY_TARGET.to_string(), args);
    let spec = root.spec("test_gen", &states).await;
    assert!(group(&spec, "deps", "bin").contains(&renamed.format()));
    let renamed = root.get_addr(renamed, &states).await.expect("resolves");
    assert_eq!(field(&renamed.target_spec, "rename"), s("xtest_binary"));
}

#[tokio::test]
async fn no_test_files_means_no_test_gen() {
    let states = [host(), gen_state(PKG, golden())];
    assert!(Fixture::new(&[], &[]).missing("test_gen", &states).await);
}

#[tokio::test]
async fn test_gen_without_a_go_variant_is_an_error() {
    let f = Fixture::internal();
    let states = [gen_state(PKG, golden())];
    assert!(f.listed_gen(&states).await.is_empty());
    let err = f.error("test_gen", &states).await;
    assert!(err.contains("this package has none"), "{err}");
}

#[tokio::test]
async fn test_gen_uses_the_first_host_variant() {
    let f = Fixture::internal();
    let states = [
        variants(&[("a", elsewhere()), ("c", here()), ("b", here())]),
        gen_state(PKG, golden()),
    ];
    assert_eq!(f.listed_gen(&states).await, ["test_gen"]);
    let bin = |v: &str| {
        let args = VariantRef::new(v, "").to_args();
        Addr::new(PkgBuf::from(PKG), "build_test".to_string(), args).format()
    };
    let spec = f.spec("test_gen", &states).await;
    assert_eq!(group(&spec, "deps", "bin"), [bin("b")]);
    let spec = f.spec("test_gen@v=c", &states).await;
    assert_eq!(group(&spec, "deps", "bin"), [bin("c")]);
    let err = f.error("test_gen@v=nope", &states).await;
    assert!(err.contains("nope"), "{err}");
}

/// `oss` and `enterprise` here, `cross` on another platform.
fn per_variant() -> [State; 2] {
    let dir = |v: &str| out(&[&format!("testdata/{v}/*.golden")]);
    [
        variants(&[
            ("oss", here()),
            ("enterprise", here()),
            ("cross", elsewhere()),
            ("other", here()),
        ]),
        gen_state(
            PKG,
            map(&[(
                "variants",
                map(&[
                    ("oss", dir("oss")),
                    ("enterprise", dir("enterprise")),
                    ("cross", dir("cross")),
                ]),
            )]),
        ),
    ]
}

#[tokio::test]
async fn test_gen_per_variant_addresses() {
    let f = Fixture::internal();
    let states = per_variant();
    assert_eq!(
        f.listed_gen(&states).await,
        ["test_gen@v=enterprise", "test_gen@v=oss"]
    );
    for v in ["oss", "enterprise"] {
        let spec = f.spec(&format!("test_gen@v={v}"), &states).await;
        assert_eq!(
            group(&spec, "out", "gen"),
            [format!("testdata/{v}/*.golden")]
        );
    }
    let bare = f.error("test_gen", &states).await;
    assert_eq!(
        bare,
        "//render:test_gen: `gen` is declared per variant here.\nRun //render:test_gen@v=cross \
         (only on plan9/mips) or //render:test_gen@v=enterprise or //render:test_gen@v=oss."
    );
    let undeclared = f.error("test_gen@v=other", &states).await;
    assert!(
        undeclared.contains("does not declare `other`")
            && undeclared.contains("//render:test_gen@v=oss"),
        "{undeclared}"
    );
}

#[tokio::test]
async fn test_gen_for_another_platform_is_refused() {
    let f = Fixture::internal();
    let (os, arch) = (current_goos(), current_goarch());
    let want = |addr: &str| {
        format!(
            "{addr} runs plan9/mips binaries, and this machine is {os}/{arch}.\nRun it on \
             plan9/mips."
        )
    };
    let states = per_variant();
    assert_eq!(
        f.error("test_gen@v=cross", &states).await,
        want("//render:test_gen@v=cross")
    );
    let shared = [states[0].clone(), gen_state(PKG, golden())];
    assert_eq!(
        f.error("test_gen@v=cross", &shared).await,
        want("//render:test_gen@v=cross")
    );

    // No variant of the package runs here, in both forms.
    let only = variants(&[("cross", elsewhere())]);
    for declared in [
        golden(),
        map(&[("variants", map(&[("cross", out(&["testdata/*"]))]))]),
    ] {
        let states = [only.clone(), gen_state(PKG, declared)];
        assert_eq!(
            f.error("test_gen", &states).await,
            want("//render:test_gen")
        );
        assert!(f.listed_gen(&states).await.is_empty());
    }
}

/// The definition comes from the patterns, never from the tree.
#[tokio::test]
async fn test_gen_spec_ignores_existing_files() {
    let f = Fixture::internal();
    let states = [
        host(),
        gen_state(PKG, out(&["testdata/*.golden", "testdata/help.txt"])),
    ];
    let before = f.spec("test_gen", &states).await;
    let data = f.dir.path().join(PKG).join("testdata");
    std::fs::create_dir_all(&data).expect("testdata");
    std::fs::write(data.join("a.golden"), "a").expect("golden");
    std::fs::write(data.join("help.txt"), "a").expect("help");
    assert_eq!(before.config, f.spec("test_gen", &states).await.config);
}

#[tokio::test]
async fn a_bad_gen_is_listed() {
    let f = Fixture::internal();
    // Whether or not this machine has a variant to run it with.
    for v in [here(), elsewhere()] {
        for bad in [
            Value::Int(1),
            map(&[("outs", list(&["testdata/*"]))]),
            out(&["../x"]),
            map(&[("env", map(&[("A", s("1"))]))]),
        ] {
            let states = [variants(&[("v", v.clone())]), gen_state(PKG, bad)];
            assert_eq!(f.listed_gen(&states).await, ["test_gen"], "{states:?}");
            f.error("test_gen", &states).await;
        }
    }
    let states = [
        host(),
        gen_state(
            PKG,
            map(&[(
                "variants",
                map(&[("host", out(&["a/*"])), ("hsot", out(&["b/*"]))]),
            )]),
        ),
    ];
    assert_eq!(
        f.listed_gen(&states).await,
        ["test_gen@v=host", "test_gen@v=hsot"]
    );
    for target in ["test_gen@v=hsot", "test_gen@v=host", "test_gen"] {
        let err = f.error(target, &states).await;
        assert!(
            err.contains("names the variant `hsot`") && err.contains("available: [host]"),
            "{err}"
        );
    }
}

#[tokio::test]
async fn recursive_env_only_gen_is_a_default() {
    let f = Fixture::internal();
    let shared = recursive(gen_state(
        "",
        map(&[("env", map(&[("UPDATE_GOLDEN", s("1"))]))]),
    ));
    let alone = [host(), shared.clone()];
    assert!(f.listed_gen(&alone).await.is_empty());
    assert!(f.missing("test_gen", &alone).await);
    assert_eq!(f.golists(), 0);

    let used = [host(), shared.clone(), gen_state(PKG, out(&["testdata/*"]))];
    let spec = f.spec("test_gen", &used).await;
    assert_eq!(env(&spec, "env"), pairs(&[("UPDATE_GOLDEN", "1")]));

    // A package that says `gen` itself means to have a target.
    let empty = [host(), shared, gen_state(PKG, map(&[]))];
    assert_eq!(f.listed_gen(&empty).await, ["test_gen"]);
    let err = f.error("test_gen", &empty).await;
    assert!(err.contains("Set `gen.out`"), "{err}");
}

#[tokio::test]
async fn recursive_variant_without_out_is_a_default() {
    let f = Fixture::internal();
    let entry = |v: Value| map(&[("variants", map(&[("host", v)]))]);
    let shared = recursive(gen_state(
        "",
        entry(map(&[("env", map(&[("UPDATE_GOLDEN", s("1"))]))])),
    ));
    let alone = [host(), shared.clone()];
    assert!(f.listed_gen(&alone).await.is_empty());
    assert!(f.missing("test_gen@v=host", &alone).await);
    assert_eq!(f.golists(), 0);

    // Beside one that writes files, it is left out alone.
    let other = map(&[("variants", map(&[("other", out(&["testdata/*"]))]))]);
    let two = [
        variants(&[("host", here()), ("other", here())]),
        shared.clone(),
        recursive(gen_state("", other)),
    ];
    assert_eq!(f.listed_gen(&two).await, ["test_gen@v=other"]);

    let used = [host(), shared, gen_state(PKG, entry(out(&["testdata/*"])))];
    let spec = f.spec("test_gen@v=host", &used).await;
    assert_eq!(env(&spec, "env"), pairs(&[("UPDATE_GOLDEN", "1")]));
}

#[tokio::test]
async fn gen_turns_tests_back_on() {
    let f = Fixture::internal();
    let off = recursive(state("", &[("test", Value::Bool(false))]));
    let states = [host(), off, gen_state(PKG, golden())];
    assert_eq!(f.listed_gen(&states).await, ["test_gen"]);
    f.spec("test_gen", &states).await;
    f.spec("test@v=host", &states).await;
}

/// An arg that names nothing is not found, so `heph tool gc` can reclaim it.
#[tokio::test]
async fn test_gen_takes_no_other_arg() {
    let f = Fixture::internal();
    let states = [host(), gen_state(PKG, golden())];
    for arg in ["race", "vp", "goos"] {
        let args = BTreeMap::from([
            ("v".to_string(), "host".to_string()),
            (arg.to_string(), "1".to_string()),
        ]);
        let addr = Addr::new(PkgBuf::from(PKG), TEST_GEN.to_string(), args);
        assert!(
            matches!(f.get_addr(addr, &states).await, Err(GetError::NotFound)),
            "{arg}"
        );
    }
}

// ---- example 7, one per row ----

/// `test_gen` with this `gen` is an error holding every one of `says`.
async fn refused(value: Value, says: &[&str]) {
    let f = Fixture::internal();
    let err = f.error("test_gen", &[host(), gen_state(PKG, value)]).await;
    for part in says {
        assert!(err.contains(part), "{part:?} is not in: {err}");
    }
    assert!(err.contains("//render"), "{err}");
    assert_eq!(f.golists(), 0, "checked before `go list`: {err}");
}

#[tokio::test]
async fn test_gen_refuses_an_unknown_key() {
    let value = map(&[("outs", list(&["testdata/*"]))]);
    refused(value, &["`outs`", "valid options: out, env, variants)"]).await;
    let value = map(&[("variants", map(&[("host", map(&[("variants", map(&[]))]))]))]);
    let says = ["`variants`", "\"host\"", "valid options: out, env)"];
    refused(value, &says).await;
}

#[tokio::test]
async fn test_gen_refuses_a_value_of_the_wrong_type() {
    refused(Value::Int(1), &["expected a map"]).await;
    refused(out(&[]), &["`gen.out` is empty"]).await;
    for (key, bad) in [
        ("out", Value::Int(1)),
        ("out", map(&[])),
        ("env", list(&["A"])),
        ("env", map(&[("A", Value::Int(1))])),
        ("variants", list(&["host"])),
        ("variants", Value::Null()),
    ] {
        let at = format!("parse `{key}`");
        refused(map(&[(key, bad.clone())]), &[&at]).await;
        let value = map(&[("variants", map(&[("host", map(&[(key, bad)]))]))]);
        refused(value, &["`variants`", "\"host\"", &format!("`{key}`")]).await;
    }
    let value = map(&[("variants", map(&[("host", out(&[]))]))]);
    refused(value, &["`gen.variants.host.out` is empty"]).await;
}

#[tokio::test]
async fn test_gen_refuses_neither_out_nor_variants() {
    let says = ["Set `gen.out`, or `gen.variants.<name>.out`"];
    refused(map(&[]), &says).await;
    refused(map(&[("env", map(&[]))]), &says).await;
    refused(map(&[("variants", map(&[]))]), &["names no variant"]).await;
}

#[tokio::test]
async fn test_gen_refuses_both_out_and_variants() {
    let value = map(&[
        ("out", list(&["a/*"])),
        ("variants", map(&[("host", out(&["b/*"]))])),
    ]);
    refused(value, &["Move them into the variants"]).await;
}

#[tokio::test]
async fn test_gen_refuses_a_path_outside_the_package() {
    let value = out(&["../shared/*.golden"]);
    refused(value, &["../shared/*.golden", "package that owns them"]).await;
}

#[tokio::test]
async fn test_gen_refuses_alternatives() {
    refused(out(&["testdata/*.{golden,snap}"]), &["List each pattern"]).await;
}

#[tokio::test]
async fn test_gen_refuses_a_trailing_double_star() {
    refused(out(&["testdata/**"]), &["Write `testdata/**/*`"]).await;
}

#[tokio::test]
async fn test_gen_refuses_a_whole_directory() {
    refused(out(&["testdata/"]), &["Write `testdata/**/*`"]).await;
}

#[tokio::test]
async fn test_gen_refuses_the_test_binary() {
    for p in ["*", "test*", "xtest_binary"] {
        refused(out(&[p]), &["the test binary", "file extension"]).await;
    }
}

#[tokio::test]
async fn test_gen_refuses_the_packages_go_files() {
    for p in ["*.go", "render.go", "**/*_gen.go"] {
        refused(out(&[p]), &["own Go files", "`testdata`"]).await;
    }
}

/// heph says what its own directories are called, and no other name is refused.
#[tokio::test]
async fn test_gen_refuses_hephs_own_files() {
    for pattern in [".heph*.txt", ".heph3/x", "a/.heph*", "a/.heph/x"] {
        refused(out(&[pattern]), &["`gen.out`", "heph's own files"]).await;
        let states = [gen_state(PKG, out(&[pattern]))];
        gen_of(&states, PKG, &["heph-out".to_string()]).expect(pattern);
        let f = Fixture::internal();
        let listed = [variants(&[("v", elsewhere())]), states[0].clone()];
        assert_eq!(f.listed_gen(&listed).await, ["test_gen"], "{pattern}");
    }
    let value = map(&[("variants", map(&[("host", out(&["a/.heph"]))]))]);
    refused(value, &["`gen.variants.host.out`", "heph's own files"]).await;
}

#[tokio::test]
async fn test_gen_refuses_a_bad_variant() {
    let value = map(&[("variants", map(&[("hsot", out(&["a/*"]))]))]);
    refused(value, &["`hsot`", "available: [host]"]).await;
    let value = map(&[("variants", map(&[("host", map(&[]))]))]);
    refused(value, &["Set `gen.variants.host.out`"]).await;
}

#[tokio::test]
async fn test_gen_refuses_variants_in_one_directory() {
    let two = |a: &str, b: &str| map(&[("variants", map(&[("a", out(&[a])), ("b", out(&[b]))]))]);
    for (a, b) in [
        ("testdata/*.x", "testdata/*.y"),
        ("testdata/*", "testdata/sub/*"),
        ("testdata/OSS/*", "testdata/oss/*"),
        ("*.golden", "testdata/*"),
        ("testdata/*/a.x", "testdata/*/b.x"),
        ("testdata/a.x", "testdata/b.x"),
    ] {
        refused(two(a, b), &["its own directory"]).await;
    }
    // A shared prefix of a name is not a shared directory.
    gen_of(
        &[gen_state(PKG, two("testdata/os/*", "testdata/oss/*"))],
        PKG,
        &[],
    )
    .expect("two dirs");
}

#[tokio::test]
async fn test_gen_refuses_files_a_package_below_declares() {
    let f = Fixture::internal();
    let both = |mine: &str, pkg: &str, theirs: &str| {
        [
            host(),
            gen_state(PKG, out(&[mine])),
            gen_state(pkg, out(&[theirs])),
        ]
    };
    for (mine, pkg, theirs) in [
        ("**/*.golden", "render/svg", "*.golden"),
        ("testdata/*/*.golden", "render/testdata/a", "x*.golden"),
        ("testdata/a/x.golden", "render/testdata", "a/*.golden"),
        ("testdata/a/x.golden", "render/testdata/a", "x.golden"),
        ("*/*.golden", "render/svg", "[a-z].golden"),
        // Only the directories count, not the file names.
        ("**/*.golden", "render/svg", "*.json"),
        ("testdata/*.x", "render/testdata", "*.y"),
        // A wildcard directory reaches everything below, on either side.
        ("*/*.golden", "render/a/b", "*.golden"),
        ("testdata/a/b/*.x", "render/testdata", "*/*.x"),
        ("**/*.golden", "render/svg", "testdata/*.golden"),
        ("testdata/A/*.x", "render/testdata", "a/*.x"),
    ] {
        let err = f.error("test_gen", &both(mine, pkg, theirs)).await;
        assert!(
            err.contains(&format!("//{pkg}")) && err.contains("narrower pattern"),
            "{mine} over {pkg} {theirs}: {err}"
        );
    }
    for (mine, pkg, theirs) in [
        ("*.golden", "render/svg", "*.golden"),
        ("*.golden", "render/svg", "**/*.golden"),
        ("testdata/*.golden", "render/svg", "testdata/*.golden"),
        ("testdata/a/*.x", "render/testdata", "ab/**/*.x"),
        ("testdata/**/*.x", "render/svg", "*.x"),
        ("**/*.golden", "renderer", "*.golden"),
        // Broken, or off: that package's own business.
        ("**/*.golden", "render/svg", "../*.golden"),
    ] {
        f.spec("test_gen", &both(mine, pkg, theirs)).await;
    }
}

/// The states of a subtree cost evaluating every BUILD file in it.
#[tokio::test]
async fn the_overlap_check_reads_only_what_a_pattern_reaches() {
    for (pattern, want) in [
        ("*.golden", vec![]),
        ("testdata/*.golden", vec!["at render/testdata"]),
        ("testdata/**/*", vec!["under render/testdata"]),
    ] {
        let f = Fixture::internal();
        let states = [host(), gen_state(PKG, out(&[pattern]))];
        f.spec("test_gen", &states).await;
        assert_eq!(*f.reads.lock().expect("reads"), want, "{pattern}");
    }
}

// ---- patterns ----

#[test]
fn gen_out_patterns() {
    let accepted = [
        ("testdata/*.golden", "testdata/*.golden"),
        ("testdata/**/*", "testdata/**/*"),
        ("testdata/**/*.golden", "testdata/**/*.golden"),
        ("testdata/**/*.go", "testdata/**/*.go"),
        ("testdata/help.txt", "testdata/help.tx[t]"),
        ("./testdata/*.golden", "testdata/*.golden"),
        ("[a-z].golden", "[a-z].golden"),
        ("[!a]*.golden", "[!a]*.golden"),
        ("testdata/a b.txt", "testdata/a b.tx[t]"),
        ("testdata/né", "testdata/n[é]"),
        ("testdata/a!", "testdata/[a]!"),
        // A pattern, not a file name.
        ("testdata/help[1].txt", "testdata/help[1].txt"),
        ("help[1].txt", "help[1].txt"),
        ("testdata/.*", "testdata/.*"),
        // Not Go files: another ending, or not in the package's own directory.
        ("*.lego", "*.lego"),
        ("*.go.txt", "*.go.txt"),
        ("**/*.golden", "**/*.golden"),
        ("*/*.go", "*/*.go"),
        ("testdata/*", "testdata/*"),
        ("testdata/test_binary", "testdata/test_binar[y]"),
    ];
    for (raw, want) in accepted {
        let p = OutPattern::parse(raw, &[]).unwrap_or_else(|e| panic!("{raw}: {e:#}"));
        assert_eq!(p.output(), want, "{raw}");
    }
    // A plain name matches its own file and no other.
    let help = OutPattern::parse("testdata/help.txt", &[]).expect("help");
    let help = glob::Pattern::new(help.output()).expect("compiles");
    assert!(help.matches("testdata/help.txt"));
    assert!(!help.matches("testdata/help.txa") && !help.matches("testdata/help.tx[t]"));

    let count = |patterns: &[&str]| {
        let mut out = Patterns::new();
        let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_string()).collect();
        extend_out(&mut out, &patterns, "gen.out", &[]).expect("accepted");
        out.len()
    };
    assert_eq!(count(&["a/*.x", "a/*.x", "./a/*.x"]), 1);
    assert_eq!(count(&["a/*.x", "a/b*"]), 2);

    let refused = [
        "testdata/",
        "testdata/.",
        ".",
        "testdata/**",
        "a**",
        "**",
        "*",
        "**/*",
        "test*",
        "*_binary",
        "TEST_BINARY",
        "**/test_binary",
        "*.go",
        "*.GO",
        "**/a.go",
        // The text after the last wildcard could be the end of a `.go` name.
        "*.g[o]",
        "*o",
        "x?go",
        "[a-z].go",
        "*x.go",
        "*.[ch]",
        "help?",
        // A negated class matches in one case what it excludes in the other.
        "*[!A-Z]",
        "*.[!A-Z]o",
        "[!T]est_binary",
        "*.{golden,snap}",
        "a[b",
        "[a\\]b]",
        "\\*",
        "",
        "/abs/x",
        "../render/x",
        "a/../b",
        "a/../../b",
        // The collector would follow the first part to `..`.
        ".*/x.golden",
        ".[.]/x.golden",
        "a\nb",
        "--",
    ];
    for raw in refused {
        assert!(OutPattern::parse(raw, &[]).is_err(), "{raw:?} is accepted");
    }
}

/// Which check refuses a name decides what its author is told to do.
#[test]
fn each_refusal_gives_its_own_reason() {
    for (raw, says) in [
        ("[!A-Z]est_binary", "the test binary"),
        ("Test_Binar[Y]", "the test binary"),
        ("**/x?est_binary", "the test binary"),
        ("**/*.GO", "own Go files"),
        ("a[*]", "own Go files"),
        (".?/x.golden", "also matches `..`"),
        (".HEPH/x", "heph's own files"),
    ] {
        let err = OutPattern::parse(raw, &[".heph".to_string()]).expect_err(raw);
        assert!(format!("{err:#}").contains(says), "{raw}: {err:#}");
    }
}
