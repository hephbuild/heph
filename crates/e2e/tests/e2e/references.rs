//! heph reads every reference itself, before a driver parses the target. The
//! driver gets the references already split from the text. heph refuses a
//! reference that it cannot read or could not resolve, before anything runs.

#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, function_parts};
use crate::plugin_fn_declarations::{rule_def, workspace};
use hcore::htvalue::Value;
use heph::engine::fault_provider::{FaultProvider, Faults};
use heph::htaddr::parse_addr;
use heph::pluginstatictarget::Target;
use hplugin::driver::ParseRequest;
use hplugin::driver::sandbox::{Env, EnvValue};
use hplugin::function::{DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn};
use hplugin::provider::{MetaDecl, TargetMeta};
use std::sync::Arc;

/// One consumer per shape an option has, holding every kind of reference
/// beside the text that is none (an escape, a shell's forms).
const TARGETS: [&str; 11] = [
    "string",
    "list",
    "map",
    "runtime",
    "resource",
    "endpoint",
    "same_twice",
    "template",
    "http",
    "cred",
    "through_cred",
];

fn every_reference() -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "v",
        r#"
target(name = "a", driver = "bash", out = "a.txt", run = "printf 1 > $OUT")
target(name = "b", driver = "bash", out = {"x": "x.txt", "y": "y.txt"}, run = "printf 2 > $OUT_X; printf 3 > $OUT_Y")
"#,
    );
    ws.write_file("c/t.in", "{{x}}");
    ws.write_build_file(
        "c",
        r#"
target(name = "string", driver = "bash", out = "o", run = "echo ${read://v:a} ${VAR:-x} $${read://v:a} $$ > $OUT")
target(name = "list", driver = "exec", out = "o",
       run = ["sh", "-c", "echo $0 $1 > o", "${read://v:a}", "${read://v:b|x}-${read://v:b|y}"])
target(name = "map", driver = "bash", out = "o", run = "echo $A $B > $OUT",
       env = {"A": "a=${read://v:a}", "B": "${A:-x}", "a.b": "${src://v:a}"},
       runtime_env = {"R": "${runtime_read://v:a}"})
target(name = "runtime", driver = "bash", out = "o",
       run = "echo ${runtime_read://v:a} ${read://v:a} ${src://v:b|x} -j${resource:cpu} > $OUT")
target(name = "resource", driver = "bash", out = "o", resources = {"cpu": 2, "memory": "1G"},
       run = "echo ${resource:cpu} ${resource:memory} > $OUT")
target(name = "endpoint", driver = "exec", entrypoint = True, run = ["d", "--listen=${endpoint:debug}", "${read://v:a}"],
       endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)})
target(name = "same_twice", driver = "bash", out = "o", run = ["echo ${read://v:a}", "echo ${read://v:a} > $OUT"])
target(name = "template", driver = "template", src = file("t.in"), out = "o",
       vars = {"x": "${read://v:a}/${resource:cpu}", "y": "$${read://v:a}"})
target(name = "http", driver = "http_fetch", url = "https://h.example/${read://v:a}/f", out = "f")
target(name = "cred", driver = "auth.credential",
       sources = [heph.auth.env(["REFERENCES_TOKEN"], present = {
           "env": {"T": "${references_token}", "ROLE": "x-${read://v:a}"},
           "files": {"F": "${read://v:b|x}"}})])
target(name = "through_cred", driver = "bash", out = "o", credentials = [":cred"], run = "echo ${read://v:a} > $OUT")
"#,
    );
    ws
}

/// A driver computes the same def hash from a config whose references heph split
/// and from the same config as text. This holds for every kind of reference and
/// every builtin driver that takes one. Otherwise the split would move keys.
#[tokio::test]
async fn a_template_hashes_as_its_text() -> anyhow::Result<()> {
    let ws = every_reference();
    let ctoken = hcore::hasync::StdCancellationToken::new();
    for name in TARGETS {
        let spec = ws.get_spec(&format!("//c:{name}")).await?;
        let split = hengine::engine::deferred::split_spec(&spec.spec)?.spec;
        assert!(!Arc::ptr_eq(&split, &spec.spec), "{name} is split");
        let driver = &ws.engine.drivers_by_name[&spec.driver].driver;
        let mut hashes = Vec::new();
        for target_spec in [Arc::clone(&spec.spec), split] {
            let def = driver
                .parse(
                    ParseRequest {
                        request_id: String::new(),
                        target_spec,
                    },
                    &ctoken,
                )
                .await?;
            hashes.push(def.target_def.hash);
        }
        assert_eq!(hashes[0], hashes[1], "{name}");
    }
    Ok(())
}

/// The error of running `addr`, flattened; panics when it runs.
async fn run_error(ws: &Workspace, addr: &str) -> String {
    match ws.run(addr).await {
        Ok(_) => panic!("{addr} ran"),
        Err(e) => format!("{e:#}"),
    }
}

/// heph refuses a reference in `transitive`, whatever the target's driver and
/// whoever consumes it. An escape and a shell's own forms are passed on.
#[tokio::test]
async fn transitive_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "g", driver = "group", deps = [], transitive = {"env": {"V": "${read://p:v}"}})
target(name = "b", driver = "bash", run = "true", transitive = {"env": {"V": "${A:-${read://p:v}}"}})
target(name = "param", driver = "bash", run = "true", params = {"x": heph.core.param(default = "1")},
       transitive = {"env": {"V": "$${read://p:v}"}})
target(name = "ok", driver = "bash", run = "true", transitive = {"env": {
    "V": "$${read://p:v} ${VAR:-x}", "W": "${secret://x}", "X": "${A:-${secret://x}} ${", "Y": "${secret://x"}})
target(name = "uses_g", driver = "bash", out = "o", deps = [":g"], run = "echo $V > $OUT")
target(name = "uses_ok", driver = "bash", out = "o", deps = [":ok"], run = 'printf "%s|" "$V" "$W" "$X" "$Y" > $OUT')
"#,
    );
    let refused = "//p:g: `transitive` has a reference in `env.V`, `${read://p:v}`; a consumer \
                   has no edge to its target. Put the value in the consumer's own options.";
    for addr in ["//p:g", "//p:uses_g"] {
        let e = run_error(&ws, addr).await;
        assert!(e.contains(refused), "{addr}: {e}");
    }
    let e = run_error(&ws, "//p:b").await;
    assert!(
        e.contains("`transitive.env.V` has `${read://` where"),
        "{e}"
    );
    ws.run("//p:param").await?;
    // A word heph does not know, and text that is no reference, arrive unchanged.
    let got = ws.run("//p:uses_ok").await?;
    assert_eq!(
        htestkit::artifact_string(&got),
        "$${read://p:v} ${VAR:-x}|${secret://x}|${A:-${secret://x}} ${|${secret://x|"
    );
    Ok(())
}

/// heph checks the spec that it is given, whatever provider the target is from.
/// Nothing fills in a param in `transitive`, so its text would reach every
/// consumer. In a target without params, `${param:x}` is a shell's own form.
#[tokio::test]
async fn a_param_in_any_providers_transitive_is_refused() -> anyhow::Result<()> {
    let target = |addr: &str| {
        let mut target = Target {
            addr: addr.to_owned(),
            driver: "bash".to_owned(),
            run: Some("true".to_owned()),
            ..Default::default()
        };
        let passed_on = Env {
            value: EnvValue::Literal("a-${param:x}".to_owned()),
            hash: true,
            append: false,
            append_prefix: String::new(),
        };
        target.transitive.env.insert("V".to_owned(), passed_on);
        target
    };
    let meta = TargetMeta::check(&MetaDecl {
        params: vec![("x".to_owned(), Some("1".to_owned()))],
        ..MetaDecl::default()
    })?;
    let meta = meta.meta.expect("declares params");
    let provider = FaultProvider::new(
        vec![target("//p:with"), target("//p:without")],
        Faults {
            meta: vec![(parse_addr("//p:with")?, Arc::new(meta))],
            ..Faults::default()
        },
    )?;
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    let def = async |addr: &str| {
        let engine = Arc::clone(&ws.engine);
        let state = engine.new_state();
        engine.get_def(state, &parse_addr(addr)?).await
    };
    let e = def("//p:with").await.map(drop).expect_err("a param");
    let e = format!("{e:#}");
    assert!(
        e.contains(
            "//p:with: `transitive` has a param in `env.V`, `${param:x}`; heph fills params \
             into the target's own options only."
        ),
        "{e}"
    );
    def("//p:without").await?;
    Ok(())
}

/// The `bash` driver treats a `${word://…}` that heph does not know as a mistake.
/// It is refused wherever it is in the target's options, before anything runs.
/// bash's own forms are not refused. The spelling that the error suggests gives
/// the text itself.
#[tokio::test]
async fn bash_refuses_an_unknown_word() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "run", driver = "bash", out = "o", run = "echo ${raed://p:v} > $OUT")
target(name = "list", driver = "bash", out = "o", run = ["true", "echo '${raed://p:v}' > $OUT"])
target(name = "nested", driver = "bash", out = "o", run = "echo ${v:-${raed://p:v}} > $OUT")
target(name = "value", driver = "bash", out = "o", env = {"A": "${v//a/b}", "B": "${raed://p:v}"}, run = "true")
target(name = "key", driver = "bash", out = "o", env = {"${raed://p:v}": "x"}, run = "true")
target(name = "beside", driver = "bash", out = "o", run = "echo ${read://p:v} ${raed://p:v} > $OUT")
target(name = "v", driver = "bash", out = "v", run = "printf 1.4 > $OUT")
target(name = "env", driver = "group", deps = [], transitive = {"env": {"PASSED": "on"}})
target(name = "text", driver = "bash", out = "o", deps = [":env"],
       run = "printf '%s|' \"$PASSED\" '$''{raed://p:v}' \"see \"'$''{raed://p:v}' > $OUT")
target(name = "fine", driver = "bash", out = "o", run = """set +u; v=1a2a3; u=http://h/p
printf '%s|' "${v}" "${w:-a}" "${v/a/b}" "${v//a/b}" "${v:1:2}" "${#v}" "${w:-http://x}" "${w:-${v}}" \
  "${u#*://}" "${u%%://*}" "${u/:\\/\\//-}" "${read://p:v}" > $OUT""")
"#,
    );
    for (name, at) in [
        ("run", "run"),
        ("list", "run[1]"),
        ("nested", "run"),
        ("value", "env.B"),
        ("key", "env"),
        ("beside", "run"),
    ] {
        let addr = format!("//p:{name}");
        let parsed = parse_addr(&addr)?;
        let def = Arc::clone(&ws.engine).get_def(ws.engine.new_state(), &parsed);
        let Err(e) = def.await else {
            panic!("{addr} has a def");
        };
        for e in [format!("{e:#}"), run_error(&ws, &addr).await] {
            let says = format!("{addr}: `{at}` has `${{raed://p:v}}`, which is no reference that");
            assert!(e.contains(&says), "{e}");
            assert!(e.contains("as `'$''{raed://p:v}'`"), "{e}");
        }
    }
    for (name, made) in [
        ("text", "on|${raed://p:v}|see ${raed://p:v}|"),
        (
            "fine",
            "1a2a3|a|1b2a3|1b2b3|a2|5|http://x|1a2a3|h/p|http|http-h/p|1.4|",
        ),
    ] {
        let addr = format!("//p:{name}");
        let result = ws.run(&addr).await?;
        assert_eq!(htestkit::artifact_string(&result), made, "{name}");
        // A def rebuilt with a dep's `transitive` keeps the flag.
        let parsed = parse_addr(&addr)?;
        let def = Arc::clone(&ws.engine).get_def(ws.engine.new_state(), &parsed);
        assert!(def.await?.target_def.strict_references, "{name}");
    }
    Ok(())
}

/// Every `${…}` that is not heph's belongs to the program, unless the driver
/// says otherwise. That includes a word heph does not know: alone, inside
/// another form, and beside a reference heph resolves. Without a reference, the
/// driver gets the same spec that the provider wrote, so the def hash is that of
/// the text. Behind the plugin interface the hash is the same, because every
/// byte arrives. The builtin `exec` can be parsed there but not run.
#[tokio::test]
async fn unknown_word_is_the_shells() -> anyhow::Result<()> {
    let mut hashes = Vec::new();
    for (seam, driver) in super::recorded_hashes::SEAMS {
        let exec = Box::new(heph::pluginexec::Driver::new_exec());
        let builder = htestkit::WorkspaceBuilder::new()?
            .with_provider(|init| {
                Box::new(heph::pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_managed_driver(driver("exec", exec)?);
        let ws = builder.build()?;
        ws.write_build_file(
            "p",
            r#"
SCRIPT = """set +u; v=1a2a3
printf '%s|' "${x://y}" "${w:-a}" "${v/a/b}" "${#v}" "${v//a/b}" "${w:-${x://y}z}" > $OUT"""
def script(name, out, text, env = {}):
    target(name = name, driver = "exec", out = out, env = env, run = ["/bin/bash", "-c", text])
script("v", "v", "printf 1.4 > $OUT")
script("shell", "o", SCRIPT)
script("beside", "o", SCRIPT + "; printf ${read://p:v} >> $OUT")
script("env", "o", 'printf "%s|" "$X" "$Y" > $OUT', {"X": "${secret://x}", "Y": "${A:-${secret://x}}"})
"#,
        );
        let shells = "|a|1b2a3|5|1b2b3|z|";
        let mut of_seam = Vec::new();
        for (name, made) in [
            ("shell", shells.to_owned()),
            ("beside", format!("{shells}1.4")),
            ("env", "${secret://x}|${A:-${secret://x}}|".to_owned()),
        ] {
            let addr = format!("//p:{name}");
            let spec = ws.get_spec(&addr).await?.spec.clone();
            let split = hengine::engine::deferred::split_spec(&spec)?.spec;
            assert_eq!(Arc::ptr_eq(&split, &spec), name != "beside", "{name}");
            let parsed = parse_addr(&addr)?;
            let def = Arc::clone(&ws.engine).get_def(ws.engine.new_state(), &parsed);
            of_seam.push(def.await?.target_def.hash.clone());
            if seam == "linked" {
                let result = ws.run(&addr).await?;
                assert_eq!(htestkit::artifact_string(&result), made, "{name}");
            }
        }
        hashes.push(of_seam);
    }
    assert_eq!(hashes[0], hashes[1]);
    Ok(())
}

/// Declares a `bash` target running text that came from the plugin's own
/// options, as a plugin that copies an option into a target does.
struct DeclareFn {
    option: String,
}

#[async_trait::async_trait]
impl PluginFn for DeclareFn {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let Some(Value::String(name)) = args.named.get("name").cloned() else {
            anyhow::bail!("rule: `name` must be a string");
        };
        let mut outcome = FnOutcome::from(Value::String(format!("//{}:{name}", ctx.pkg)));
        outcome.declare_target(DeclaredTarget {
            name,
            driver: "bash".to_string(),
            config: [
                ("run".to_string(), Value::String(self.option.clone())),
                ("out".to_string(), Value::String("o".to_string())),
            ]
            .into(),
            ..Default::default()
        });
        Ok(outcome)
    }
}

/// heph splits a plugin's text in the options of the target that holds it, like
/// any other text. Nothing resolves or refuses it before that.
#[tokio::test]
async fn option_copied_into_a_declared_target_is_split() -> anyhow::Result<()> {
    let option = "printf 'v=%s' '${read://p:v}' > $OUT".to_owned();
    let ws = workspace(
        htestkit::WorkspaceBuilder::new()?.with_plugin("copy", move |init| {
            function_parts(init, vec![rule_def(Arc::new(DeclareFn { option }))])
        }),
    )?;
    ws.write_build_file(
        "p",
        r#"
target(name = "v", driver = "bash", out = "v", run = "printf 1.4 > $OUT")
heph.copy.rule(name = "t")
"#,
    );
    let result = ws.run("//p:t").await?;
    assert_eq!(htestkit::artifact_string(&result), "v=1.4");
    Ok(())
}

/// A credential's `present` is split like any option; the options of its
/// sources take no reference.
#[tokio::test]
async fn credential_configs() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "v", driver = "bash", out = "v", run = "printf 1 > $OUT")
def cred(name, sources):
    target(name = name, driver = "auth.credential", sources = sources)
    target(name = "uses_" + name, driver = "bash", out = "o", credentials = [":" + name], run = "echo x > $OUT")
cred("source", [{"kind": "env", "names": ["${read://p:v}"], "present": {"env": {"T": "x"}}}])
cred("target", ["${read://p:v}"])
cred("unknown", [heph.auth.env(["TOK"], present = {"env": {"T": "${secret://x}"}})])
cred("key", [heph.auth.env(["TOK"], present = {"env": {"${read://p:v}": "x"}})])
"#,
    );
    for (name, says) in [
        ("source", "`${read://p:v}` is a deferred value reference"),
        ("target", "`${read://p:v}` is a deferred value reference"),
        // heph defines the format of a presentation, so it holds no shell text.
        ("unknown", "unknown template"),
        ("key", "${read://p:v}"),
    ] {
        for addr in [format!("//p:{name}"), format!("//p:uses_{name}")] {
            let addr = parse_addr(&addr)?;
            let err = match Arc::clone(&ws.engine)
                .get_def(ws.engine.new_state(), &addr)
                .await
            {
                Ok(_) => panic!("{addr}: def resolved"),
                Err(e) => format!("{e:#}"),
            };
            assert!(err.contains(says), "{addr}: {err}");
        }
    }
    Ok(())
}
