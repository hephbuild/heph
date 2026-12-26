//! The `template` driver: render a declared template file with declared
//! variables, and nothing else.
//!
//! Recipes reach for `sed -i` and `envsubst` to fill in a config file, which
//! puts the substitution in a shell — where it depends on the host's `sed`, on
//! quoting, and on whatever else is in scope. A template is a better shape for
//! that job, and it does not need a subprocess at all: the inputs are declared,
//! the output is declared, and the rendering happens in-process.
//!
//! The rendering itself, and the two safety properties that go with it, live in
//! `crates/template` — shared with the `tmpl` applet, because configuration that
//! exists in two places drifts.

use crate::raw_file::{hash_field, pkg_out, raw_file_response};
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, RunRequest, RunResponse, TargetAddr,
    targetdef::{
        Input, InputMode, InputOrigin, Output, TargetDef,
        path::{CodegenMode, Content, Path},
    },
};
use hplugin::htspec::Spec;
use htemplate::{TEMPLATE_FORMAT_VERSION, render};
use std::collections::BTreeMap;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "template";

/// What the def hash holds, bumped when that changes. Apart from
/// [`TEMPLATE_FORMAT_VERSION`], the renderer's, which every exec target's
/// def hash holds too.
///
/// 2: `src`'s address is no longer in it.
const DEF_FORMAT: &[u8] = b"template-def-v2\0";

/// Config for a `template` target. `#[derive(Spec)]` provides the parser and
/// the LSP schema.
#[derive(Spec)]
struct TemplateSpec {
    /// Address of the target whose single output file is the template (required).
    #[spec(required)]
    src: String,
    /// Output filename; defaults to the target name.
    #[spec(ty = ParamType::String)]
    out: Option<String>,
    /// Variables the template can reference by name. A value may be, or
    /// contain, a `${read://pkg:name}` deferred value.
    ///
    /// `Option` so that `None` means "no vars": a macro forwarding its own
    /// `vars=None` default is the common shape, and it parsed before `vars`
    /// became deferrable.
    #[spec(ty = ParamType::map(ParamType::String))]
    vars: Option<BTreeMap<String, Deferred<String>>>,
    /// Mark the rendered file executable.
    executable: bool,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(serde::Serialize)]
struct TemplateDef {
    out: String,
    /// Ordered, because this is hashed: the config arrives as a `HashMap`,
    /// whose iteration order is randomized per process, and an unordered fold
    /// would give the same target a different def hash on every run.
    ///
    /// Held unresolved. A `${read:…}` is substituted at run, by the host; the
    /// def — and so `heph inspect def` and the def hash — carries the reference
    /// as written.
    vars: BTreeMap<String, Deferred<String>>,
    executable: bool,
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        TemplateSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = TemplateSpec::from(&req.target_spec.config).context("parse template config")?;
        let out_rel = spec
            .out
            .unwrap_or_else(|| req.target_spec.addr.name.clone());
        let vars = spec.vars.unwrap_or_default();
        // `${src:}` is the sandbox path of an artifact, and this driver renders
        // in-process with no sandbox to stage one into — the host completes a
        // `${src:}` only in the managed-driver layer, so one here would fail at
        // run with a message blaming heph. Refused where the author wrote it.
        for (k, v) in &vars {
            if let Some(r) = hcore::template::first_ref_of(v.raw(), &[hcore::template::SRC_KIND]) {
                anyhow::bail!(
                    "`{}` in `vars.{k}`: the template driver renders without a sandbox, so \
                     there is no path for `${{src://…}}` to name. Use `${{read://…}}` for a \
                     producer's contents",
                    r.raw
                );
            }
        }

        let pkg = req.target_spec.addr.package.clone();
        let src = TargetAddr::parse(&spec.src, &pkg)
            .with_context(|| format!("parsing template src '{}'", spec.src))?;

        let def = TemplateDef {
            out: pkg_out(pkg.as_str(), out_rel),
            vars,
            executable: spec.executable,
        };

        // Every field by name, so a new one is hashed or says why not.
        let TemplateDef {
            out,
            vars,
            executable,
        } = &def;
        let mut h = Xxh3::new();
        h.update(DEF_FORMAT);
        h.update(&TEMPLATE_FORMAT_VERSION.to_le_bytes());
        h.update(req.target_spec.addr.format().as_bytes());
        hash_field(&mut h, out.as_bytes());
        h.update(&[u8::from(*executable)]);
        // Not `src`: its record in the key binds the template's bytes, and the
        // `|group` and `[filters]` that pick the file. The run names the
        // address only in errors, and a failure is never cached.
        // The *unresolved* text: a `${read:}` producer's bytes reach `hashin`
        // through the edge the host appends, so the def stays computable
        // without building anything — and a plain value hashes exactly as it
        // did before `vars` became deferrable.
        for (k, v) in vars {
            hash_field(&mut h, k.as_bytes());
            hash_field(&mut h, v.raw().as_bytes());
        }
        let hash = format!("{:016x}", h.digest()).into_bytes();
        let out = out.clone();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: vec![Input {
                    r#ref: src,
                    mode: InputMode::Standard,
                    origin_id: "template:src".to_string(),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                    origin: InputOrigin::Unspecified,
                    dep_name: "src".to_string(),
                }],
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
                hash,
                // Not in `hash` above: a declaration moves no key.
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let def = req.target.def::<TemplateDef>();
        let template = read_single_file(&req)?;
        let vars = def
            .vars
            .iter()
            .map(|(k, v)| Ok((k.clone(), req.resolve(v)?.to_string())))
            .collect::<anyhow::Result<BTreeMap<_, _>>>()
            .with_context(|| format!("template {}: resolving `vars`", req.target.addr.format()))?;
        let rendered = render(&template, &vars)
            .with_context(|| format!("template {}", req.target.addr.format()))?;
        Ok(raw_file_response(
            rendered.into_bytes(),
            &def.out,
            def.executable,
        ))
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("run_shell not implemented for the template driver")
    }
}

/// The template's text: the one file the `src` dep produced.
///
/// Requiring exactly one is the point. A `src` that resolves to several files
/// has no defensible answer — picking the first would depend on walk order —
/// so it is refused with the count, and a `src` that produced none names the
/// address that was supposed to produce it.
fn read_single_file(req: &RunRequest<'_, '_>) -> anyhow::Result<String> {
    use std::io::Read as _;

    let mut found: Option<(std::path::PathBuf, String)> = None;
    let mut extra: Vec<std::path::PathBuf> = Vec::new();
    for input in &req.inputs {
        for entry in input
            .artifact
            .content
            .walk()
            .with_context(|| format!("reading template from '{}'", input.source_addr))?
        {
            let entry = entry
                .with_context(|| format!("reading template entry from '{}'", input.source_addr))?;
            if let hcore::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry.kind {
                if found.is_some() {
                    extra.push(entry.path);
                    continue;
                }
                let mut text = String::new();
                data.read_to_string(&mut text).with_context(|| {
                    format!("template {:?} is not valid UTF-8", entry.path.display())
                })?;
                found = Some((entry.path, text));
            }
        }
    }

    match found {
        Some((path, text)) if extra.is_empty() => {
            let _ = path;
            Ok(text)
        }
        Some((path, _)) => anyhow::bail!(
            "`src` must produce exactly one file, but it produced {} — {:?} and {} more. \
             Point `src` at a single file target.",
            extra.len() + 1,
            path.display(),
            extra.len(),
        ),
        None => anyhow::bail!(
            "`src` produced no file to render — check that the address names a target \
             with a file output"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::Driver as EDriver;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn ctoken() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    fn config(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn vars(pairs: &[(&str, &str)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), s(v)))
                .collect(),
        )
    }

    async fn parse(addr: &str, cfg: HashMap<String, Value>) -> anyhow::Result<TargetDef> {
        Ok(Driver
            .parse(
                ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: Arc::new(TargetSpec {
                        addr: parse_addr(addr).unwrap(),
                        driver: DRIVER_NAME.to_string(),
                        config: cfg,
                        ..Default::default()
                    }),
                },
                &ctoken(),
            )
            .await?
            .target_def)
    }

    // ---- rendering ----

    // ---- parse / cache key ----

    #[tokio::test]
    async fn src_becomes_a_hashed_input() {
        // The template's bytes must reach the consumer's key, which is what
        // makes editing the template rebuild the rendered file.
        let def = parse(
            "//pkg:conf",
            config(&[("src", s(":conf.j2")), ("vars", vars(&[("a", "1")]))]),
        )
        .await
        .expect("parse");
        assert_eq!(def.inputs.len(), 1);
        assert_eq!(def.inputs[0].r#ref.r#ref.format(), "//pkg:conf.j2");
        assert!(def.inputs[0].hashed, "the template must be hashed");
    }

    /// `src` is keyed by its input record alone: renaming it, or moving it to
    /// another package, keeps the def hash. The input carries the group and
    /// the filters, which the record binds.
    #[tokio::test]
    async fn src_stays_out_of_the_def_hash() {
        let def = |src: &'static str| async move {
            parse("//pkg:conf", config(&[("src", s(src))]))
                .await
                .expect("parse")
        };
        let plain = def(":a").await.hash;
        for src in [":renamed", "//other:a", ":a|x", ":a[x.j2]"] {
            let def = def(src).await;
            assert_eq!(def.hash, plain, "{src}");
            assert_eq!(
                def.inputs[0].r#ref,
                TargetAddr::parse(src, &def.addr.package).expect("src")
            );
        }
    }

    #[tokio::test]
    async fn out_defaults_to_the_target_name_and_is_package_scoped() {
        let def = parse("//pkg:conf", config(&[("src", s(":conf.j2"))]))
            .await
            .expect("parse");
        let paths = &def.outputs[0].paths;
        assert!(matches!(&paths[0].content, Content::FilePath(p) if p == "pkg/conf"));
    }

    #[tokio::test]
    async fn changing_a_var_moves_the_def_hash() {
        // Variables are rendered into the output but are not an input's
        // hashout, so nothing else would invalidate the target.
        let a = parse(
            "//pkg:conf",
            config(&[("src", s(":conf.j2")), ("vars", vars(&[("port", "80")]))]),
        )
        .await
        .expect("parse");
        let b = parse(
            "//pkg:conf",
            config(&[("src", s(":conf.j2")), ("vars", vars(&[("port", "443")]))]),
        )
        .await
        .expect("parse");
        assert_ne!(a.hash, b.hash);
    }

    #[tokio::test]
    async fn the_def_hash_does_not_depend_on_var_iteration_order() {
        // `vars` arrives as a `HashMap`, whose order is randomized per process.
        // Hashing it unordered would give the same target a different key on
        // every run and never hit cache.
        let one = parse(
            "//pkg:conf",
            config(&[
                ("src", s(":conf.j2")),
                ("vars", vars(&[("a", "1"), ("b", "2"), ("c", "3")])),
            ]),
        )
        .await
        .expect("parse");
        let two = parse(
            "//pkg:conf",
            config(&[
                ("src", s(":conf.j2")),
                ("vars", vars(&[("c", "3"), ("a", "1"), ("b", "2")])),
            ]),
        )
        .await
        .expect("parse");
        assert_eq!(one.hash, two.hash);
    }

    /// Both pairs put the same bytes one after the other, if a name and its
    /// value, or two variables, have only a separator between them.
    #[tokio::test]
    async fn the_def_hash_tells_variables_apart_whatever_they_hold() {
        let hash = async |pairs: &[(&str, &str)]| {
            parse(
                "//pkg:conf",
                config(&[("src", s(":conf.j2")), ("vars", vars(pairs))]),
            )
            .await
            .expect("parse")
            .hash
        };
        assert_ne!(hash(&[("a", "b=c")]).await, hash(&[("a=b", "c")]).await);
        assert_ne!(
            hash(&[("a", "1\0b=2")]).await,
            hash(&[("a", "1"), ("b", "2")]).await
        );
    }

    #[test]
    fn the_schema_accepts_deferred_values() {
        // The host refuses a `${read:}` for any driver whose schema says no,
        // so this flag is what lets `vars` take one at all.
        assert!(Driver.schema().accepts_deferred);
    }

    /// I3: a `${runtime_read://…}` is a label, and `vars` is where `template`
    /// takes one. It parses, and the def hash covers the reference text: a
    /// different reference is a different key.
    #[tokio::test]
    async fn runtime_read_allowed_or_refused_per_driver() {
        let with = |v: &str| config(&[("src", s(":conf.j2")), ("vars", vars(&[("version", v)]))]);
        let one = parse("//pkg:conf", with("${runtime_read://infra:version}"))
            .await
            .expect("a runtime read in vars parses");
        let grp = parse("//pkg:conf", with("v${runtime_read://infra:version|txt}"))
            .await
            .expect("with a group, inside a literal");
        assert_ne!(one.hash, grp.hash, "the reference text is in the key");
    }

    #[tokio::test]
    async fn a_src_reference_in_vars_is_refused_at_parse() {
        // Nothing would ever complete it: `${src:}` is filled in by the
        // managed-driver layer, and this driver has no sandbox.
        let err = match parse(
            "//pkg:conf",
            config(&[
                ("src", s(":conf.j2")),
                ("vars", vars(&[("bin", "${src://tools:cli}")])),
            ]),
        )
        .await
        {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("a `${{src:}}` in vars must not parse"),
        };
        assert!(err.contains("vars.bin"), "names the variable: {err}");
        assert!(
            err.contains("${read://"),
            "points at the alternative: {err}"
        );
    }

    #[tokio::test]
    async fn declared_resources_reach_the_def_and_not_the_hash() {
        let plain = parse("//pkg:conf", config(&[("src", s(":conf.j2"))]))
            .await
            .expect("parse");
        assert!(plain.resources.is_empty(), "undeclared: the engine default");
        let declared = parse(
            "//pkg:conf",
            config(&[
                ("src", s(":conf.j2")),
                (
                    "resources",
                    Value::Map([("cpu".to_string(), Value::Int(2))].into()),
                ),
            ]),
        )
        .await
        .expect("parse");
        assert_eq!(declared.resources.declared("cpu"), Some("2"));
        assert_eq!(declared.hash, plain.hash);
    }

    #[tokio::test]
    async fn vars_none_means_no_vars() {
        // `def conf(name, vars = None): target(..., vars = vars)` — a macro
        // forwarding its default. It parsed before `vars` became deferrable.
        let none = parse(
            "//pkg:conf",
            config(&[("src", s(":conf.j2")), ("vars", Value::Null())]),
        )
        .await
        .expect("`vars = None` parses");
        let absent = parse("//pkg:conf", config(&[("src", s(":conf.j2"))]))
            .await
            .expect("parse");
        assert_eq!(none.hash, absent.hash);
    }

    #[tokio::test]
    async fn a_shell_form_in_vars_is_a_plain_value() {
        // Only an absolute-address `${src:…}` is heph's; `${src:0:3}` is just
        // text a config file might legitimately contain.
        parse(
            "//pkg:conf",
            config(&[
                ("src", s(":conf.j2")),
                ("vars", vars(&[("cut", "${src:0:3}")])),
            ]),
        )
        .await
        .expect("a bash-style expansion is not a reference");
    }

    #[tokio::test]
    async fn a_missing_src_is_rejected_at_parse() {
        let err = match parse("//pkg:conf", config(&[])).await {
            Err(e) => e,
            Ok(_) => panic!("a template with no `src` must not parse"),
        };
        assert!(format!("{err:#}").contains("src"), "{err:#}");
    }
}
