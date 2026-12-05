#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Endpoints at `get_def` (EP2, EP9): only an entrypoint declares them,
//! every reference names a declared one and every declared one is
//! referenced, `${endpoint:…}` reaches no field that shapes the graph, and
//! `program` is a single-output dep.

use crate::common::Workspace;
use heph::engine::Engine;
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// `addr`'s `get_def` error, flattened; panics when it resolves.
async fn def_error(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    match Arc::clone(e)
        .get_def(e.new_state(), &parse_addr(addr)?)
        .await
    {
        Ok(_) => panic!("{addr}: def resolved"),
        Err(err) => Ok(format!("{err:#}")),
    }
}

fn assert_has(what: &str, err: &str, needles: &[&str]) {
    for n in needles {
        assert!(err.contains(n), "{what}: {n:?} missing from: {err}");
    }
}

const DEBUG: &str = r#"endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)}"#;

/// A non-entrypoint declaring endpoints is refused at `get_def`, naming it,
/// whether or not a field references one; and a non-entrypoint's literal
/// `${endpoint:…}` is refused with no endpoint declared (EP2, ED19).
#[tokio::test]
async fn endpoint_only_on_entrypoint() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "built", driver = "bash", run = "echo a > $OUT", out = "o.txt", {DEBUG})
target(name = "refs", driver = "bash", run = "echo ${{endpoint:debug}} > $OUT", out = "o.txt", {DEBUG})
target(name = "literal", driver = "bash", run = "echo ${{endpoint:debug}} > $OUT", out = "o.txt")
target(name = "ok", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    assert_has(
        "built",
        &def_error(e, "//p:built").await?,
        &[
            "//p:built declares endpoints (only `debug`)",
            "only an entrypoint",
        ],
    );
    for t in ["//p:refs", "//p:literal"] {
        assert_has(
            t,
            &def_error(e, t).await?,
            &[t, "reads ${endpoint:debug}", "only an entrypoint"],
        );
    }
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:ok")?)
        .await?;
    Ok(())
}

/// `${endpoint:nope}` names no declared endpoint and is refused, listing the
/// declared ones; a declared endpoint no field references is refused (EP2,
/// ED9). A reference in `env` counts as a use.
#[tokio::test]
async fn endpoint_ref_must_be_declared_and_used() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "undeclared", driver = "bash", entrypoint = True, run = "echo ${{endpoint:nope}} ${{endpoint:debug}}", {DEBUG})
target(name = "none", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}")
target(name = "unused", driver = "bash", entrypoint = True, run = "echo hi", {DEBUG})
target(name = "one_unused", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}",
    endpoints = {{"debug": heph.core.endpoint(protocol = "delve", port = 2345),
                 "aux": heph.core.endpoint(protocol = "v8-inspector", port = 9229)}})
target(name = "in_env", driver = "bash", entrypoint = True, run = "echo $L", env = {{"L": "${{endpoint:debug}}"}}, {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    assert_has(
        "undeclared",
        &def_error(e, "//p:undeclared").await?,
        &[
            "//p:undeclared",
            "${endpoint:nope}",
            "declares only `debug`",
        ],
    );
    assert_has(
        "none",
        &def_error(e, "//p:none").await?,
        &["//p:none", "${endpoint:debug}", "declares no endpoints"],
    );
    assert_has(
        "unused",
        &def_error(e, "//p:unused").await?,
        &[
            "//p:unused declares the endpoint `debug`",
            "no field references",
        ],
    );
    assert_has(
        "one_unused",
        &def_error(e, "//p:one_unused").await?,
        &["endpoint `aux`", "no field references"],
    );
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:in_env")?)
        .await?;
    Ok(())
}

/// `${endpoint:debug}` in a field that shapes the graph or identity, in what
/// a dependent inherits, in a credential declaration, or in a non-entrypoint
/// template's vars is refused, on an entrypoint that otherwise declares and
/// uses it (EP1, EP2, ED19).
#[tokio::test]
async fn endpoint_ref_refused_outside_run_fields() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("p/conf.j2", "{{ addr }}\n");
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.env(["ENDPOINTS_NEVER_READ"])],
       present = {"env": {"C": "${endpoint:debug}"}})"#,
    );
    let ep = |name: &str, extra: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", {DEBUG}, {extra})"#
        )
    };
    ws.write_build_file(
        "p",
        &[
            ep("deps", r#"deps = ["${endpoint:debug}"]"#),
            // An entrypoint takes no runner at all (O8): a build target's.
            r#"target(name = "runner", driver = "bash", run = "echo x > $OUT", out = "r", runner = "${endpoint:debug}")"#.to_owned(),
            ep("cred", r#"credentials = ["//auth:c"]"#),
            ep("inherits", r#"deps = [":tr"]"#),
            r#"target(name = "outs", driver = "bash", run = "echo x > $OUT", out = "${endpoint:debug}")"#.to_owned(),
            r#"target(name = "tr", driver = "bash", run = "echo x > $OUT", out = "t.txt",
       transitive = {"env": {"R": "${endpoint:debug}"}})"#
                .to_owned(),
            r#"target(name = "tpl", driver = "template", src = file("conf.j2"), out = "conf",
       vars = {"addr": "${endpoint:debug}"})"#
                .to_owned(),
        ]
        .join("\n"),
    );
    // Its own package: a label is checked as the file evaluates, which
    // takes the whole package down.
    ws.write_build_file("l", &ep("labels", r#"labels = ["${endpoint:debug}"]"#));
    let e = &ws.engine;
    for (t, needle) in [
        ("//p:deps", "${endpoint:debug}"),
        ("//p:runner", "${endpoint:debug}"),
        ("//l:labels", "${endpoint:debug}"),
        // The credential plugin refuses the kind at parse; the host's own
        // `refuse_in_credential` holds every other plugin to it.
        ("//p:cred", "//auth:c"),
        ("//p:inherits", "${endpoint:debug}"),
        ("//p:outs", "${endpoint:debug}"),
        ("//p:tpl", "${endpoint:debug}"),
    ] {
        assert_has(t, &def_error(e, t).await?, &[needle]);
    }
    Ok(())
}

/// A param's value or default can never carry `${endpoint:debug}` into a
/// field (I4): the address refuses the value, and the declaration refuses
/// the default.
#[tokio::test]
async fn endpoint_param_cannot_inject() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "v", driver = "bash", entrypoint = True, run = "echo ${{param:x}} ${{endpoint:debug}}",
    params = {{"x": heph.core.param()}}, {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    let value = heph::htaddr::Addr::new(
        parse_addr("//p:v")?.package.clone(),
        "v".to_owned(),
        [("x".to_owned(), "${endpoint:debug}".to_owned())].into(),
    );
    let err = Arc::clone(e)
        .get_def(e.new_state(), &value)
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .expect("a value holding ${endpoint:debug} is refused");
    assert!(err.contains("${"), "{err}");

    ws.write_build_file(
        "q",
        &format!(
            r#"
target(name = "d", driver = "bash", entrypoint = True, run = "echo ${{param:x}} ${{endpoint:debug}}",
    params = {{"x": heph.core.param(default = "${{endpoint:debug}}")}}, {DEBUG})
"#
        ),
    );
    let e = ws.reopen()?;
    assert_has("default", &def_error(&e, "//q:d").await?, &["${"]);
    Ok(())
}

/// `program` is one of the target's deps whose single output is a file: not
/// a non-dep, not a dep with several outputs or a directory, not the target
/// itself, not a family (EP9).
#[tokio::test]
async fn program_must_be_single_output_dep() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ep = |name: &str, program: &str, deps: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", deps = [{deps}],
    endpoints = {{"debug": heph.core.endpoint(protocol = "gdb-remote", port = 1234, program = "{program}")}})"#
        )
    };
    ws.write_build_file(
        "p",
        &[
            r#"target(name = "bin", driver = "bash", run = "echo x > $OUT", out = "bin")"#
                .to_owned(),
            r#"target(name = "two", driver = "bash", run = "touch a b", out = ["a", "b"])"#
                .to_owned(),
            r#"target(name = "dir", driver = "bash", run = "mkdir d", out = "d/")"#.to_owned(),
            r#"target(name = "fam", driver = "bash", run = "echo ${param:t} > $OUT", out = "f",
    params = {"t": heph.core.param()})"#
                .to_owned(),
            ep("ok", "//p:bin", r#"":bin""#),
            ep("not_dep", "//p:bin", ""),
            ep("several", "//p:two", r#"":two""#),
            ep("directory", "//p:dir", r#"":dir""#),
            ep("itself", "//p:itself", ""),
            ep("family", "//p:fam", r#"":fam""#),
        ]
        .join("\n"),
    );
    let e = &ws.engine;
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:ok")?)
        .await?;
    for (t, needle) in [
        ("//p:not_dep", "is not one of its deps"),
        ("//p:several", "declares 2 outputs"),
        ("//p:directory", "not a single file"),
        ("//p:itself", "is the target itself"),
        ("//p:family", "//p:fam"),
    ] {
        assert_has(t, &def_error(e, t).await?, &[t, needle]);
    }
    Ok(())
}
