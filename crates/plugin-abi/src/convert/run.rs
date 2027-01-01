//! One run of a target (`run.proto`): what `driver.run` gets, and how the run
//! ends. [`attached`] has what crosses during the run, and [`artifact`] has what
//! the run produces.
//!
//! heph's own type for a run holds streams, clocks and hooks. They cross as the
//! run object ([`Run::run`]) or not at all. [`Run`] holds the rest.

pub mod artifact;
pub mod ask;
pub mod attached;
pub mod source_map;
#[cfg(test)]
mod tests;

use self::artifact::{
    names_fit, output_artifact_from_pb, output_artifact_to_pb, output_artifacts_that_cross,
};
use self::attached::{Options, options_from_pb, options_to_pb};
use super::addr::{addr_from_pb, addr_to_pb};
use super::credential::present::{
    ResolvedTemplate, resolved_template_from_pb, resolved_template_to_pb,
};
use super::def::{run_def_from_pb, run_def_to_pb};
use super::diag::errors::{exit_from_pb, exit_to_pb};
use super::{each, from_msg, missing, not_empty, required, required_enum, required_msg};
use crate::feature::Features;
use crate::limits::{HASHIN_MAX_BYTES, HOST_PATHS_MAX};
use crate::protocol::pb;
use crate::records::InputEntry;
use anyhow::{Context as _, bail};
use hcore::process::Exit;
use hmodel::htaddr::Addr;
use hplugin::driver::inputartifact::InputArtifact;
use hplugin::driver::outputartifact::OutputArtifact;
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, TargetDef};
use hplugin::driver::{
    Allotment, CredentialMount, HostPath, RunInput, RunResponse, ScratchMount, inputartifact,
};
use hplugin::provider::PoolName;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---- Paths ----

/// An absolute path in a text field. A path that isn't UTF-8 fails, because a
/// path that was changed to fit would name another file.
pub(super) fn path_to_pb(path: &Path, field: &'static str) -> anyhow::Result<Option<String>> {
    let Some(text) = path.to_str() else {
        bail!("{field} is {path:?}, which is not UTF-8");
    };
    check_absolute(text, field)?;
    Ok(Some(text.to_owned()))
}

pub(super) fn path_from_pb(path: Option<String>, field: &'static str) -> anyhow::Result<PathBuf> {
    let path = required(path, field)?;
    check_absolute(&path, field)?;
    Ok(PathBuf::from(path))
}

fn check_absolute(path: &str, field: &'static str) -> anyhow::Result<()> {
    if !path.starts_with('/') {
        bail!("{field} is {path:?}, which is no absolute path");
    }
    Ok(())
}

// ---- What a run is told ----

/// What `driver.run` gets.
pub struct Run<'a> {
    pub request_id: Option<String>,
    /// Complete on heph's side. The one that [`run_from_pb`] returns is only for
    /// [`RunDef::sent`](hplugin::driver::RunDef::sent).
    pub target: Cow<'a, TargetDef>,
    /// Which of the call's references is heph's end of the run.
    pub run: u32,
    /// `None` only with [`options`](Self::options), because nothing of such a
    /// run is stored.
    pub hashin: Option<String>,
    pub tree_root_path: PathBuf,
    pub sandbox_dir: PathBuf,
    pub sandbox_ws_dir: PathBuf,
    pub sandbox_pkg_dir: PathBuf,
    pub inputs: Vec<StagedInput>,
    pub source_map_file: Option<PathBuf>,
    pub scratch: Vec<ScratchMount>,
    pub credentials: Vec<Presented>,
    pub templates: Vec<ResolvedTemplate>,
    pub allotment: Option<Allotment>,
    /// `None` for the run of a build.
    pub options: Option<Options>,
}

/// One of a run's credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presented {
    /// Its own `helper` is an object of this process and does not cross.
    /// [`run_from_pb`] leaves it out.
    pub mount: CredentialMount,
    /// What the driver asks the credential with
    /// ([`AskCredential::helper`](ask::AskCredential::helper)).
    pub helper: Option<String>,
}

pub fn run_to_pb(r: Run<'_>) -> anyhow::Result<pb::RunRequest> {
    let Run {
        request_id,
        target,
        run,
        hashin,
        tree_root_path,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
        source_map_file,
        scratch,
        credentials,
        templates,
        allotment,
        options,
    } = r;
    check_hashin(hashin.as_deref(), options.as_ref())?;
    check_options(&target, options.as_ref())?;
    Ok(pb::RunRequest {
        request_id,
        target: run_def_to_pb(&target).context("RunRequest.target")?.into(),
        run: Some(run),
        hashin,
        tree_root_path: path_to_pb(&tree_root_path, "RunRequest.tree_root_path")?,
        sandbox_dir: path_to_pb(&sandbox_dir, "RunRequest.sandbox_dir")?,
        sandbox_ws_dir: path_to_pb(&sandbox_ws_dir, "RunRequest.sandbox_ws_dir")?,
        sandbox_pkg_dir: path_to_pb(&sandbox_pkg_dir, "RunRequest.sandbox_pkg_dir")?,
        inputs: each(inputs, "RunRequest.inputs", staged_input_to_pb)?,
        source_map_file: source_map_file
            .map(|p| path_to_pb(&p, "RunRequest.source_map_file"))
            .transpose()?
            .flatten(),
        scratch: each(&scratch, "RunRequest.scratch", scratch_mount_to_pb)?,
        credentials: each(
            &credentials,
            "RunRequest.credentials",
            credential_mount_to_pb,
        )?,
        templates: templates.into_iter().map(resolved_template_to_pb).collect(),
        allotment: allotment.map(|a| allotment_to_pb(&a)).transpose()?.into(),
        options: options.map(options_to_pb).transpose()?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn run_from_pb(r: pb::RunRequest) -> anyhow::Result<Run<'static>> {
    let pb::RunRequest {
        request_id,
        target,
        run,
        hashin,
        tree_root_path,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
        source_map_file,
        scratch,
        credentials,
        templates,
        allotment,
        options,
        __buffa_unknown_fields: _,
    } = r;
    let target = from_msg(target, "RunRequest.target", run_def_from_pb)?;
    let options = options
        .into_option()
        .map(|o| options_from_pb(o).context("RunRequest.options"))
        .transpose()?;
    check_hashin(hashin.as_deref(), options.as_ref())?;
    check_options(&target, options.as_ref())?;
    Ok(Run {
        request_id,
        target: Cow::Owned(target),
        run: required(run, "RunRequest.run")?,
        hashin,
        tree_root_path: path_from_pb(tree_root_path, "RunRequest.tree_root_path")?,
        sandbox_dir: path_from_pb(sandbox_dir, "RunRequest.sandbox_dir")?,
        sandbox_ws_dir: path_from_pb(sandbox_ws_dir, "RunRequest.sandbox_ws_dir")?,
        sandbox_pkg_dir: path_from_pb(sandbox_pkg_dir, "RunRequest.sandbox_pkg_dir")?,
        inputs: each(inputs, "RunRequest.inputs", staged_input_from_pb)?,
        source_map_file: source_map_file
            .map(|p| path_from_pb(Some(p), "RunRequest.source_map_file"))
            .transpose()?,
        scratch: each(scratch, "RunRequest.scratch", scratch_mount_from_pb)?,
        credentials: each(
            credentials,
            "RunRequest.credentials",
            credential_mount_from_pb,
        )?,
        templates: each(templates, "RunRequest.templates", resolved_template_from_pb)?,
        allotment: allotment
            .into_option()
            .map(|a| allotment_from_pb(a).context("RunRequest.allotment"))
            .transpose()?,
        options,
    })
}

/// The run of a build always has a key. A missing key there is a bug in heph.
fn check_hashin(hashin: Option<&str>, options: Option<&Options>) -> anyhow::Result<()> {
    let Some(hashin) = hashin else {
        if options.is_none() {
            bail!("RunRequest.hashin is missing, and only an entrypoint's run has none");
        }
        return Ok(());
    };
    let of = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let fits = hashin.len() <= HASHIN_MAX_BYTES
        && hashin.bytes().next().is_some_and(of)
        && hashin.bytes().all(|b| of(b) || b == b'-');
    if !fits {
        bail!(
            "RunRequest.hashin is {hashin:?}, and it is 1 to {HASHIN_MAX_BYTES} of `[a-z0-9-]`, \
             the first a letter or a digit"
        );
    }
    Ok(())
}

/// A build never gets the options of its caller. Its outputs are cached, and no
/// key covers the options.
fn check_options(target: &TargetDef, options: Option<&Options>) -> anyhow::Result<()> {
    let Some(options) = options else {
        return Ok(());
    };
    let Some(entrypoint) = &target.entrypoint else {
        bail!(
            "RunRequest.options is there, and {} has no entrypoint",
            target.addr.format()
        );
    };
    // `..` is right here, because only the variant matters. `attached` converts the fields.
    if matches!(options.stdio, attached::Stdio::Terminal { .. }) && !entrypoint.offers_pty {
        bail!(
            "RunOptions.terminal is there, and {} does not say `Entrypoint.offers_pty`",
            target.addr.format()
        );
    }
    Ok(())
}

// ---- Inputs ----

/// One artifact of an input, as the driver finds it. heph has unpacked it, so
/// this type has no content. heph's own [`RunInput`] has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedInput {
    pub r#type: inputartifact::Type,
    pub origin_id: String,
    pub source_addr: Addr,
    pub filters: Vec<String>,
    /// Without heph's own annotations, which are fields of `Input`.
    pub annotations: BTreeMap<String, String>,
    pub unpack_dir: PathBuf,
    pub entries: StagedEntries,
    /// `None` if heph does not know the hash, or if the key does not cover the
    /// content. The key then covers the target that made the input
    /// (`cache.key_on = "inputs"`), or nothing of this input.
    pub hashout: Option<String>,
}

/// The list of an input's files. Both forms hold the same entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedEntries {
    /// A short list, in the message.
    Inline(Vec<InputEntry>),
    /// The records file that heph wrote a long list to.
    File(PathBuf),
}

fn staged_entries_to_pb(entries: StagedEntries) -> anyhow::Result<Option<pb::run_input::Entries>> {
    Ok(match entries {
        StagedEntries::Inline(entries) => {
            let list = pb::InputEntries {
                entries: each(entries, "InputEntries.entries", InputEntry::into_pb)?,
                __buffa_unknown_fields: Default::default(),
            };
            Some(pb::run_input::Entries::EntriesInline(Box::new(list)))
        }
        StagedEntries::File(file) => {
            path_to_pb(&file, "RunInput.entries_file")?.map(pb::run_input::Entries::EntriesFile)
        }
    })
}

fn staged_entries_from_pb(entries: pb::run_input::Entries) -> anyhow::Result<StagedEntries> {
    Ok(match entries {
        pb::run_input::Entries::EntriesInline(list) => {
            let pb::InputEntries {
                entries,
                __buffa_unknown_fields: _,
            } = *list;
            let entries = each(entries, "InputEntries.entries", InputEntry::from_pb);
            StagedEntries::Inline(entries.context("RunInput.entries_inline")?)
        }
        pb::run_input::Entries::EntriesFile(file) => {
            StagedEntries::File(path_from_pb(Some(file), "RunInput.entries_file")?)
        }
    })
}

impl StagedInput {
    /// `input` as it was put into the sandbox. The driver gets the same hash as a
    /// driver that is linked into heph ([`RunInput::hashout`]).
    pub fn of(
        input: &RunInput,
        unpack_dir: PathBuf,
        entries: StagedEntries,
    ) -> anyhow::Result<Self> {
        take_apart!(let RunInput {
            artifact,
            hash: _,
            origin_id,
            source_addr,
            filters,
            annotations,
        } = input);
        take_apart!(let InputArtifact {
            r#type,
            // A driver finds the input by the `origin_id` of the input, not by this one.
            origin_id: _,
            content: _,
        } = artifact);
        // Most drivers never read the hash, so a hash that heph can't compute
        // doesn't fail the run.
        let hashout = input.hashout().ok().flatten();
        Ok(Self {
            r#type: *r#type,
            origin_id: origin_id.clone(),
            source_addr: source_addr.clone(),
            filters: filters.clone(),
            annotations: free_annotations(source_addr, annotations)?,
            unpack_dir,
            entries,
            hashout,
        })
    }
}

/// `Input.annotations` for an input that has `annotations` in heph. The function
/// that converts the inputs of a def computes it, so the two always agree.
fn free_annotations(
    addr: &Addr,
    annotations: &BTreeMap<String, String>,
) -> anyhow::Result<BTreeMap<String, String>> {
    // Both flags are set, which is allowed for any input that is staged. A
    // scratch directory or a credential may have neither flag, so one of those
    // among the inputs fails.
    let staged = made!(Input::standard(
        r#ref: addr.clone().into(),
        mode: InputMode::Standard,
        origin_id: String::new(),
        annotations: annotations.clone(),
    ) {
        hashed: true,
        runtime: true,
        origin: InputOrigin::Unspecified,
        dep_name: String::new(),
    });
    Ok(super::input::input_to_pb(&staged)?.annotations)
}

fn staged_input_to_pb(i: StagedInput) -> anyhow::Result<pb::RunInput> {
    let StagedInput {
        r#type,
        origin_id,
        source_addr,
        filters,
        annotations,
        unpack_dir,
        entries,
        hashout,
    } = i;
    Ok(pb::RunInput {
        r#type: Some(
            match r#type {
                inputartifact::Type::Dep => pb::InputArtifactType::Dep,
                inputartifact::Type::Support => pb::InputArtifactType::Support,
                #[cfg(not(feature = "in-tree"))]
                _ => bail!("an input artifact of a kind that this plugin does not know"),
            }
            .into(),
        ),
        origin_id: Some(origin_id),
        source_addr: addr_to_pb(&source_addr)
            .context("StagedInput.source_addr")?
            .into(),
        filters,
        annotations,
        unpack_dir: path_to_pb(&unpack_dir, "RunInput.unpack_dir")?,
        entries: staged_entries_to_pb(entries)?,
        hashout,
        __buffa_unknown_fields: Default::default(),
    })
}

fn staged_input_from_pb(i: pb::RunInput) -> anyhow::Result<StagedInput> {
    let pb::RunInput {
        r#type,
        origin_id,
        source_addr,
        filters,
        annotations,
        unpack_dir,
        entries,
        hashout,
        __buffa_unknown_fields: _,
    } = i;
    Ok(StagedInput {
        r#type: match required_enum(r#type, "RunInput.type")? {
            pb::InputArtifactType::Dep => inputartifact::Type::Dep,
            pb::InputArtifactType::Support => inputartifact::Type::Support,
            pb::InputArtifactType::Unspecified => bail!(missing("RunInput.type")),
        },
        origin_id: not_empty(origin_id, "RunInput.origin_id")?,
        source_addr: from_msg(source_addr, "RunInput.source_addr", addr_from_pb)?,
        filters,
        annotations,
        unpack_dir: path_from_pb(unpack_dir, "RunInput.unpack_dir")?,
        entries: staged_entries_from_pb(entries.context(missing("RunInput.entries"))?)?,
        hashout: hashout
            .map(|h| not_empty(Some(h), "RunInput.hashout"))
            .transpose()?,
    })
}

// ---- What heph mounts ----

fn scratch_mount_to_pb(m: &ScratchMount) -> anyhow::Result<pb::ScratchMount> {
    take_apart!(let ScratchMount {
        addr,
        path,
        env,
        dir,
    } = m);
    Ok(pb::ScratchMount {
        addr: addr_to_pb(addr).context("ScratchMount.addr")?.into(),
        path: Some(path.clone()),
        env: Some(env.clone()),
        dir: path_to_pb(dir, "ScratchMount.dir")?,
        __buffa_unknown_fields: Default::default(),
    })
}

fn scratch_mount_from_pb(m: pb::ScratchMount) -> anyhow::Result<ScratchMount> {
    let pb::ScratchMount {
        addr,
        path,
        env,
        dir,
        __buffa_unknown_fields: _,
    } = m;
    Ok(made!(ScratchMount::new(
        addr: from_msg(addr, "ScratchMount.addr", addr_from_pb)?,
        // The path is as its author wrote it, or empty if the directory is linked nowhere. heph
        // checked it when it read the scratch target. A check here would stay forever in each
        // built plugin.
        path: required(path, "ScratchMount.path")?,
        env: not_empty(env, "ScratchMount.env")?,
        dir: path_from_pb(dir, "ScratchMount.dir")?,
    )))
}

fn credential_mount_to_pb(p: &Presented) -> anyhow::Result<pb::CredentialMount> {
    let Presented { mount, helper } = p;
    take_apart!(let CredentialMount {
        addr,
        env,
        path_prefix,
        redact,
        netrc,
        // [`Presented::helper`] stands for it.
        helper: _,
    } = mount);
    Ok(pb::CredentialMount {
        addr: addr_to_pb(addr).context("CredentialMount.addr")?.into(),
        env: env.clone(),
        path_prefix: each(path_prefix, "CredentialMount.path_prefix", |p| {
            required(
                path_to_pb(p, "CredentialMount.path_prefix")?,
                "CredentialMount.path_prefix",
            )
        })?,
        redact: redact.clone(),
        netrc: netrc
            .as_deref()
            .map(|p| path_to_pb(p, "CredentialMount.netrc"))
            .transpose()?
            .flatten(),
        helper: helper.clone(),
        __buffa_unknown_fields: Default::default(),
    })
}

fn credential_mount_from_pb(m: pb::CredentialMount) -> anyhow::Result<Presented> {
    let pb::CredentialMount {
        addr,
        env,
        path_prefix,
        redact,
        netrc,
        helper: named,
        __buffa_unknown_fields: _,
    } = m;
    let mount = made!(CredentialMount::default() {
        addr: from_msg(addr, "CredentialMount.addr", addr_from_pb)?,
        env,
        path_prefix: each(path_prefix, "CredentialMount.path_prefix", |p| {
            path_from_pb(Some(p), "CredentialMount.path_prefix")
        })?,
        redact,
        netrc: netrc
            .map(|p| path_from_pb(Some(p), "CredentialMount.netrc"))
            .transpose()?,
        helper: None,
    });
    let helper = named
        .map(|name| not_empty(Some(name), "CredentialMount.helper"))
        .transpose()?;
    Ok(Presented { mount, helper })
}

// ---- What the run was given ----

fn allotment_to_pb(a: &Allotment) -> anyhow::Result<pb::Allotment> {
    let pools: BTreeMap<_, _> = a
        .iter()
        .map(|(pool, amount)| (pool.to_owned(), amount.to_owned()))
        .collect();
    for pool in pools.keys() {
        PoolName::try_from(pool.as_str()).context("Allotment.pools")?;
    }
    check_amounts(&pools)?;
    Ok(pb::Allotment {
        pools,
        __buffa_unknown_fields: Default::default(),
    })
}

fn allotment_from_pb(a: pb::Allotment) -> anyhow::Result<Allotment> {
    let pb::Allotment {
        pools,
        __buffa_unknown_fields: _,
    } = a;
    // The names of the pools are not checked here, because heph owns that rule and may loosen it.
    check_amounts(&pools)?;
    Ok(Allotment::new(pools))
}

fn check_amounts(pools: &BTreeMap<String, String>) -> anyhow::Result<()> {
    if !pools.contains_key(PoolName::CPU) {
        bail!("Allotment.pools has no `cpu`");
    }
    for (pool, amount) in pools {
        // A pool of which the run got nothing is left out, so 0 is not a valid amount.
        if amount.starts_with('0')
            || amount.is_empty()
            || !amount.bytes().all(|b| b.is_ascii_digit())
        {
            bail!("Allotment.pools has {amount:?} for {pool:?}, which is no amount");
        }
    }
    Ok(())
}

// ---- How it ended ----

/// How a run ended, if the plugin sent a reply.
pub enum Ended {
    Passed(RunResponse),
    Failed(Failed),
}

/// A run that failed.
pub struct Failed {
    pub error: anyhow::Error,
    /// How the target's process ended, if that is the failure. heph decides by
    /// this field and not by an exit somewhere in `error`. That exit can belong
    /// to another program that the driver ran.
    pub exit: Option<Exit>,
    pub artifacts: Vec<OutputArtifact>,
}

pub fn run_output_to_pb(r: &RunResponse) -> anyhow::Result<pb::RunReply> {
    take_apart!(let RunResponse {
        artifacts,
        host_paths,
        sandbox_cleanup,
        sandbox_guards,
    } = r);
    // Only heph makes the sandbox of a run that crosses, so only heph has these.
    // Without this error, the cleanup would silently never happen.
    if sandbox_cleanup.is_some() || !sandbox_guards.is_empty() {
        bail!("the run made a sandbox of its own, which does not cross");
    }
    let paths =
        HostPath::list(host_paths.iter().map(HostPath::as_str)).context("RunOutput.host_paths")?;
    Ok(reply(pb::run_reply::Outcome::from(pb::RunOutput {
        artifacts: each(artifacts, "RunOutput.artifacts", output_artifact_to_pb)?,
        host_paths: paths.into_iter().map(HostPath::into_string).collect(),
        __buffa_unknown_fields: Default::default(),
    })))
}

/// The plugin's reply for a run that failed with `error`. An artifact that can't
/// cross is left out, and the error still says what failed.
pub fn run_failure_to_pb(error: &anyhow::Error, features: &Features) -> pb::RunReply {
    let artifacts = hplugin::error::failure_artifacts(error)
        .map(|kept| output_artifacts_that_cross(&kept.0, output_artifact_to_pb))
        .unwrap_or_default();
    reply(pb::run_reply::Outcome::from(pb::RunFailure {
        error: crate::session::error::to_message::<pb::Error>(error, features).into(),
        exit: hplugin::error::process_exit(error).map(exit_to_pb).into(),
        artifacts,
        __buffa_unknown_fields: Default::default(),
    }))
}

fn reply(outcome: pb::run_reply::Outcome) -> pb::RunReply {
    pb::RunReply {
        outcome: Some(outcome),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The error of a failure is returned as it came. The caller passes it through
/// [`failed_call`](super::diag::errors::failed_call), like any other error.
pub fn run_reply_from_pb(r: pb::RunReply, features: &Features) -> anyhow::Result<Ended> {
    use pb::run_reply::Outcome;
    let pb::RunReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "RunReply.outcome")? {
        Outcome::Output(output) => run_output_from_pb(*output).map(Ended::Passed),
        Outcome::Failure(failure) => run_failure_from_pb(*failure, features).map(Ended::Failed),
    }
}

fn run_output_from_pb(o: pb::RunOutput) -> anyhow::Result<RunResponse> {
    let pb::RunOutput {
        artifacts,
        host_paths,
        __buffa_unknown_fields: _,
    } = o;
    let artifacts: Vec<_> = each(artifacts, "RunOutput.artifacts", output_artifact_from_pb)?;
    names_fit(&artifacts)?;
    if host_paths.len() > HOST_PATHS_MAX {
        bail!(
            "RunOutput.host_paths has {} paths, and at most {HOST_PATHS_MAX} are allowed",
            host_paths.len()
        );
    }
    let mut host_paths: Vec<HostPath> = each(host_paths, "RunOutput.host_paths", |sent| {
        let path = HostPath::new(&sent)?;
        // heph's own type removes a `/` at the end. The message must not have one.
        if path.as_str() != sent {
            bail!("{sent:?} has an empty part");
        }
        Ok(path)
    })?;
    HostPath::normalize_list(&mut host_paths).context("RunOutput.host_paths")?;
    Ok(made!(RunResponse::default() {
        artifacts,
        host_paths,
        sandbox_cleanup: None,
        sandbox_guards: Vec::new(),
    }))
}

fn run_failure_from_pb(f: pb::RunFailure, features: &Features) -> anyhow::Result<Failed> {
    let pb::RunFailure {
        error,
        exit,
        artifacts,
        __buffa_unknown_fields: _,
    } = f;
    let error = required_msg(error, "RunFailure.error")?;
    Ok(Failed {
        error: crate::session::error::from_message(error, features),
        exit: exit.into_option().and_then(exit_from_pb),
        artifacts: output_artifacts_that_cross(artifacts, output_artifact_from_pb),
    })
}
