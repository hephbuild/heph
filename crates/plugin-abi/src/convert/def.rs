//! A target as its driver has read it (`TargetDef` of `def.proto`).
//! [`super::input`] converts its inputs.

use super::addr::{addr_from_pb, addr_to_pb, check_addr};
use super::input::{input_from_pb, input_to_pb};
use super::{
    check_inside, each, from_msg, known, missing, once, required, required_enum, unless_empty,
};
use crate::limits::GROUP_MAX_BYTES;
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use buffa::EnumValue;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    CacheConfig, DependentsKey, Entrypoint, FailureOutput, Output, RawDef, RawDefBytes, TargetDef,
    Workdir,
};
use hplugin::driver::{MaxAgeLocal, Resources, Timeout};
use std::sync::Arc;

/// Two fields are not sent: `pty`, which nothing in heph reads, and `demand`,
/// which the engine works out from `resources`.
pub fn target_def_to_pb(td: &TargetDef) -> anyhow::Result<pb::TargetDef> {
    take_apart!(let TargetDef {
        addr,
        labels,
        raw_def,
        inputs,
        outputs,
        failure_outputs,
        support_files,
        cache,
        entrypoint,
        pty: _,
        hash,
        transparent,
        resources,
        demand: _,
        timeout,
        strict_references,
    } = td);
    (|| {
        anyhow::Ok(pb::TargetDef {
            addr: addr_to_pb(addr).context("TargetDef.addr")?.into(),
            labels: labels.clone(),
            raw_def: Some(raw_def_to_bytes(raw_def)?),
            inputs: each(inputs, "TargetDef.inputs", input_to_pb)?,
            outputs: outputs.iter().map(output_to_pb).collect(),
            support_files: support_files.iter().map(path_to_pb).collect(),
            cache: cache_config_to_pb(cache).into(),
            def_hash: Some(hash.clone()),
            transparent: transparent.then_some(true),
            entrypoint: entrypoint.as_ref().map(entrypoint_to_pb).into(),
            resources: resources
                .iter()
                .map(|(pool, amount)| (pool.to_string(), amount.to_owned()))
                .collect(),
            timeout_ms: timeout.map(Timeout::as_millis),
            failure_outputs: failure_outputs.iter().map(failure_output_to_pb).collect(),
            strict_references: strict_references.then_some(true),
            __buffa_unknown_fields: Default::default(),
        })
    })()
    .with_context(|| format!("the def of {addr}"))
}

/// A def that a plugin's driver sent.
pub fn target_def_from_pb(td: pb::TargetDef) -> anyhow::Result<TargetDef> {
    let def = target_def_from_heph(td)?;
    check_def(&def).with_context(|| format!("the def of {}", def.addr))?;
    Ok(def)
}

/// What heph's store and its cache need of a def. Only heph checks it. A plugin
/// does not, because a later heph may accept and send a def that this check
/// refuses.
fn check_def(td: &TargetDef) -> anyhow::Result<()> {
    each(&td.inputs, "TargetDef.inputs", |input| {
        check_addr(&input.r#ref.r#ref).context("Input.ref")
    })?;
    each(&td.outputs, "TargetDef.outputs", |output| {
        let Output { group, paths, .. } = output;
        check_group(group, "Output.group")?;
        // heph names the archive it collects after the group. An output that the run hands over
        // itself has its own name, so there `linux/arm64` is a valid group.
        if group.contains('/') && paths.iter().any(|path| path.collect) {
            bail!("Output.group is {group:?}, and a group that heph collects has no `/`");
        }
        Ok(())
    })?;
    once(
        td.outputs.iter().map(|o| o.group.as_str()),
        "TargetDef.outputs",
    )?;
    each(&td.failure_outputs, "TargetDef.failure_outputs", |output| {
        let group = &output.group;
        check_group(group, "FailureOutput.group")?;
        // heph refuses it from every driver, including its own.
        if group.contains('/') {
            bail!(
                "FailureOutput.group is {group:?}, and a group of what a failure keeps has no `/`"
            );
        }
        Ok(())
    })?;
    once(
        td.failure_outputs.iter().map(|o| o.group.as_str()),
        "TargetDef.failure_outputs",
    )?;
    let pools = td.resources.iter();
    Resources::try_from_pairs(pools.map(|(pool, amount)| (pool.to_string(), amount.to_owned())))
        .context("TargetDef.resources")?;
    Ok(())
}

/// The rule for the group of an output and for the group of a failure output.
fn check_group(group: &str, field: &str) -> anyhow::Result<()> {
    if group.len() > GROUP_MAX_BYTES || group.contains('\0') {
        bail!(
            "{field} is {group:?}, and a group has at most {GROUP_MAX_BYTES} bytes and no zero byte"
        );
    }
    Ok(())
}

/// A def that heph sent to a plugin's driver.
pub fn target_def_from_heph(td: pb::TargetDef) -> anyhow::Result<TargetDef> {
    let pb::TargetDef {
        addr,
        labels,
        raw_def,
        inputs,
        outputs,
        support_files,
        cache,
        def_hash,
        transparent,
        entrypoint,
        resources,
        timeout_ms,
        failure_outputs,
        strict_references,
        __buffa_unknown_fields: _,
    } = td;
    let addr = from_msg(addr, "TargetDef.addr", addr_from_pb)?;
    (|| {
        anyhow::Ok(made!(TargetDef::new(addr: addr.clone()) {
            labels,
            raw_def: raw_def_from_bytes(required(raw_def, "TargetDef.raw_def")?),
            inputs: each(inputs, "TargetDef.inputs", input_from_pb)?,
            outputs: each(outputs, "TargetDef.outputs", output_from_pb)?,
            failure_outputs: each(
                failure_outputs,
                "TargetDef.failure_outputs",
                failure_output_from_pb,
            )?,
            support_files: each(support_files, "TargetDef.support_files", path_from_pb)?,
            cache: from_msg(cache, "TargetDef.cache", cache_config_from_pb)?,
            entrypoint: entrypoint
                .into_option()
                .map(entrypoint_from_pb)
                .transpose()
                .context("TargetDef.entrypoint")?,
            pty: false,
            hash: required(def_hash, "TargetDef.def_hash")?,
            transparent: transparent.unwrap_or(false),
            resources: Resources::received(resources),
            demand: Default::default(),
            timeout: timeout_ms
                .map(Timeout::from_millis)
                .transpose()
                .context("TargetDef.timeout_ms")?,
            strict_references: strict_references.unwrap_or(false),
        }))
    })()
    .with_context(|| format!("the def of {addr}"))
}

// ---- In a run ----

/// The def for `RunRequest.target`: without the fields that `def.proto` calls
/// absent in a run.
pub fn run_def_to_pb(td: &TargetDef) -> anyhow::Result<pb::TargetDef> {
    let mut td = target_def_to_pb(td)?;
    leave_out(&mut td);
    Ok(td)
}

/// The def that came for a run. The fields that are absent in a run hold
/// defaults, not the target's values. Wrap the def with
/// [`RunDef::sent`](hplugin::driver::RunDef::sent), which marks it as partial.
pub fn run_def_from_pb(mut td: pb::TargetDef) -> anyhow::Result<TargetDef> {
    leave_out(&mut td);
    td.cache = cache_config_to_pb(&CacheConfig::off()).into();
    for path in paths(&mut td) {
        path.codegen_mode = Some(pb::CodegenMode::None.into());
    }
    target_def_from_heph(td)
}

fn leave_out(td: &mut pb::TargetDef) {
    for path in paths(td) {
        path.codegen_mode = None;
    }
    for input in &mut td.inputs {
        input.tool_hint = None;
        input.declared = None.into();
        input.dep_name = None;
    }
    td.labels = Vec::new();
    td.cache = None.into();
    td.resources = Default::default();
    td.timeout_ms = None;
    td.failure_outputs = Vec::new();
    td.strict_references = None;
}

fn paths(td: &mut pb::TargetDef) -> impl Iterator<Item = &mut pb::Path> {
    let outputs = td.outputs.iter_mut().flat_map(|output| &mut output.paths);
    outputs.chain(&mut td.support_files)
}

// ---- The driver's own form ----

/// A driver's form of a target that [`RawDefBytes`] can't hold as it arrived,
/// because it is not JSON or has space around it. heph keeps the bytes: the
/// schema promises to give them back unchanged and never to read them.
struct OpaqueDef(Vec<u8>);

/// What `heph inspect def` shows of it.
impl serde::Serialize for OpaqueDef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&format_args!("{} bytes of the driver's", self.0.len()))
    }
}

fn raw_def_to_bytes(raw: &Arc<dyn RawDef>) -> anyhow::Result<Vec<u8>> {
    let any = RawDef::as_any(raw.as_ref());
    if let Some(json) = any.downcast_ref::<RawDefBytes>() {
        return Ok(json.json().as_bytes().to_vec());
    }
    if let Some(OpaqueDef(bytes)) = any.downcast_ref() {
        return Ok(bytes.clone());
    }
    serde_json::to_vec(&**raw).context("writing TargetDef.raw_def")
}

fn raw_def_from_bytes(bytes: Vec<u8>) -> Arc<dyn RawDef> {
    match RawDefBytes::from_json_slice(&bytes) {
        Ok(json) if json.json().as_bytes() == bytes => Arc::new(json),
        _ => Arc::new(OpaqueDef(bytes)),
    }
}

// ---- What a run writes ----

fn output_to_pb(o: &Output) -> pb::Output {
    take_apart!(let Output { group, paths } = o);
    pb::Output {
        group: unless_empty(group),
        paths: paths.iter().map(path_to_pb).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn output_from_pb(o: pb::Output) -> anyhow::Result<Output> {
    let pb::Output {
        group,
        paths,
        __buffa_unknown_fields: _,
    } = o;
    let group = group.unwrap_or_default();
    let paths: Vec<Path> = each(paths, "Output.paths", path_from_pb)?;
    Ok(made!(Output::new(group, paths)))
}

fn path_to_pb(p: &Path) -> pb::Path {
    take_apart!(let Path {
        content,
        codegen_tree,
        collect,
    } = p);
    pb::Path {
        content: match content {
            Content::FilePath(p) => Some(pb::path::Content::FilePath(p.clone())),
            Content::DirPath(p) => Some(pb::path::Content::DirPath(p.clone())),
            Content::Glob(p) => Some(pb::path::Content::Glob(p.clone())),
            #[cfg(not(feature = "in-tree"))]
            _ => None,
        },
        codegen_mode: Some(
            match codegen_tree {
                CodegenMode::None => pb::CodegenMode::None,
                CodegenMode::Copy => pb::CodegenMode::Copy,
                variant!(CodegenMode::InPlace {
                    write_on_failure: true,
                }) => pb::CodegenMode::InPlace,
                variant!(CodegenMode::InPlace {
                    write_on_failure: false,
                }) => pb::CodegenMode::InPlaceOnSuccess,
                #[cfg(not(feature = "in-tree"))]
                _ => pb::CodegenMode::Unspecified,
            }
            .into(),
        ),
        collect: Some(*collect),
        __buffa_unknown_fields: Default::default(),
    }
}

fn path_from_pb(p: pb::Path) -> anyhow::Result<Path> {
    let pb::Path {
        content,
        codegen_mode,
        collect,
        __buffa_unknown_fields: _,
    } = p;
    Ok(made!(Path::new(
        content: match required(content, "Path.content")? {
            pb::path::Content::FilePath(p) => file_path(p, "Path.file_path")?,
            pb::path::Content::DirPath(p) => dir_path(p, "Path.dir_path")?,
            pb::path::Content::Glob(p) => glob(p, "Path.glob")?,
        },
    ) {
        codegen_tree: match required_enum(codegen_mode, "Path.codegen_mode")? {
            pb::CodegenMode::Unspecified => bail!(missing("Path.codegen_mode")),
            pb::CodegenMode::None => CodegenMode::None,
            pb::CodegenMode::Copy => CodegenMode::Copy,
            pb::CodegenMode::InPlace => CodegenMode::in_place(true),
            pb::CodegenMode::InPlaceOnSuccess => CodegenMode::in_place(false),
        },
        collect: required(collect, "Path.collect")?,
    }))
}

fn file_path(path: String, field: &'static str) -> anyhow::Result<Content> {
    check_inside(path.as_bytes(), field)?;
    Ok(Content::FilePath(path))
}

fn dir_path(path: String, field: &'static str) -> anyhow::Result<Content> {
    check_inside(path.as_bytes(), field)?;
    Ok(Content::DirPath(path))
}

fn glob(pattern: String, field: &'static str) -> anyhow::Result<Content> {
    check_inside(pattern.as_bytes(), field)?;
    Ok(Content::Glob(pattern))
}

fn failure_output_to_pb(o: &FailureOutput) -> pb::FailureOutput {
    take_apart!(let FailureOutput { group, paths } = o);
    let content = |c: &Content| match c {
        Content::FilePath(p) => Some(pb::path_content::Content::FilePath(p.clone())),
        Content::DirPath(p) => Some(pb::path_content::Content::DirPath(p.clone())),
        Content::Glob(p) => Some(pb::path_content::Content::Glob(p.clone())),
        #[cfg(not(feature = "in-tree"))]
        _ => None,
    };
    pb::FailureOutput {
        group: unless_empty(group),
        paths: paths
            .iter()
            .map(|c| pb::PathContent {
                content: content(c),
                __buffa_unknown_fields: Default::default(),
            })
            .collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn failure_output_from_pb(o: pb::FailureOutput) -> anyhow::Result<FailureOutput> {
    let pb::FailureOutput {
        group,
        paths,
        __buffa_unknown_fields: _,
    } = o;
    let group = group.unwrap_or_default();
    Ok(made!(FailureOutput::new(
        group,
        paths: each(paths, "FailureOutput.paths", |p| {
            let pb::PathContent {
                content,
                __buffa_unknown_fields: _,
            } = p;
            match required(content, "PathContent.content")? {
                pb::path_content::Content::FilePath(p) => file_path(p, "PathContent.file_path"),
                pb::path_content::Content::DirPath(p) => dir_path(p, "PathContent.dir_path"),
                pb::path_content::Content::Glob(p) => glob(p, "PathContent.glob"),
            }
        })?,
    )))
}

// ---- How it is kept, and how it is started ----

fn cache_config_to_pb(c: &CacheConfig) -> pb::CacheConfig {
    take_apart!(let CacheConfig {
        enabled,
        remote_enabled,
        history,
        max_age_local,
        dependents_key,
    } = c);
    pb::CacheConfig {
        enabled: Some(*enabled),
        remote_enabled: Some(*remote_enabled),
        history: Some(*history),
        max_age_local_ms: max_age_local.map(MaxAgeLocal::as_millis),
        dependents_key: match dependents_key {
            DependentsKey::Hashout => None,
            DependentsKey::Hashin => Some(pb::DependentsKey::Hashin.into()),
            #[cfg(not(feature = "in-tree"))]
            _ => Some(pb::DependentsKey::Unspecified.into()),
        },
        __buffa_unknown_fields: Default::default(),
    }
}

fn cache_config_from_pb(c: pb::CacheConfig) -> anyhow::Result<CacheConfig> {
    let pb::CacheConfig {
        enabled,
        remote_enabled,
        history,
        max_age_local_ms,
        dependents_key,
        __buffa_unknown_fields: _,
    } = c;
    Ok(made!(CacheConfig::off() {
        enabled: required(enabled, "CacheConfig.enabled")?,
        remote_enabled: required(remote_enabled, "CacheConfig.remote_enabled")?,
        history: required(history, "CacheConfig.history")?,
        max_age_local: max_age_local_ms
            .map(MaxAgeLocal::from_millis)
            .transpose()
            .context("CacheConfig.max_age_local_ms")?,
        dependents_key: match dependents_key {
            None => DependentsKey::Hashout,
            Some(key) => match known(key, "CacheConfig.dependents_key")? {
                pb::DependentsKey::Unspecified => bail!(missing("CacheConfig.dependents_key")),
                pb::DependentsKey::Hashin => DependentsKey::Hashin,
            },
        },
    }))
}

fn entrypoint_to_pb(e: &Entrypoint) -> pb::Entrypoint {
    take_apart!(let Entrypoint {
        accepts_args,
        workdir,
        offers_pty,
    } = e);
    pb::Entrypoint {
        accepts_args: accepts_args.then_some(true),
        workdir: Some(EnumValue::from(match workdir {
            Workdir::Caller => pb::EntrypointWorkdir::Caller,
            Workdir::TreeRoot => pb::EntrypointWorkdir::TreeRoot,
            Workdir::Sandbox => pb::EntrypointWorkdir::Sandbox,
            Workdir::TreePackage => pb::EntrypointWorkdir::TreePackage,
            #[cfg(not(feature = "in-tree"))]
            _ => pb::EntrypointWorkdir::Unspecified,
        })),
        offers_pty: offers_pty.then_some(true),
        __buffa_unknown_fields: Default::default(),
    }
}

fn entrypoint_from_pb(e: pb::Entrypoint) -> anyhow::Result<Entrypoint> {
    let pb::Entrypoint {
        accepts_args,
        workdir,
        offers_pty,
        __buffa_unknown_fields: _,
    } = e;
    let workdir = match required_enum(workdir, "Entrypoint.workdir")? {
        pb::EntrypointWorkdir::Unspecified => bail!(missing("Entrypoint.workdir")),
        pb::EntrypointWorkdir::Caller => Workdir::Caller,
        pb::EntrypointWorkdir::TreeRoot => Workdir::TreeRoot,
        pb::EntrypointWorkdir::Sandbox => Workdir::Sandbox,
        pb::EntrypointWorkdir::TreePackage => Workdir::TreePackage,
    };
    let mut entrypoint = Entrypoint::new(accepts_args.unwrap_or(false), workdir);
    entrypoint.offers_pty = offers_pty.unwrap_or(false);
    Ok(entrypoint)
}

#[cfg(test)]
mod tests {
    use super::super::addr::tests::{addr, rich_addr};
    use super::super::input::tests::{every_input, hashed_bytes};
    use super::super::testing::{refused, sent};
    use super::*;
    use hplugin::driver::{RunDef, RunDefInput, RunDefPath};
    use std::collections::BTreeMap;

    fn path(content: Content, codegen_tree: CodegenMode, collect: bool) -> Path {
        Path {
            content,
            codegen_tree,
            collect,
        }
    }

    fn file(p: &str) -> Content {
        Content::FilePath(p.to_owned())
    }

    fn dir(p: &str) -> Content {
        Content::DirPath(p.to_owned())
    }

    fn pattern(p: &str) -> Content {
        Content::Glob(p.to_owned())
    }

    fn in_place(write_on_failure: bool) -> CodegenMode {
        CodegenMode::InPlace { write_on_failure }
    }

    fn full_def() -> TargetDef {
        TargetDef {
            addr: rich_addr(),
            labels: vec!["b".to_owned(), "a".to_owned(), "b".to_owned()],
            raw_def: Arc::new(serde_json::json!({"cmd": "echo"})),
            inputs: every_input(),
            outputs: vec![
                Output {
                    group: String::new(),
                    paths: vec![path(file("p/f"), CodegenMode::None, false)],
                },
                Output {
                    group: "g".repeat(128),
                    paths: vec![
                        path(dir("p/d/"), CodegenMode::Copy, true),
                        path(dir("p/e"), CodegenMode::None, true),
                        path(pattern("p/**/*.go"), in_place(true), false),
                        path(pattern("[*]"), in_place(false), true),
                    ],
                },
                Output {
                    group: "none".to_owned(),
                    paths: vec![],
                },
            ],
            failure_outputs: vec![
                FailureOutput {
                    group: String::new(),
                    paths: vec![file("p/junit.xml")],
                },
                FailureOutput {
                    group: "a.b".to_owned(),
                    paths: vec![dir("p/r/"), pattern("p/**/*.png")],
                },
            ],
            support_files: vec![path(file("s"), CodegenMode::None, true)],
            cache: CacheConfig {
                enabled: true,
                remote_enabled: false,
                history: u32::MAX,
                max_age_local: Some(MaxAgeLocal::from_millis(86_400_001).expect("an age")),
                dependents_key: DependentsKey::Hashin,
            },
            entrypoint: Some(Entrypoint::new(true, Workdir::Sandbox).with_pty()),
            pty: false,
            hash: vec![0xde, 0xad, 0, 1],
            transparent: true,
            resources: Resources::try_from_pairs([
                ("cpu".to_owned(), "0.50".to_owned()),
                ("memory".to_owned(), "2G".to_owned()),
            ])
            .expect("resources"),
            demand: Default::default(),
            timeout: Some(Timeout::from_millis(1).expect("a timeout")),
            strict_references: true,
        }
    }

    /// Unlikely values that heph still accepts from a driver that is linked in.
    fn odd_def() -> TargetDef {
        let paths = |written: &[&str], content: fn(&str) -> Content| -> Vec<_> {
            let path = |p: &&str| path(content(p), CodegenMode::None, true);
            written.iter().map(path).collect()
        };
        let output = |group: &str, paths| Output {
            group: group.to_owned(),
            paths,
        };
        let pools = ('a'..='p').map(|c| (c.to_string().repeat(64), " 1.5e3 é".to_owned()));
        TargetDef {
            addr: addr("a b/é", "..", &[("k", "a=b,\n\0")]),
            labels: vec![String::new(), "a b\n".to_owned()],
            raw_def: Arc::new(serde_json::Value::Null),
            outputs: vec![
                output("", paths(&["./x", "a//b", "a/../b", "a b\n", "x/"], file)),
                output(" ", paths(&[".", "./", "d//", "a/.."], dir)),
                output("..", paths(&["./**", "[", "{a,b}//*"], pattern)),
            ],
            failure_outputs: vec![FailureOutput {
                group: "a b\n".to_owned(),
                paths: vec![file("./x"), dir("."), pattern("*")],
            }],
            support_files: paths(&["./x", "x/", "a//b"], file),
            cache: CacheConfig {
                enabled: false,
                remote_enabled: true,
                history: 0,
                max_age_local: Some(MaxAgeLocal::from_millis(u64::MAX).expect("an age")),
                ..CacheConfig::off()
            },
            hash: vec![0; 300],
            resources: Resources::try_from_pairs(pools).expect("resources"),
            timeout: Some(Timeout::from_millis(u64::MAX).expect("a timeout")),
            ..empty_def()
        }
    }

    fn empty_def() -> TargetDef {
        TargetDef {
            addr: addr("", "t", &[]),
            ..Default::default()
        }
    }

    fn there_and_back(td: &TargetDef) -> TargetDef {
        target_def_from_pb(sent(&target_def_to_pb(td).expect("goes out"))).expect("comes back")
    }

    /// Every field is named, so whoever adds one has to decide whether a run gets it.
    #[test]
    fn a_run_gets_what_the_key_covers_and_no_more() {
        let whole = target_def_to_pb(&full_def()).expect("goes out");
        let pb::TargetDef {
            addr,
            labels,
            raw_def,
            inputs,
            outputs,
            support_files,
            cache,
            def_hash,
            transparent,
            entrypoint,
            resources,
            timeout_ms,
            failure_outputs,
            strict_references,
            __buffa_unknown_fields: _,
        } = run_def_to_pb(&full_def()).expect("goes out");
        assert_eq!(addr, whole.addr);
        assert_eq!(raw_def, whole.raw_def);
        assert_eq!(def_hash, whole.def_hash);
        assert_eq!(transparent, whole.transparent);
        assert_eq!(entrypoint, whole.entrypoint);
        assert_eq!(labels, Vec::<String>::new());
        assert_eq!(cache.into_option(), None);
        assert!(resources.is_empty(), "{resources:?}");
        assert_eq!(timeout_ms, None);
        assert_eq!(failure_outputs, Vec::new());
        assert_eq!(strict_references, None);

        assert_eq!(inputs.len(), whole.inputs.len());
        for (sent, whole) in inputs.into_iter().zip(whole.inputs) {
            let without = pb::Input {
                tool_hint: None,
                declared: None.into(),
                dep_name: None,
                ..whole
            };
            assert_eq!(sent, without);
        }
        let paths = |outputs: Vec<pb::Output>, support_files: Vec<pb::Path>| {
            let outputs = outputs.into_iter().flat_map(|o| o.paths);
            Vec::from_iter(outputs.chain(support_files))
        };
        let sent = paths(outputs, support_files);
        let whole = paths(whole.outputs, whole.support_files);
        assert_eq!(sent.len(), whole.len());
        for (sent, whole) in sent.into_iter().zip(whole) {
            let without = pb::Path {
                codegen_mode: None,
                ..whole
            };
            assert_eq!(sent, without);
        }
    }

    /// The plugin's author reads the def through [`RunDef`]. A runner is known by its input's role,
    /// which is sent.
    #[test]
    fn a_run_shows_the_def_it_was_sent() {
        let def = full_def();
        let came = sent(&run_def_to_pb(&def).expect("goes out"));
        let came = run_def_from_pb(came).expect("comes in");
        let (whole, sent) = (RunDef::from(&def), RunDef::sent(&came));

        assert_eq!(sent.addr, whole.addr);
        assert_eq!(sent.hash, whole.hash);
        assert_eq!(sent.entrypoint, whole.entrypoint);
        assert_eq!(sent.transparent, whole.transparent);
        let inputs = |def: RunDef<'_>| {
            let input =
                |i: RunDefInput<'_>| (i.origin_id.to_owned(), i.hashed, i.runtime, i.is_runner);
            Vec::from_iter(def.inputs().map(input))
        };
        assert_eq!(inputs(sent), inputs(whole));
        assert!(sent.inputs().any(|input| input.is_runner));
        let outputs = |def: RunDef<'_>| {
            let paths = |paths: &mut dyn Iterator<Item = RunDefPath<'_>>| {
                Vec::from_iter(paths.map(|p| (format!("{:?}", p.content), p.collect)))
            };
            let outputs = def
                .outputs()
                .map(|o| (o.group().to_owned(), paths(&mut o.paths())));
            (Vec::from_iter(outputs), paths(&mut def.support_files()))
        };
        assert_eq!(outputs(sent), outputs(whole));

        let labels = &whole.whole().expect("heph's own").labels;
        assert_eq!(labels, &def.labels);
        let refused = sent.whole().err().expect("no more than that came");
        assert!(refused.to_string().contains("raw_def"), "{refused:#}");
    }

    /// Everything that a def holds: its JSON, then the fields that serde leaves out.
    fn shown(td: &TargetDef) -> String {
        let json = serde_json::to_string_pretty(td).expect("json");
        let origins: Vec<_> = td.inputs.iter().map(|i| i.origin).collect();
        format!("{json}\n{origins:?}\n{:?}", td.entrypoint)
    }

    /// All the bytes that heph's types put into a hash.
    fn into_a_hash(td: &TargetDef) -> Vec<u8> {
        let paths: Vec<_> = td.outputs.iter().map(|o| (&o.group, &o.paths)).collect();
        hashed_bytes(&(
            &td.addr,
            &td.inputs,
            paths,
            &td.support_files,
            &td.entrypoint,
            &td.hash,
        ))
    }

    #[test]
    fn a_def_comes_back_the_same() {
        for td in [full_def(), odd_def(), empty_def()] {
            let back = there_and_back(&td);
            assert_eq!(shown(&back), shown(&td));
            assert_eq!(into_a_hash(&back), into_a_hash(&td));
        }
    }

    /// If `remote_enabled` were always read as false, every result of a plugin's driver would stay
    /// on this machine. If it were always read as true, a result that its author keeps local would
    /// be shared.
    #[test]
    fn whether_a_result_is_kept_and_whether_it_is_shared_come_back() {
        for (enabled, remote_enabled) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut td = empty_def();
            td.cache.enabled = enabled;
            td.cache.remote_enabled = remote_enabled;
            let back = there_and_back(&td).cache;
            assert_eq!(
                (back.enabled, back.remote_enabled),
                (enabled, remote_enabled)
            );
        }
    }

    #[test]
    fn every_workdir_and_flag_of_an_entrypoint_comes_back() {
        for workdir in [
            Workdir::Caller,
            Workdir::TreeRoot,
            Workdir::Sandbox,
            Workdir::TreePackage,
        ] {
            for (args, pty) in [(false, false), (true, false), (false, true)] {
                let mut e = Entrypoint::new(args, workdir);
                e.offers_pty = pty;
                let back = entrypoint_from_pb(sent(&entrypoint_to_pb(&e))).expect("comes back");
                assert_eq!(back, e);
            }
        }
    }

    /// The driver gets back the bytes it sent, whatever they are.
    #[test]
    fn a_raw_def_comes_back_byte_for_byte() {
        for bytes in [
            &br#"{"z": 1, "a": [1.50]}"#[..],
            b" {} \n",
            b"",
            b"\0\xff not json",
        ] {
            let m = pb::TargetDef {
                raw_def: Some(bytes.to_vec()),
                ..target_def_to_pb(&empty_def()).expect("goes out")
            };
            let held = target_def_from_pb(sent(&m)).expect("comes in");
            // `heph inspect def` can show it.
            serde_json::to_string(&held).expect("json");
            let back = target_def_to_pb(&held).expect("goes back");
            assert_eq!(back.raw_def.as_deref(), Some(bytes));
        }
    }

    #[test]
    fn what_a_def_is_refused_for() {
        let with = |f: &dyn Fn(&mut pb::TargetDef)| {
            let mut m = target_def_to_pb(&empty_def()).expect("goes out");
            f(&mut m);
            target_def_from_pb(m)
        };
        let of = |says: &str| format!("the def of //:t: {says}");
        refused(
            target_def_from_pb(pb::TargetDef::default()),
            "TargetDef.addr is missing",
        );
        for (got, says) in [
            (with(&|m| m.raw_def = None), "TargetDef.raw_def is missing"),
            (
                with(&|m| m.def_hash = None),
                "TargetDef.def_hash is missing",
            ),
            (
                with(&|m| m.cache = Default::default()),
                "TargetDef.cache is missing",
            ),
            (
                with(&|m| m.inputs = vec![pb::Input::default()]),
                "TargetDef.inputs[0]: Input.ref is missing",
            ),
        ] {
            refused(got, &of(says));
        }
        for (got, field) in [
            (with(&|m| m.timeout_ms = Some(0)), "TargetDef.timeout_ms: "),
            (
                with(&|m| {
                    m.resources.insert("No Pool".to_owned(), "1".to_owned());
                }),
                "TargetDef.resources: ",
            ),
        ] {
            let e = format!("{:#}", got.err().expect(field));
            assert!(e.starts_with(&of(field)), "{e}");
        }
    }

    #[test]
    fn what_a_cache_config_is_refused_for() {
        let ok = cache_config_to_pb(&CacheConfig::on(true));
        assert_eq!(ok.dependents_key, None, "the default is left out");
        let with = |f: &dyn Fn(&mut pb::CacheConfig)| {
            let mut m = ok.clone();
            f(&mut m);
            cache_config_from_pb(m)
        };
        for (got, says) in [
            (
                with(&|c| c.enabled = None),
                "CacheConfig.enabled is missing",
            ),
            (
                with(&|c| c.remote_enabled = None),
                "CacheConfig.remote_enabled is missing",
            ),
            (
                with(&|c| c.history = None),
                "CacheConfig.history is missing",
            ),
            (
                with(&|c| c.dependents_key = Some(pb::DependentsKey::Unspecified.into())),
                "CacheConfig.dependents_key is missing",
            ),
            (
                with(&|c| c.dependents_key = Some(EnumValue::Unknown(2))),
                "CacheConfig.dependents_key has the value 2, which is unknown",
            ),
        ] {
            refused(got, says);
        }
        let zero = with(&|c| c.max_age_local_ms = Some(0));
        let e = format!("{:#}", zero.expect_err("0 is refused"));
        assert!(e.starts_with("CacheConfig.max_age_local_ms: "), "{e}");
    }

    /// A later heph may raise its limits, and an older plugin must accept what that heph sends.
    #[test]
    fn a_plugin_holds_a_def_to_none_of_hephs_limits() {
        let mut td = empty_def();
        let paths = vec![path(file("a"), CodegenMode::None, true)];
        td.outputs = vec![
            Output::new("linux/arm64", paths),
            Output::new("g".repeat(300), vec![]),
        ];
        let out = || sent(&target_def_to_pb(&td).expect("goes out"));
        assert!(target_def_from_pb(out()).is_err(), "heph refuses it");
        let applied = target_def_from_heph(out()).expect("a plugin takes it");
        let pools: BTreeMap<_, _> = (0..20)
            .map(|i| (format!("{}.{i}", "Pool".repeat(20)), "1 of them".to_owned()))
            .collect();
        let mut m = target_def_to_pb(&empty_def()).expect("goes out");
        m.resources = pools.clone().into_iter().collect();
        let e = target_def_from_pb(m.clone())
            .err()
            .expect("heph refuses it");
        let e = format!("{e:#}");
        assert!(
            e.starts_with("the def of //:t: TargetDef.resources: "),
            "{e}"
        );
        let got = target_def_from_heph(m).expect("a plugin takes them");
        let back = target_def_to_pb(&got).expect("and gives them back");
        assert_eq!(
            back.resources.into_iter().collect::<BTreeMap<_, _>>(),
            pools
        );
        let run = run_def_from_pb(run_def_to_pb(&td).expect("goes out")).expect("and in a run");
        for got in [applied, run] {
            let sent: Vec<_> = got.outputs.iter().map(output_to_pb).collect();
            assert_eq!(
                sent,
                td.outputs.iter().map(output_to_pb).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn what_an_output_is_refused_for() {
        let outputs = |groups: &[&str]| {
            let mut m = target_def_to_pb(&empty_def()).expect("goes out");
            let output = |g: &&str| pb::Output {
                group: Some((*g).to_owned()),
                ..Default::default()
            };
            m.outputs = groups.iter().map(output).collect();
            target_def_from_pb(m)
        };
        refused(
            outputs(&["g", "", "g"]),
            "the def of //:t: TargetDef.outputs has \"g\" twice",
        );
        let failures = |groups: &[&str]| {
            let mut m = target_def_to_pb(&empty_def()).expect("goes out");
            let output = |g: &&str| pb::FailureOutput {
                group: Some((*g).to_owned()),
                ..Default::default()
            };
            m.failure_outputs = groups.iter().map(output).collect();
            target_def_from_pb(m)
        };
        refused(
            failures(&["g", "", "g"]),
            "the def of //:t: TargetDef.failure_outputs has \"g\" twice",
        );
        outputs(&[&"é".repeat(64)]).expect("128 bytes are taken");
        failures(&[&"é".repeat(64)]).expect("128 bytes are taken");
        // A path that heph collects goes into an archive with the group's name.
        let split = |collect| {
            let mut td = empty_def();
            let paths = vec![path(file("a"), CodegenMode::None, collect)];
            td.outputs = vec![Output::new("linux/arm64", paths)];
            target_def_from_pb(target_def_to_pb(&td).expect("goes out"))
        };
        let got = split(false).expect("the run hands it over");
        assert_eq!(got.outputs[0].group, "linux/arm64");
        refused(
            split(true),
            "the def of //:t: TargetDef.outputs[0]: Output.group is \"linux/arm64\", and a group \
             that heph collects has no `/`",
        );
        refused(
            failures(&["a/b"]),
            "the def of //:t: TargetDef.failure_outputs[0]: FailureOutput.group is \"a/b\", and a \
             group of what a failure keeps has no `/`",
        );
        let rule = "and a group has at most 128 bytes and no zero byte";
        for g in ["a\0", &"g".repeat(129)] {
            refused(
                outputs(&[g]),
                &format!("the def of //:t: TargetDef.outputs[0]: Output.group is {g:?}, {rule}"),
            );
            refused(
                failures(&["", g]),
                &format!(
                    "the def of //:t: TargetDef.failure_outputs[1]: FailureOutput.group is {g:?}, \
                     {rule}"
                ),
            );
        }
    }

    #[test]
    fn what_a_path_is_refused_for() {
        use pb::path::Content as C;
        let ok = path_to_pb(&path(file("a"), CodegenMode::None, true));
        let with = |content| {
            path_from_pb(pb::Path {
                content: Some(content),
                ..ok.clone()
            })
        };
        // A driver joins the package and the `out` that the author wrote, so a linked driver has
        // paths like these. heph collects them, and a key may hold the text, so it must not change.
        for odd in [
            "app/./x",
            "./x",
            "app//x",
            "app/a/../x",
            "app/../x",
            "app/x/",
            "app/.",
            ".",
            "",
            "a/..",
        ] {
            for content in [file(odd), dir(odd), pattern(odd)] {
                let mut td = empty_def();
                td.outputs = vec![Output::new(
                    "",
                    vec![path(content.clone(), CodegenMode::Copy, true)],
                )];
                td.support_files = vec![path(content.clone(), CodegenMode::None, true)];
                td.failure_outputs = vec![FailureOutput::new("", vec![content])];
                assert_eq!(shown(&there_and_back(&td)), shown(&td), "{odd:?}");
                run_def_from_pb(run_def_to_pb(&td).expect(odd)).expect(odd);
            }
        }
        let rule = "and it is relative and stays in the workspace";
        for bad in ["/", "/a", "..", "../a", "a/../..", "a/../../a"] {
            let p = || bad.to_owned();
            for (content, field) in [
                (C::FilePath(p()), "Path.file_path"),
                (C::DirPath(p()), "Path.dir_path"),
                (C::Glob(p()), "Path.glob"),
            ] {
                let e = format!("{:#}", with(content).expect_err(bad));
                assert!(e.starts_with(field) && e.ends_with(rule), "{e}");
            }
            failure_output_from_pb(failure_output_to_pb(&FailureOutput {
                group: String::new(),
                paths: vec![file(bad)],
            }))
            .expect_err(bad);
        }
        for (p, says) in [
            (
                pb::Path {
                    content: None,
                    ..ok.clone()
                },
                "Path.content is missing",
            ),
            (
                pb::Path {
                    codegen_mode: None,
                    ..ok.clone()
                },
                "Path.codegen_mode is missing",
            ),
            (
                pb::Path {
                    codegen_mode: Some(EnumValue::Unknown(9)),
                    ..ok.clone()
                },
                "Path.codegen_mode has the value 9, which is unknown",
            ),
            (
                pb::Path {
                    collect: None,
                    ..ok.clone()
                },
                "Path.collect is missing",
            ),
        ] {
            refused(path_from_pb(p), says);
        }
        refused(
            entrypoint_from_pb(pb::Entrypoint::default()),
            "Entrypoint.workdir is missing",
        );
    }
}
