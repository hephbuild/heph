#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Attached targets: a target's `doc`, `params`, `attach` and `endpoints`, over the
//! real engine and BUILD files.
//!
//! What the engine does with params after `get` (I4): an address takes only
//! declared args, on every target, `${param:k}` is substituted only into deferrable
//! fields, and a value never re-enters templating. And what never reaches a
//! hash (I1): the metadata itself.

use crate::common::{Workspace, run_drain_events};
use hcore::events::CacheOutcomeKind;
use hcore::hmemoizer::downcast_chain_ref;
use heph::engine::event::BuildEventKind;
use heph::engine::fault_provider::{FaultProvider, Faults};
use heph::engine::{Engine, FamilyUnbound, ParamError};
use heph::htaddr::{Addr, ParamValueRule, parse_addr};
use heph::htmatcher::Matcher;
use hplugin::provider::{MetaDecl, TargetMeta};
use std::collections::BTreeMap;
use std::sync::Arc;

async fn def_hash(e: &Arc<Engine>, addr: &Addr) -> anyhow::Result<String> {
    let def = Arc::clone(e).get_def(e.new_state(), addr).await?;
    Ok(String::from_utf8(def.target_def.hash.clone())?)
}

async fn def_hash_of(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    def_hash(e, &parse_addr(addr)?).await
}

/// The config value `key` of `addr`'s resolved spec.
async fn config_of(
    e: &Arc<Engine>,
    addr: &Addr,
    key: &str,
) -> anyhow::Result<Option<hcore::htvalue::Value>> {
    let spec = Arc::clone(e).get_spec(e.new_state(), addr).await?;
    Ok(spec.config.get(key).cloned())
}

/// The typed refusal behind `err`, whatever wraps it.
fn param_error(err: &anyhow::Error) -> &ParamError {
    downcast_chain_ref::<ParamError>(err).unwrap_or_else(|| panic!("not a ParamError: {err:#}"))
}

/// `//p:t` with exactly `args`, bypassing the address parser so a value the
/// parser would refuse still reaches `get`.
fn with_args(addr: &str, args: &[(&str, &str)]) -> Addr {
    let a = parse_addr(addr).expect("addr");
    let args: BTreeMap<String, String> = args
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Addr::new(a.package.clone(), a.name.clone(), args)
}

fn s(v: &str) -> hcore::htvalue::Value {
    hcore::htvalue::Value::String(v.to_owned())
}

/// A target with `params` refuses an undeclared arg, naming the declared
/// ones, and every value breaking a `ParamValue` rule (the spec's table).
#[tokio::test]
async fn params_declared_only() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(
    name = "t",
    driver = "bash",
    run = "echo ${param:port} > $OUT",
    out = "o.txt",
    params = {"port": heph.core.param(default = "1")},
)"#,
    );
    let e = &ws.engine;

    let err = def_hash_of(e, "//p:t@goos=linux")
        .await
        .expect_err("undeclared");
    match param_error(&err) {
        ParamError::UndeclaredArg {
            arg,
            declared,
            required,
            ..
        } => {
            assert_eq!(arg, "goos");
            assert_eq!(
                declared.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
                ["port"]
            );
            assert!(required.is_empty(), "`port` has a default: {required:?}");
        }
        other => panic!("{other:?}"),
    }

    let long = "a".repeat(65_537);
    for (value, rule) in [
        ("\"", ParamValueRule::Quote),
        ("\u{7}", ParamValueRule::ControlOrFormat),
        ("\u{202e}", ParamValueRule::ControlOrFormat),
        (long.as_str(), ParamValueRule::TooLong),
        ("", ParamValueRule::Empty),
        ("${src://x:y}", ParamValueRule::TemplateOpen),
        ("${param:z}", ParamValueRule::TemplateOpen),
        ("${resource:cpu}", ParamValueRule::TemplateOpen),
        ("-k foo", ParamValueRule::LeadingDash),
        ("--rootdir=/", ParamValueRule::LeadingDash),
    ] {
        let err = def_hash(e, &with_args("//p:t", &[("port", value)]))
            .await
            .expect_err(value);
        match param_error(&err) {
            ParamError::InvalidValue { error, .. } => assert_eq!(error.rule, rule, "{value:?}"),
            other => panic!("{value:?}: {other:?}"),
        }
    }

    // Accepted, and substituted verbatim.
    for value in ["a\\b", "a,b", "a b", "a|b", "a@b", "a=b"] {
        let addr = with_args("//p:t", &[("port", value)]);
        let run = config_of(e, &addr, "run").await?;
        assert_eq!(run, Some(s(&format!("echo {value} > $OUT"))), "{value:?}");
    }

    // A repeated key never reaches `get`.
    parse_addr("//p:t@port=1,port=2").expect_err("a repeated key");
    Ok(())
}

/// A BUILD target with no `params` takes no args: the buildfile provider
/// declares no address args, so any arg is refused at `get`, and the refusal
/// says the target takes none. Without an arg it resolves, and bash's
/// `${param:offset}` is left alone.
#[tokio::test]
async fn args_refused_without_params() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "tpl",
        r#"
target(name = "dl", driver = "http_fetch", url = "http://127.0.0.1:1/tool_{goos}.sh")
target(name = "sh", driver = "bash", run = "echo ${param:offset} > $OUT", out = "o.txt")
"#,
    );
    let e = &ws.engine;
    for (addr, arg) in [
        ("//tpl:dl@goos=linux", "goos"),
        ("//tpl:sh@anything=x", "anything"),
    ] {
        let err = def_hash_of(e, addr).await.expect_err(addr);
        match param_error(&err) {
            ParamError::UndeclaredArg {
                arg: got,
                declared,
                provider_args,
                required,
                ..
            } => {
                assert_eq!(got, arg, "{addr}");
                assert!(declared.is_empty(), "{addr}: {declared:?}");
                assert!(provider_args.is_empty(), "{addr}: {provider_args:?}");
                assert!(required.is_empty(), "{addr}: {required:?}");
            }
            other => panic!("{addr}: {other:?}"),
        }
        assert!(
            format!("{err:#}").contains("it takes no args"),
            "{addr}: {err:#}"
        );
    }

    let sh = parse_addr("//tpl:sh")?;
    def_hash(e, &sh).await?;
    assert_eq!(
        config_of(e, &sh, "run").await?,
        Some(s("echo ${param:offset} > $OUT"))
    );
    Ok(())
}

/// A value reaches the def hash through the config it is substituted into
/// (I1): two values, two hashes; a default in use moves the bare address; an
/// explicit default and an omitted one are the same exec config.
#[tokio::test]
async fn param_substitution_reaches_def_hash() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let build = |default: &str| {
        format!(
            r#"
target(
    name = "t",
    driver = "bash",
    run = "echo ${{param:v}} > $OUT",
    out = "o.txt",
    params = {{"v": heph.core.param(default = "{default}")}},
)
target(
    name = "e",
    driver = "exec",
    run = ["sh", "-c", "echo ${{param:v}} > $OUT"],
    out = "o.txt",
    params = {{"v": heph.core.param(default = "{default}")}},
)
"#
        )
    };
    ws.write_build_file("p", &build("a"));
    let e = &ws.engine;

    let x = def_hash_of(e, "//p:t@v=x").await?;
    let y = def_hash_of(e, "//p:t@v=y").await?;
    assert_ne!(x, y, "two values, two def hashes");

    let omitted = parse_addr("//p:e")?;
    let explicit = parse_addr("//p:e@v=a")?;
    assert_eq!(
        config_of(e, &omitted, "run").await?,
        config_of(e, &explicit, "run").await?,
        "the default substitutes exactly what the explicit value does"
    );
    assert_eq!(def_hash(e, &omitted).await?, def_hash(e, &explicit).await?);

    let bare_a = def_hash_of(e, "//p:t").await?;
    ws.write_build_file("p", &build("b"));
    let e = ws.reopen()?;
    let bare_b = def_hash_of(&e, "//p:t").await?;
    assert_ne!(bare_a, bare_b, "a default in use moved the def hash");
    assert_eq!(
        x,
        def_hash_of(&e, "//p:t@v=x").await?,
        "a bound value did not"
    );
    Ok(())
}

/// `${param:x}` only in a deferrable field (I4): a BUILD file is refused at
/// evaluation, at the `target()` call, in `deps`, `out`, `runner` and
/// `labels`; any other provider after `get`, by the engine. A deferrable
/// field (bash's `run`) takes one.
#[tokio::test]
async fn param_ref_only_in_deferrable_fields() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "q",
        r#"target(name = "x1", driver = "bash", run = "echo > $OUT", out = "o")"#,
    );
    const P: &str = r#"params = {"x": heph.core.param(default = "x1")}"#;
    let cases = [
        (
            "deps",
            format!(
                "target(name = \"t\", driver = \"bash\", run = \"cat $SRC > $OUT\", out = \"o\",\n    deps = [\"//q:${{param:x}}\"], {P})"
            ),
            "`deps[0]` holds `${param:x}`",
        ),
        (
            "out",
            format!(
                "target(name = \"t\", driver = \"bash\", run = \"echo > $OUT\", out = \"${{param:x}}.txt\", {P})"
            ),
            "`out` holds `${param:x}`",
        ),
        (
            "runner",
            format!(
                "target(name = \"t\", driver = \"exec\", run = [\"true\"], runner = \"//q:${{param:x}}\", {P})"
            ),
            "`runner` holds `${param:x}`",
        ),
        (
            "labels",
            format!(
                "target(name = \"t\", driver = \"bash\", run = \"echo > $OUT\", out = \"o\",\n    labels = [\"${{param:x}}\"], {P})"
            ),
            "labels: `${param:x}` references a param",
        ),
    ];
    for (pkg, build, _) in &cases {
        // A comment line first: the call is on line 2.
        ws.write_build_file(pkg, &format!("# {pkg}\n{build}"));
    }
    let e = &ws.engine;
    for (pkg, _, says) in &cases {
        let err = def_hash_of(e, &format!("//{pkg}:t")).await.expect_err(pkg);
        assert!(
            downcast_chain_ref::<ParamError>(&err).is_none(),
            "{pkg}: refused at evaluation, not after get: {err:#}"
        );
        let d = downcast_chain_ref::<hcore::diagnostic::Diagnostic>(&err)
            .unwrap_or_else(|| panic!("{pkg}: no diagnostic: {err:#}"));
        assert!(d.message.contains(says), "{pkg}: {}", d.message);
        let loc = d
            .location
            .as_ref()
            .unwrap_or_else(|| panic!("{pkg}: no location"));
        assert_eq!(loc.file, format!("{pkg}/BUILD"), "{pkg}");
        assert_eq!(loc.at.map(|a| a.line), Some(2), "{pkg}");
    }

    // A deferrable field takes it.
    ws.write_build_file(
        "ok",
        &format!("target(name = \"t\", driver = \"bash\", run = \"echo ${{param:x}} > $OUT\", out = \"o\", {P})"),
    );
    let e = ws.reopen()?;
    def_hash_of(&e, "//ok:t").await?;

    // Another provider: the host checks its spec the same way.
    let mut deps = std::collections::HashMap::new();
    deps.insert(String::new(), vec!["//q:${param:x}".to_owned()]);
    let target = heph::pluginstatictarget::Target {
        addr: "//p:t".to_owned(),
        driver: "bash".to_owned(),
        run: Some("cat $SRC > $OUT".to_owned()),
        deps,
        ..Default::default()
    };
    let meta = TargetMeta::check(&MetaDecl {
        params: vec![("x".to_owned(), Some("x1".to_owned()))],
        ..MetaDecl::default()
    })?
    .meta
    .expect("declares params");
    let provider = FaultProvider::new(
        vec![target],
        Faults {
            meta: vec![(parse_addr("//p:t")?, Arc::new(meta))],
            ..Faults::default()
        },
    )?;
    let pws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    let err = def_hash_of(&pws.engine, "//p:t")
        .await
        .expect_err("a plugin's deps");
    assert!(
        matches!(param_error(&err), ParamError::NotDeferrable { field, .. } if field.starts_with("deps")),
        "{err:#}"
    );
    Ok(())
}

/// A bound value is inserted verbatim and never templated again (I4): a
/// reference-shaped value is refused before anything is staged, and two
/// values that would join into a `${…}` are refused.
#[tokio::test]
async fn param_value_never_retemplated() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Building it fails, so a staged producer would fail the run differently.
    ws.write_build_file(
        "q",
        r#"target(name = "x", driver = "bash", run = "exit 3", out = "o")"#,
    );
    ws.write_build_file(
        "p",
        r#"
target(name = "t", driver = "bash", run = "cat ${param:f} > $OUT", out = "o",
    params = {"f": heph.core.param(default = "a")})
target(name = "j", driver = "bash", run = "echo ${param:a}${param:b} > $OUT", out = "o",
    params = {"a": heph.core.param(default = "x$"), "b": heph.core.param(default = "{read://q:x}")})
"#,
    );
    let e = &ws.engine;
    for value in ["${src://q:x}", "${resource:cpu}", "${param:z}"] {
        let addr = with_args("//p:t", &[("f", value)]);
        let err = def_hash(e, &addr).await.expect_err(value);
        assert!(
            matches!(param_error(&err), ParamError::InvalidValue { error, .. }
                if error.rule == ParamValueRule::TemplateOpen),
            "{value}: {err:#}"
        );
        // A run is refused too, and `//q:x` (which exits 3) is never built:
        // the producer a staged `${src://q:x}` would have needed.
        let err = ws.run_addr(addr).await.err().expect(value);
        assert!(!format!("{err:#}").contains("exit"), "{value}: {err:#}");
    }
    let err = def_hash_of(e, "//p:j").await.expect_err("joined");
    assert!(
        matches!(param_error(&err), ParamError::Retemplated { .. }),
        "{err:#}"
    );
    Ok(())
}

/// `${param:nope}` names no declared param and is refused; in a target with
/// no params, bash's `${param:offset}` is somebody else's text.
#[tokio::test]
async fn param_undeclared_reference() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "t", driver = "bash", run = "echo ${param:nope} > $OUT", out = "o",
    params = {"x": heph.core.param(default = "1")})
target(name = "bash", driver = "bash", run = "echo ${param:offset} > $OUT", out = "o")
"#,
    );
    let e = &ws.engine;
    let err = def_hash_of(e, "//p:t").await.expect_err("undeclared");
    match param_error(&err) {
        ParamError::UndeclaredRef { name, declared, .. } => {
            assert_eq!(name, "nope");
            assert_eq!(
                declared.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
                ["x"]
            );
        }
        other => panic!("{other:?}"),
    }
    let addr = parse_addr("//p:bash")?;
    def_hash(e, &addr).await?;
    assert_eq!(
        config_of(e, &addr, "run").await?,
        Some(s("echo ${param:offset} > $OUT"))
    );
    Ok(())
}

/// The cache outcome of `addr` in one request.
async fn outcome(e: &Arc<Engine>, addr: &str) -> anyhow::Result<CacheOutcomeKind> {
    let (res, events) = run_drain_events(e, &Matcher::Addr(parse_addr(addr)?)).await;
    let batch = res?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    events
        .iter()
        .find_map(|ev| match &ev.kind {
            BuildEventKind::CacheOutcome {
                addr: a, outcome, ..
            } if a == addr => Some(*outcome),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("no cache outcome for {addr}"))
}

/// Editing a doc, an attach, or an unused param declaration moves neither
/// the def hash nor the cache hit (I1). Endpoints are an entrypoint's alone,
/// never cached: `endpoint_never_hashed` covers them.
#[tokio::test]
async fn doc_attach_params_never_hashed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("p/x.txt", "x");
    let build = |extra: &str| {
        format!(
            r#"target(name = "t", driver = "bash", run = "echo a > $OUT", out = "o.txt"{extra})"#
        )
    };
    ws.write_build_file("p", &build(r#", doc = "First""#));
    let e = Arc::clone(&ws.engine);
    let addr = parse_addr("//p:t")?;
    let base = def_hash(&e, &addr).await?;
    assert_eq!(outcome(&e, "//p:t").await?, CacheOutcomeKind::Miss);

    for extra in [
        r#", doc = "Second\n\nA body.""#,
        r#", attach = ["x.txt", heph.core.attach("x.txt", line = 1)]"#,
        r#", params = {"unused": heph.core.param(default = "u")}"#,
    ] {
        ws.write_build_file("p", &build(extra));
        let e = ws.reopen()?;
        let spec = Arc::clone(&e).get_spec(e.new_state(), &addr).await?;
        assert!(
            spec.meta.is_some(),
            "{extra}: meta resolved beside the spec"
        );
        assert_eq!(def_hash(&e, &addr).await?, base, "{extra}: def hash moved");
        assert_eq!(
            outcome(&e, "//p:t").await?,
            CacheOutcomeKind::LocalHit,
            "{extra}: rebuilt"
        );
    }
    Ok(())
}

/// Targets that carry no doc or attach, one per shape of config the params
/// walk crosses. [`FIXTURE_HASHES`] pins their def hashes.
const FIXTURE: &str = r#"
target(name = "b", driver = "bash", run = "echo a > $OUT", out = "o.txt")
target(
    name = "e",
    driver = "exec",
    run = ["sh", "-c", "echo ${param:offset} > $OUT"],
    out = "e.txt",
    env = {"A": "b"},
)
target(name = "d", driver = "bash", run = "cat $SRC > $OUT", deps = [":b"], out = "d.txt")
target(name = "h", driver = "http_fetch", url = "http://127.0.0.1:1/tool_${param:goos}.sh",
    params = {"goos": heph.core.param()})
"#;

/// [`FIXTURE`]'s def hashes. They guard that the params walk, the per-field
/// schema flag and the metadata reach no def hash: a change to any of those
/// must leave every row as it is.
///
/// `h`'s is the one origin/master 5c8ec15ea gave it, before attached targets,
/// with its url then written `…/tool_{goos}.sh` (the `{arg}` form `http_fetch`
/// rendered from the address) and no `params`. `b`, `e` and `d` held theirs
/// from there until `EXEC_DEF_FORMAT_VERSION` 2 moved every exec and bash def
/// hash, and were computed again then. Update a row only with a format bump of
/// its driver.
const FIXTURE_HASHES: [(&str, &str); 4] = [
    ("//p:b", "a7ce33790c4d07e3"),
    ("//p:e", "277a6e4ca11c3c41"),
    ("//p:d", "14dcfd5afa4bd8f4"),
    ("//p:h@goos=linux", "dbc02a719aae3fde"),
];

#[tokio::test]
async fn existing_def_hashes_unchanged() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FIXTURE);
    let mut got = Vec::new();
    for (a, _) in FIXTURE_HASHES {
        got.push((a, def_hash_of(&ws.engine, a).await?));
    }
    assert_eq!(got, FIXTURE_HASHES.map(|(a, h)| (a, h.to_string())));
    // 5c8ec15ea gave `//p:b@x=1` `//p:b`'s hash; `b` declares no params, so
    // the arg is now refused rather than ignored.
    let err = def_hash_of(&ws.engine, "//p:b@x=1")
        .await
        .expect_err("an arg on a target without params");
    assert!(
        matches!(param_error(&err), ParamError::UndeclaredArg { arg, .. } if arg == "x"),
        "{err:#}"
    );
    Ok(())
}

/// [`FIXTURE`]'s `h` under another name: a download whose platform is a
/// declared param.
const HTTP_FETCH_PARAM: &str = r#"
target(name = "hp", driver = "http_fetch", url = "http://127.0.0.1:1/tool_${param:goos}.sh",
    params = {"goos": heph.core.param()})
"#;

/// An `http_fetch` that took its platform as `{goos}` (pinned at 5c8ec15ea)
/// keeps its def hash on `${param:goos}`: the host substitutes the bound value
/// into the same url the driver once rendered, and the def hashes that
/// string. What changes is what the address may carry.
#[tokio::test]
async fn http_fetch_param_form_keeps_the_def_hash() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", &format!("{FIXTURE}{HTTP_FETCH_PARAM}"));
    let e = &ws.engine;
    let legacy = FIXTURE_HASHES
        .iter()
        .find_map(|(a, h)| (*a == "//p:h@goos=linux").then_some(*h))
        .expect("the fixture pins //p:h");

    let addr = parse_addr("//p:hp@goos=linux")?;
    assert_eq!(def_hash(e, &addr).await?, legacy);
    assert_eq!(
        config_of(e, &addr, "url").await?,
        Some(s("http://127.0.0.1:1/tool_linux.sh"))
    );

    // The param form takes only the declared arg.
    let err = def_hash_of(e, "//p:hp@goarch=arm64,goos=linux")
        .await
        .expect_err("undeclared");
    assert!(
        matches!(param_error(&err), ParamError::UndeclaredArg { arg, .. } if arg == "goarch"),
        "{err:#}"
    );
    // And without it, the target is a family rather than a url error.
    let err = def_hash_of(e, "//p:hp").await.expect_err("family");
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(
        f.missing.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
        ["goos"]
    );
    Ok(())
}

/// A workspace with the go provider and `http_fetch`, nothing else: what
/// answers plugin-go's `heph-govet` download target.
fn govet_workspace() -> anyhow::Result<htestkit::Workspace> {
    htestkit::WorkspaceBuilder::new()?
        .with_plugin("go", |init| {
            let go =
                hplugin_go::plugingo::Provider::new(init.root.to_path_buf(), init.runtime.clone())?;
            Ok(heph::engine::PluginParts::default().with_provider(Box::new(go)))
        })
        .with_managed_driver(Box::new(heph::pluginhttp::Driver))
        .build()
}

/// The heph-govet download for linux/amd64 in a release, as the go provider
/// addresses it for a linux/amd64 host.
const GOVET: &str = "//@heph/go/govet/v0.1.234:heph-govet@goarch=amd64,goos=linux";

/// Its def hash, computed on 18e606f36 (where `http_fetch` rendered the url's
/// `{goos}`/`{goarch}` from the address) with the same address and drivers.
const GOVET_DEF_HASH_AT_18E606F36: &str = "3b67a61113355be";

/// plugin-go's heph-govet download declares `goos` and `goarch` as params,
/// and its url takes them through `${param:…}`: the driver no longer reads the
/// address. The def is the one it had, an extra arg is refused, and the bare
/// address is a family naming both.
#[tokio::test]
async fn govet_download_takes_its_platform_as_params() -> anyhow::Result<()> {
    let ws = govet_workspace()?;
    let e = &ws.engine;
    let addr = parse_addr(GOVET)?;

    assert_eq!(def_hash(e, &addr).await?, GOVET_DEF_HASH_AT_18E606F36);
    assert_eq!(
        config_of(e, &addr, "url").await?,
        Some(s(
            "https://github.com/hephbuild/heph-artifacts-v1/releases/download/v0.1.234/heph-govet_linux_amd64"
        ))
    );

    let err = def_hash_of(e, &format!("{GOVET},x=1"))
        .await
        .expect_err("undeclared");
    assert!(
        matches!(param_error(&err), ParamError::UndeclaredArg { arg, .. } if arg == "x"),
        "{err:#}"
    );

    let err = def_hash_of(e, "//@heph/go/govet/v0.1.234:heph-govet")
        .await
        .expect_err("family");
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(
        f.missing.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
        ["goarch", "goos"]
    );
    Ok(())
}

/// A family, a family with every param defaulted, a plain target, a non-family
/// entrypoint, and a target that depends on the family.
const FAMILIES: &str = r#"
target(name = "fam", driver = "bash", run = "echo ${param:test} > $OUT", out = "f.txt", labels = ["dev"],
    params = {"test": heph.core.param()}, attach = ["a_test.go"])
target(name = "dflt", driver = "bash", run = "echo ${param:test} > $OUT", out = "d.txt", labels = ["dev"],
    params = {"test": heph.core.param(default = "x")})
target(name = "plain", driver = "bash", run = "echo p > $OUT", out = "p.txt", labels = ["dev"])
target(name = "user", driver = "bash", run = "cat $SRC > $OUT", deps = [":fam"], out = "u.txt")
"#;

/// The single-target build path `heph run` takes, the error as its caller gets it.
async fn result_err(e: &Arc<Engine>, addr: &str) -> anyhow::Error {
    let addr = parse_addr(addr).expect("addr");
    Arc::clone(e)
        .result_addr(
            e.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .err()
        .expect("refused")
}

/// `get_def`, a build, and a dep on a family refuse with the typed
/// `FamilyUnbound` naming the missing param; the type survives the result
/// path's failure record (D7b), and so does a `ParamError`.
#[tokio::test]
async fn family_unbound_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FAMILIES);
    // The edge `${src://…}` declares inline is a dep like any other.
    ws.write_build_file(
        "q",
        r#"target(name = "src", driver = "bash", run = "cat ${src://p:fam} > $OUT", out = "s.txt")"#,
    );
    let e = &ws.engine;
    let check = |err: &anyhow::Error| {
        let f = heph::engine::refusal::<FamilyUnbound>(err)
            .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
        assert_eq!(f.addr.format(), "//p:fam");
        assert_eq!(
            f.missing.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
            ["test"]
        );
        // Root-relative, as `heph inspect file` takes a path.
        assert_eq!(f.attach, ["p/a_test.go"]);
    };
    check(&def_hash_of(e, "//p:fam").await.expect_err("get_def"));
    check(&result_err(e, "//p:fam").await);
    check(&result_err(e, "//p:user").await);
    check(&result_err(e, "//q:src").await);

    // `heph run` of an entrypoint goes through `invoke`, which resolves the
    // def before it asks whether there is an entrypoint to run.
    let req = heph::engine::InvokeRequest::new(parse_addr("//p:fam")?, ws.dir.path(), Vec::new());
    check(
        &Arc::clone(e)
            .invoke(e.new_state(), req)
            .await
            .expect_err("invoke refused"),
    );

    // The record the CLI's `--json` reads carries it typed.
    let rs = e.new_state();
    let addr = parse_addr("//p:fam")?;
    Arc::clone(e)
        .result_addr(
            rs.clone(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .err()
        .expect("refused");
    let failures = rs.take_failures();
    let rec = &failures.first().expect("recorded").record;
    let data = rec.family_unbound.as_ref().expect("family_unbound");
    assert_eq!(data.missing, ["test"]);
    assert_eq!(data.attach, ["p/a_test.go"]);

    // The bind hint: `heph run` (`offer_run_param`) tells the family it
    // requested to take `--param`, and a family reached through a dependent
    // the address form its `deps` can write; without the offer, always the
    // address form (board r1 product-vision 2).
    for (requested, offer, want) in [
        (
            "//p:fam",
            true,
            "give it one: heph run --param test=<value> //p:fam",
        ),
        ("//p:user", true, "give it one: //p:fam@test=<value>"),
        ("//p:fam", false, "give it one: //p:fam@test=<value>"),
    ] {
        let rs = e.new_state();
        if offer {
            rs.offer_run_param();
        }
        let addr = parse_addr(requested)?;
        Arc::clone(e)
            .result_addr(
                rs.clone(),
                &addr,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await
            .err()
            .expect("refused");
        let failures = rs.take_failures();
        let rec = &failures.first().expect("recorded").record;
        let hints: Vec<&str> = rec
            .diagnostic
            .hints
            .iter()
            .map(|h| h.text.as_str())
            .collect();
        assert_eq!(
            hints.first(),
            Some(&want),
            "{requested} offer={offer}: {hints:?}"
        );
    }

    // A param refusal is matched by type on the result path too.
    let err = result_err(e, "//p:dflt@goos=linux").await;
    assert!(
        matches!(
            heph::engine::refusal::<ParamError>(&err),
            Some(ParamError::UndeclaredArg { .. })
        ),
        "{err:#}"
    );
    Ok(())
}

/// Bound, a family builds with the value substituted.
#[tokio::test]
async fn family_bound_runs() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FAMILIES);
    let e = &ws.engine;
    assert_eq!(
        config_of(e, &parse_addr("//p:fam@test=TestA")?, "run").await?,
        Some(s("echo TestA > $OUT"))
    );
    assert_eq!(
        outcome(e, "//p:fam@test=TestA").await.ok(),
        None,
        "not listed"
    );
    let addr = parse_addr("//p:fam@test=TestA")?;
    Arc::clone(e)
        .result_addr(
            e.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    Ok(())
}

/// `//...`, `label("dev")` and a package matcher skip the family before the
/// entrypoint check and count it; a target whose params all default is not a
/// family and builds; a non-family entrypoint is still refused.
#[tokio::test]
async fn family_skipped_by_selections() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Without the target that depends on the family, which `//...` would build.
    let build: Vec<&str> = FAMILIES
        .lines()
        .filter(|l| !l.contains(r#"name = "user""#))
        .collect();
    ws.write_build_file("p", &build.join("\n"));
    let e = &ws.engine;
    for m in [
        Matcher::PackagePrefix("".into()),
        Matcher::Label("dev".to_owned()),
        Matcher::Package("p".into()),
    ] {
        let (res, events) = run_drain_events(e, &m).await;
        let batch = res?;
        assert!(batch.errors.is_empty(), "{m:?}: {:?}", batch.errors);
        assert_eq!(batch.families_skipped, 1, "{m:?}");
        assert_eq!(
            batch.first_family.as_ref().map(Addr::format).as_deref(),
            Some("//p:fam"),
            "{m:?}"
        );
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev.kind, BuildEventKind::FamiliesSkipped { count: 1 })),
            "{m:?}"
        );
        let built: Vec<_> = events
            .iter()
            .filter_map(|ev| match &ev.kind {
                BuildEventKind::CacheOutcome { addr, .. } => Some(addr.clone()),
                _ => None,
            })
            .collect();
        assert!(built.iter().any(|a| a == "//p:dflt"), "{m:?}: {built:?}");
        assert!(
            !built.iter().any(|a| a.starts_with("//p:fam")),
            "{m:?}: {built:?}"
        );
    }

    // A non-family entrypoint is still refused in a selection.
    ws.write_build_file(
        "q",
        r#"target(name = "ep", driver = "bash", run = "true", entrypoint = True)"#,
    );
    let e = ws.reopen()?;
    let (res, _) = run_drain_events(&e, &Matcher::Package("q".into())).await;
    let refused = match res {
        Ok(b) => b.errors.into_iter().next().map(|(_, e)| e),
        Err(e) => Some(e),
    };
    assert!(
        refused.is_some_and(
            |e| downcast_chain_ref::<heph::engine::invoke::EntrypointNotBuildable>(&e).is_some()
                || heph::engine::refusal::<heph::engine::invoke::EntrypointNotBuildable>(&e)
                    .is_some()
        ),
        "entrypoint not refused"
    );

    // A family that is also an entrypoint: the family skip comes first, so a
    // selection counts it rather than refusing it as an entrypoint.
    let ws = Workspace::new();
    ws.write_build_file(
        "r",
        r#"
target(name = "epfam", driver = "bash", run = "echo ${param:test}", labels = ["dev"],
    entrypoint = True, params = {"test": heph.core.param()})
target(name = "plain", driver = "bash", run = "echo p > $OUT", out = "p.txt", labels = ["dev"])
"#,
    );
    let e = &ws.engine;
    for m in [
        Matcher::PackagePrefix("".into()),
        Matcher::Label("dev".to_owned()),
        Matcher::Package("r".into()),
    ] {
        let (res, events) = run_drain_events(e, &m).await;
        let batch = res.map_err(|e| anyhow::anyhow!("{m:?}: {e:#}"))?;
        assert!(batch.errors.is_empty(), "{m:?}: {:?}", batch.errors);
        assert_eq!(batch.families_skipped, 1, "{m:?}");
        assert_eq!(
            batch.first_family.as_ref().map(Addr::format).as_deref(),
            Some("//r:epfam"),
            "{m:?}"
        );
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev.kind, BuildEventKind::FamiliesSkipped { count: 1 })),
            "{m:?}"
        );
    }
    Ok(())
}

/// A family named by its address under an `and` (`heph run //p:fam` with a
/// label filter) is refused with `FamilyUnbound`, as the bare address is,
/// rather than skipped silently and the run doing nothing. Under `heph run`
/// the bind hint is the `--param` command, as for the bare address.
///
/// An `and` is an intersection: a family is refused only when the filter
/// would select it. One that excludes it (a label it does not carry) selects
/// nothing, exactly as it does for any target — neither refused nor counted
/// as a skipped family.
#[tokio::test]
async fn family_named_under_an_and_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FAMILIES);
    let e = &ws.engine;
    let and_label = |label: &str| -> anyhow::Result<Matcher> {
        Ok(Matcher::And(vec![
            Matcher::Addr(parse_addr("//p:fam")?),
            Matcher::Label(label.to_owned()),
        ]))
    };

    let m = and_label("dev")?;
    let (res, _) = run_drain_events(e, &m).await;
    let refused = match res {
        Ok(b) => {
            assert_eq!(b.families_skipped, 0, "skipped, not refused");
            b.errors.into_iter().next().map(|(_, e)| e)
        }
        Err(e) => Some(e),
    };
    let err = refused.expect("refused");
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(f.addr.format(), "//p:fam");
    assert_eq!(
        f.missing.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
        ["test"]
    );

    // `heph run` (`offer_run_param`): the `--param` form, as for the bare
    // address; that command drops the filter and builds the one address.
    let rs = e.new_state();
    rs.offer_run_param();
    let res = Arc::clone(e)
        .result(
            rs.clone(),
            &m,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    drop(res);
    let failures = rs.take_failures();
    let rec = &failures.first().expect("recorded").record;
    let hints: Vec<&str> = rec
        .diagnostic
        .hints
        .iter()
        .map(|h| h.text.as_str())
        .collect();
    assert_eq!(
        hints.first(),
        Some(&"give it one: heph run --param test=<value> //p:fam"),
        "{hints:?}"
    );

    // Excluded by the filter: nothing selected, nothing refused or skipped.
    let (res, events) = run_drain_events(e, &and_label("nope")?).await;
    let batch = res?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(batch.families_skipped, 0);
    assert!(
        !events
            .iter()
            .any(|ev| matches!(&ev.kind, BuildEventKind::CacheOutcome { .. })),
        "built something"
    );
    Ok(())
}

/// The same rule when the matcher needs the def to decide (`tree_output`,
/// which a family, having no def, cannot answer): a family the selection
/// names is refused with `FamilyUnbound`, by `heph run` and by a query
/// target, rather than the selection running nothing. A filter its spec
/// already excludes it by (a label it does not carry) still selects nothing.
#[tokio::test]
async fn family_named_under_a_def_reading_matcher_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", &families_without_user());
    ws.write_build_file(
        "app",
        r#"
target(name = "tree", driver = "group", deps = [query("//p:fam && tree_output(p)")])
target(name = "excl", driver = "group", deps = [query("//p:fam && tree_output(p) && label(nope)")])
"#,
    );
    let e = &ws.engine;
    let tree = |extra: Option<&str>| -> anyhow::Result<Matcher> {
        let mut terms = vec![
            Matcher::Addr(parse_addr("//p:fam")?),
            Matcher::TreeOutputTo("p".into()),
        ];
        terms.extend(extra.map(|l| Matcher::Label(l.to_owned())));
        Ok(Matcher::And(terms))
    };

    let m = tree(None)?;
    let (res, _) = run_drain_events(e, &m).await;
    let refused = match res {
        Ok(b) => {
            assert_eq!(b.families_skipped, 0, "skipped, not refused");
            b.errors.into_iter().next().map(|(_, e)| e)
        }
        Err(e) => Some(e),
    };
    let err = refused.unwrap_or_else(|| panic!("{m:?}: ran nothing, not refused"));
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(f.addr.format(), "//p:fam");

    assert_eq!(query_deps(e, "//app:tree").await?, ["//p:fam"]);
    let err = result_err(e, "//app:tree").await;
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(f.addr.format(), "//p:fam");

    // Excluded by its spec: nothing selected, nothing refused or skipped.
    let (res, events) = run_drain_events(e, &tree(Some("nope"))?).await;
    let batch = res?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(batch.families_skipped, 0);
    assert!(
        !events
            .iter()
            .any(|ev| matches!(&ev.kind, BuildEventKind::CacheOutcome { .. })),
        "built something"
    );
    assert!(query_deps(e, "//app:excl").await?.is_empty());
    let addr = parse_addr("//app:excl")?;
    Arc::clone(e)
        .result_addr(
            e.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    Ok(())
}

/// A target whose every param has a default is not a family: a selection
/// builds it with the defaults and skips nothing, and its bare address builds.
#[tokio::test]
async fn family_all_defaults_is_not_a_family() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "dflt", driver = "bash", run = "echo ${param:test} ${param:mode} > $OUT", out = "d.txt",
    params = {"test": heph.core.param(default = "x"), "mode": heph.core.param(default = "fast")})
"#,
    );
    let e = &ws.engine;
    assert_eq!(
        config_of(e, &parse_addr("//p:dflt")?, "run").await?,
        Some(s("echo x fast > $OUT"))
    );
    // Bare, it resolves a def like any target: no `FamilyUnbound`.
    def_hash_of(e, "//p:dflt").await?;
    let (res, events) = run_drain_events(e, &Matcher::Package("p".into())).await;
    let batch = res?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(batch.families_skipped, 0);
    assert!(batch.first_family.is_none());
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev.kind, BuildEventKind::FamiliesSkipped { .. }))
    );
    assert!(
        events.iter().any(|ev| matches!(
            &ev.kind,
            BuildEventKind::CacheOutcome { addr, .. } if addr == "//p:dflt"
        )),
        "not built"
    );
    // A binding overrides a default and stays a member of the same target.
    assert_eq!(
        config_of(e, &parse_addr("//p:dflt@mode=slow")?, "run").await?,
        Some(s("echo x slow > $OUT"))
    );
    Ok(())
}

/// `heph query --json --fields all`'s one row for `addr`: selected by the
/// walk when `walk`, else handed to the row filler as is.
async fn query_row(e: &Arc<Engine>, addr: &str, walk: bool) -> anyhow::Result<serde_json::Value> {
    use futures::StreamExt as _;
    use heph::commands::query::{QueryRow, push_json_rows, select};
    let out = output::JsonArgs::<QueryRow>::try_parse_from(["--fields", "all"])?;
    let m = Matcher::Addr(parse_addr(addr)?);
    let rs = e.new_state();
    let addrs = if walk {
        select(
            Arc::clone(e),
            rs.clone(),
            &m,
            heph::engine::Discovery::Complete,
            false,
        )
        .boxed()
    } else {
        futures::stream::iter([Ok(parse_addr(addr)?)]).boxed()
    };
    let mut buf = Vec::new();
    let mut list = out
        .printer_to(&mut buf, output::Style::Compact)
        .start_list()?;
    let flow = push_json_rows(e, &rs, &out, false, addrs, &mut list).await?;
    anyhow::ensure!(flow == output::Flow::Continue, "the list stopped");
    list.finish(&output::never_cancelled)?;
    let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&buf)?;
    anyhow::ensure!(rows.len() == 1, "{addr}: {rows:?}");
    Ok(rows.remove(0))
}

/// `query --json` on a family it names outright lists it with `deps` and
/// `hashin` null, which it has neither of, instead of failing on its
/// refusal; the fields read from the spec are still there. Bound, it has
/// both (the row filled for the address as given: the walk does not select
/// a bound address).
#[tokio::test]
async fn query_on_a_family() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FAMILIES);
    let e = &ws.engine;

    let row = query_row(e, "//p:fam", true).await?;
    assert_eq!(row["labels"], serde_json::json!(["dev"]), "{row}");
    assert_eq!(row["driver"], "bash", "{row}");
    assert!(row["deps"].is_null(), "{row}");
    assert!(row["hashin"].is_null(), "{row}");

    let row = query_row(e, "//p:fam@test=TestA", false).await?;
    assert_eq!(row["deps"], serde_json::json!([]), "{row}");
    assert!(row["hashin"].is_string(), "{row}");
    Ok(())
}

/// The addrs a walk selects, formatted and sorted.
async fn walked(e: &Arc<Engine>, m: &Matcher) -> anyhow::Result<Vec<String>> {
    use futures::TryStreamExt as _;
    let addrs: Vec<Addr> = Arc::clone(e)
        .query(e.new_state(), m, heph::engine::Discovery::Complete)
        .try_collect()
        .await?;
    let mut out: Vec<String> = addrs.iter().map(Addr::format).collect();
    out.sort();
    Ok(out)
}

/// A walk that resolves defs skips a family, which has none (I2): `heph
/// validate` reports nothing about it, the codegen walks pass over it, a
/// query on a def fact (`tree_output`) leaves it out, on the selection walk
/// and on a query target's, and the listed-fact check does not resolve its
/// def to check a listed `has_codegen`.
#[tokio::test]
async fn def_walks_skip_families() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Without the target that depends on the family: its dep is a real
    // failure, and `family_unbound_refused` covers it.
    let build: Vec<&str> = FAMILIES
        .lines()
        .filter(|l| !l.contains(r#"name = "user""#))
        .collect();
    ws.write_build_file("p", &build.join("\n"));

    // `heph validate`: the link check, the codegen overlap and gitignore
    // walks and the listed-fact check.
    let validated = heph::commands::validate::validate_engine_at(
        Arc::clone(&ws.engine),
        ws.dir.path(),
        heph::pluginbuildfile::ShadowedChecks::default(),
    )
    .await?;
    assert!(
        validated.view.problems.is_empty(),
        "{:#?}",
        validated.view.problems
    );
    assert_eq!(validated.text, None);

    // A codegen target beside the family, which validate would want in the
    // `.gitignore`: the walks below find it and nothing else.
    ws.write_build_file(
        "g",
        r#"target(name = "gen", driver = "bash", run = "echo g > $OUT", out = "gen.txt", codegen = "copy")"#,
    );
    let e = &ws.reopen()?;

    // The scoped codegen walks run the user's matcher, which names the family.
    let all = Matcher::PackagePrefix("".into());
    assert!(
        Arc::clone(e)
            .codegen_copy_overlaps(e.new_state(), &all, heph::engine::Discovery::Complete)
            .await?
            .is_empty()
    );
    let copy = Arc::clone(e)
        .codegen_copy_targets(
            e.new_state(),
            &all,
            heph::engine::Discovery::Complete,
            false,
        )
        .await?;
    assert!(copy.failed.is_empty());
    assert_eq!(
        copy.targets
            .iter()
            .map(|(a, _)| a.format())
            .collect::<Vec<_>>(),
        ["//g:gen"]
    );

    // A def-fact matcher: the selection walk and a query target's walk.
    let tree = Matcher::TreeOutputTo("".into());
    assert_eq!(walked(e, &tree).await?, ["//g:gen"]);
    let q = parse_addr(&format!(
        "//{}:q@expr=tree_output()",
        heph::pluginquery::PACKAGE
    ))?;
    Arc::clone(e).get_def(e.new_state(), &q).await?;
    // The family stays visible to a query that reads no def fact.
    assert!(
        walked(e, &Matcher::Label("dev".to_owned()))
            .await?
            .contains(&"//p:fam".to_owned())
    );

    // The listed-fact check over a provider that lists `has_codegen` for a
    // family: nothing to compare it with, so nothing resolved or reported.
    let target = heph::pluginstatictarget::Target {
        addr: "//f:fam".to_owned(),
        driver: "bash".to_owned(),
        run: Some("echo ${param:test} > $OUT".to_owned()),
        ..Default::default()
    };
    let meta = TargetMeta::check(&MetaDecl {
        params: vec![("test".to_owned(), None)],
        ..MetaDecl::default()
    })?
    .meta
    .expect("declares params");
    let provider = FaultProvider::new(
        vec![target],
        Faults {
            meta: vec![(parse_addr("//f:fam")?, Arc::new(meta))],
            listed_facts: Some(heph::engine::fault_provider::FactsFn::new(|_, _| {
                Some(
                    heph::htmatcher::ListedFacts::default()
                        .with_has_codegen(false)
                        .with_family(true),
                )
            })),
            ..Faults::default()
        },
    )?;
    let fws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    let found = Arc::clone(&fws.engine)
        .listed_fact_mismatches(
            fws.engine.new_state(),
            &all,
            heph::engine::Discovery::Complete,
        )
        .await?;
    assert!(found.is_empty(), "{found:?}");
    Ok(())
}

/// `heph run`'s matcher from its command line, from the workspace root.
fn run_matcher(argv: &[&str]) -> anyhow::Result<Matcher> {
    heph::commands::run::RunArgs::try_parse_from(argv)?.matcher(&heph::htpkg::PkgBuf::from(""))
}

/// The bind hint in the failure record of running `//p:fam` under `rs` (what
/// `heph run` prints), `<value>` and all.
async fn bind_hint(e: &Arc<Engine>, rs: Arc<heph::engine::request_state::RequestState>) -> String {
    Arc::clone(e)
        .result_addr(
            rs.clone(),
            &parse_addr("//p:fam").expect("addr"),
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .err()
        .expect("family");
    let failures = rs.take_failures();
    let hints = &failures.first().expect("recorded").record.diagnostic.hints;
    let hint = hints.first().unwrap_or_else(|| panic!("no hint"));
    hint.text
        .strip_prefix("give it one: ")
        .unwrap_or_else(|| panic!("not a bind hint: {hints:?}"))
        .to_owned()
}

/// `--param k=v` merges into the one address being run (D13), beside the
/// args it already binds; the exact command the `FamilyUnbound` hint prints
/// builds the family, in both of its forms; a selection, a key given twice and
/// an invalid key or value are refused before anything builds.
#[tokio::test]
async fn run_param_flag() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", FAMILIES);
    let e = &ws.engine;
    let build = |addr: Addr| async move {
        Arc::clone(e)
            .result_addr(
                e.new_state(),
                &addr,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await
            .map(drop)
    };

    // `heph run` offers `--param`: the hint is its command,
    // `heph run --param test=<value> //p:fam`, and that command builds it.
    let rs = e.new_state();
    rs.offer_run_param();
    let hint = bind_hint(e, rs).await;
    assert_eq!(hint, "heph run --param test=<value> //p:fam");
    let argv: Vec<String> = hint
        .strip_prefix("heph run ")
        .expect("a heph run command")
        .split(' ')
        .map(|w| w.replace("<value>", "TestA"))
        .collect();
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let m = run_matcher(&argv)?;
    let Matcher::Addr(addr) = m else {
        panic!("{m:?}")
    };
    assert_eq!(addr, parse_addr("//p:fam@test=TestA")?);
    build(addr).await?;

    // Without the offer, the address form, which any command (and a `deps`
    // entry) can write: `//p:fam@test=<value>`, and that address builds it.
    let hint = bind_hint(e, e.new_state()).await;
    assert_eq!(hint, "//p:fam@test=<value>");
    let addr = parse_addr(&hint.replace("<value>", "TestB"))?;
    assert_eq!(addr, parse_addr("//p:fam@test=TestB")?);
    build(addr).await?;

    // Merged beside the address's own args; a value the address grammar
    // would need quoted goes in as it is.
    let m = run_matcher(&["--param", "port=41234", "//p:fam@test=TestA"])?;
    assert_eq!(
        m,
        Matcher::Addr(with_args(
            "//p:fam",
            &[("test", "TestA"), ("port", "41234")]
        ))
    );
    let m = run_matcher(&["--param", "test=A|B c", "-e", "//p:fam"])?;
    assert_eq!(m, Matcher::Addr(with_args("//p:fam", &[("test", "A|B c")])));

    for (argv, says) in [
        (
            &[
                "--param",
                "test=A",
                "-e",
                "//p/...",
                "--dangerously-allow-all",
            ][..],
            "a selection",
        ),
        (&["--param", "test=A", "dev", "//p/..."], "a selection"),
        (&["--param", "test=A", "-e", "label(dev)"], "a selection"),
        (
            &["--param", "test=A", "--param", "test=B", "//p:fam"],
            "given twice",
        ),
        (
            &["--param", "test=A", "--param", "test=A", "//p:fam"],
            "given twice",
        ),
        (&["--param", "test", "//p:fam"], "KEY=VALUE"),
        (&["--param", "Test=A", "//p:fam"], "--param Test=A"),
        (&["--param", "test=-v", "//p:fam"], "--param test=-v"),
        (&["--param", "test=${x}", "//p:fam"], "--param test=${x}"),
    ] {
        let err = run_matcher(argv).expect_err("refused");
        let msg = format!("{err:#}");
        assert!(msg.contains(says), "{argv:?}: {msg}");
    }
    Ok(())
}

/// `--param test=B` on `@test=A` is the typed `ParamConflict` naming both
/// values; the same value in both places is the same address.
#[test]
fn param_conflict() -> anyhow::Result<()> {
    use heph::commands::run::ParamConflict;
    let err = run_matcher(&["--param", "test=TestB", "//p:fam@test=TestA"]).expect_err("conflict");
    let c = downcast_chain_ref::<ParamConflict>(&err)
        .unwrap_or_else(|| panic!("not a ParamConflict: {err:#}"));
    assert_eq!(
        (c.name.as_str(), c.in_address.as_str(), c.in_flag.as_str()),
        ("test", "TestA", "TestB")
    );
    assert_eq!(
        err.to_string(),
        "param `test` is `TestA` in the address and `TestB` in --param: drop one, or give \
         both the same value"
    );
    assert_eq!(
        run_matcher(&["--param", "test=TestA", "//p:fam@test=TestA"])?,
        Matcher::Addr(parse_addr("//p:fam@test=TestA")?)
    );
    Ok(())
}

/// The bash driver, keeping every `ParseRequest` it receives.
struct RecordsParse {
    bash: heph::pluginexec::Driver,
    seen: Arc<std::sync::Mutex<Vec<Arc<hplugin::provider::TargetSpec>>>>,
}

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for RecordsParse {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "recparse".to_owned(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        heph::engine::driver_managed::ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        // Exhaustive: a field added to `ParseRequest` stops this compiling,
        // so the metadata cannot start reaching drivers unnoticed.
        let hplugin::driver::ParseRequest {
            request_id: _,
            target_spec,
        } = &req;
        self.seen
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("recording lock poisoned"))?
            .push(Arc::clone(target_spec));
        heph::engine::driver_managed::ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        heph::engine::driver_managed::ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

/// `parse_request_never_carries_meta` (I1), the engine half: a driver
/// receives the spec and nothing else. `ParseRequest` has no field for the
/// metadata (`RecordsParse::parse`'s destructuring stops compiling if one is
/// added), and
/// the spec a recording driver sees carries none of it in its config either,
/// although the provider answered every field of it. The wire half is
/// `plugin-abi`'s `parse_request_never_carries_meta`.
#[tokio::test]
async fn parse_request_never_carries_meta() -> anyhow::Result<()> {
    let target = heph::pluginstatictarget::Target {
        addr: "//p:t".to_owned(),
        driver: "recparse".to_owned(),
        // An entrypoint that reads its endpoint: only an entrypoint may
        // declare one (EP2), so this is the shape that reaches `parse`.
        run: Some("echo ${endpoint:debug}".to_owned()),
        raw_config: std::collections::HashMap::from([(
            "entrypoint".to_owned(),
            heph::htvalue::Value::Bool(true),
        )]),
        ..Default::default()
    };
    let meta = TargetMeta::check(&MetaDecl {
        doc: Some("Run it\n\nWith a body.".to_owned()),
        params: vec![("port".to_owned(), Some("2345".to_owned()))],
        attach: vec![hplugin::provider::AttachDecl::file("x.txt")],
        endpoints: vec![hplugin::provider::EndpointDecl {
            name: "debug".to_owned(),
            protocol: "delve".to_owned(),
            port: 2345,
            program: None,
        }],
        ..MetaDecl::default()
    })?
    .meta
    .expect("declares something");
    let provider = FaultProvider::new(
        vec![target],
        Faults {
            meta: vec![(parse_addr("//p:t")?, Arc::new(meta))],
            ..Faults::default()
        },
    )?;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(RecordsParse {
            bash: heph::pluginexec::Driver::new_bash(),
            seen: Arc::clone(&seen),
        }))
        .build()?;
    let addr = parse_addr("//p:t")?;
    let spec = Arc::clone(&pws.engine)
        .get_spec(pws.engine.new_state(), &addr)
        .await?;
    assert!(spec.meta.is_some(), "the provider's meta resolved");
    def_hash(&pws.engine, &addr).await?;

    let seen = seen
        .lock()
        .map_err(|_poisoned| anyhow::anyhow!("recording lock poisoned"))?;
    assert_eq!(seen.len(), 1, "one parse");
    let target_spec = &seen[0];
    for key in ["doc", "params", "attach", "endpoints"] {
        assert!(
            !target_spec.config.contains_key(key),
            "the driver saw `{key}` in its spec"
        );
    }
    Ok(())
}

/// `FAMILIES` without the target that depends on the family, which a
/// selection would build.
fn families_without_user() -> String {
    FAMILIES
        .lines()
        .filter(|l| !l.contains(r#"name = "user""#))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A selection skips families on the listed `family` fact, but reconciles a
/// package's listings only where one of them says `family: true`: a package
/// of plain targets, all listed `family: false`, costs no reconcile on a
/// warm run (board r1 feature-quality 1).
#[tokio::test]
async fn family_skip_reconciles_only_where_a_family_is_listed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "plain",
        r#"
target(name = "a", driver = "bash", run = "echo a > $OUT", out = "a.txt")
target(name = "b", driver = "bash", run = "echo b > $OUT", out = "b.txt")
"#,
    );
    ws.write_build_file("p", &families_without_user());
    let e = &ws.engine;
    for m in [
        Matcher::Package("plain".into()),
        Matcher::PackagePrefix("plain".into()),
    ] {
        let (res, _) = run_drain_events(e, &m).await;
        let batch = res?;
        assert!(batch.errors.is_empty(), "{m:?}: {:?}", batch.errors);
        assert_eq!(batch.families_skipped, 0, "{m:?}");
    }
    assert_eq!(e.listing_merges(), 0, "no listing said family: true");

    let (res, _) = run_drain_events(e, &Matcher::Package("p".into())).await;
    assert_eq!(res?.families_skipped, 1);
    assert_eq!(e.listing_merges(), 1, "the family's package is reconciled");
    Ok(())
}

/// A deferrable string that mentions `${param:` but does not tokenize (an
/// unterminated `${` elsewhere in it) is refused with a typed `ParamError`
/// in a target that declares params: the reference could not be
/// substituted. A target with no params is never walked (board r1
/// code-quality m2).
#[tokio::test]
async fn param_ref_in_malformed_template_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "t", driver = "bash", run = "echo ${param:msg} ${HOME", out = "o",
    params = {"msg": heph.core.param(default = "hi")})
target(name = "free", driver = "bash", run = "echo ${param:msg} ${HOME", out = "o")
"#,
    );
    let e = &ws.engine;
    let err = def_hash_of(e, "//p:t").await.expect_err("malformed");
    assert!(
        matches!(param_error(&err), ParamError::Malformed { field, .. } if field == "run"),
        "{err:#}"
    );
    assert_eq!(
        config_of(e, &parse_addr("//p:free")?, "run").await?,
        Some(s("echo ${param:msg} ${HOME"))
    );
    Ok(())
}

/// The deps a group's single BUILD `query(...)` dep resolved to.
async fn query_deps(e: &Arc<Engine>, group: &str) -> anyhow::Result<Vec<String>> {
    use hcore::htvalue::Value;
    let Some(Value::List(deps)) = config_of(e, &parse_addr(group)?, "deps").await? else {
        panic!("{group}: no deps list");
    };
    let [Value::String(query)] = deps.as_slice() else {
        panic!("{group}: expected one query dep, got {deps:?}");
    };
    let Some(Value::List(found)) = config_of(e, &parse_addr(query)?, "deps").await? else {
        panic!("{query}: no deps list");
    };
    Ok(found
        .iter()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => panic!("{query}: dep {other:?}"),
        })
        .collect())
}

/// A query target (a BUILD `query(...)` dep) skips a family as every
/// multi-target selection does (I2): a group over a package holding one,
/// by package or by label, builds without it. Named outright it is kept, and
/// its build refuses with `FamilyUnbound` (board r1 code-quality M1).
#[tokio::test]
async fn query_target_skips_families() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", &families_without_user());
    ws.write_build_file(
        "app",
        r#"
target(name = "pkg", driver = "group", deps = [query("//p/...")])
target(name = "lbl", driver = "group", deps = [query("label(dev)")])
target(name = "named", driver = "group", deps = [query("//p:fam")])
"#,
    );
    let e = &ws.engine;
    for group in ["//app:pkg", "//app:lbl"] {
        let mut deps = query_deps(e, group).await?;
        deps.sort();
        assert_eq!(deps, ["//p:dflt", "//p:plain"], "{group}");
        let addr = parse_addr(group)?;
        Arc::clone(e)
            .result_addr(
                e.new_state(),
                &addr,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await
            .map_err(|err| anyhow::anyhow!("{group}: {err:#}"))?;
    }

    assert_eq!(query_deps(e, "//app:named").await?, ["//p:fam"]);
    let err = result_err(e, "//app:named").await;
    assert!(
        heph::engine::refusal::<FamilyUnbound>(&err).is_some(),
        "not FamilyUnbound: {err:#}"
    );
    Ok(())
}

/// A query target whose matcher names a family under an `and` with a label
/// (`//p:fam && label(dev)`) keeps it as a dep, as the bare address does, and
/// its build refuses it with `FamilyUnbound` rather than the dep set coming
/// out silently empty. The `and` is an intersection: a label that excludes
/// the family leaves no dep, exactly as for any target, and the group builds.
#[tokio::test]
async fn query_target_names_a_family_under_an_and() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", &families_without_user());
    ws.write_build_file(
        "app",
        r#"
target(name = "and", driver = "group", deps = [query("//p:fam && label(dev)")])
target(name = "excl", driver = "group", deps = [query("//p:fam && label(nope)")])
"#,
    );
    let e = &ws.engine;
    assert_eq!(query_deps(e, "//app:and").await?, ["//p:fam"]);
    let err = result_err(e, "//app:and").await;
    let f = heph::engine::refusal::<FamilyUnbound>(&err)
        .unwrap_or_else(|| panic!("not FamilyUnbound: {err:#}"));
    assert_eq!(f.addr.format(), "//p:fam");

    assert!(query_deps(e, "//app:excl").await?.is_empty());
    let addr = parse_addr("//app:excl")?;
    Arc::clone(e)
        .result_addr(
            e.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    Ok(())
}

/// `${param:…}` in a target whose driver is not registered reports the
/// unknown driver, not a param refusal: without the driver's schema no option
/// is deferrable, and `NotDeferrable` would blame the reference for a typo in
/// `driver` (board r1 product-vision 5).
#[tokio::test]
async fn param_ref_with_unknown_driver_reports_the_driver() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "nosuch", run = "echo ${param:x}", out = "o",
    params = {"x": heph.core.param(default = "1")})"#,
    );
    let err = def_hash_of(&ws.engine, "//p:t")
        .await
        .expect_err("unknown driver");
    let found = downcast_chain_ref::<hplugin::error::DriverNotFound>(&err)
        .unwrap_or_else(|| panic!("not DriverNotFound: {err:#}"));
    assert_eq!(found.driver, "nosuch");
    assert!(
        downcast_chain_ref::<ParamError>(&err).is_none(),
        "a param refusal masks the driver: {err:#}"
    );
    Ok(())
}
