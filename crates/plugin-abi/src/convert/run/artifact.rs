//! What a run produced, and how a plugin reads what another target produced
//! (`artifact.proto`).

use super::{check_absolute, path_from_pb};
use crate::convert::{check_inside, missing, not_empty, required, required_enum, unless_empty};
use crate::feature::Features;
use crate::limits::ARTIFACT_NAME_MAX_BYTES;
use crate::protocol::{features::ARTIFACT_LOCAL_PATH, pb};
use anyhow::{Context as _, bail};
use hplugin::driver::outputartifact::{
    Content, ContentFile, ContentPath, ContentRaw, OutputArtifact, Type,
};
use std::path::PathBuf;

/// Fails for a content that only exists within heph: a view, a content that a
/// part of heph holds, and a cpio archive.
pub fn output_artifact_to_pb(a: &OutputArtifact) -> anyhow::Result<pb::OutputArtifactRef> {
    take_apart!(let OutputArtifact {
        group,
        name,
        r#type,
        content,
        hashout,
    } = a);
    // heph checks the rules for a name and a path when it reads this message. A
    // check here would stay forever in each built plugin.
    (|| {
        anyhow::Ok(pb::OutputArtifactRef {
            group: unless_empty(group),
            name: Some(name.clone()),
            r#type: Some(type_to_pb(r#type).into()),
            hashout: unless_empty(hashout),
            content: Some(content_to_pb(content)?),
            __buffa_unknown_fields: Default::default(),
        })
    })()
    .with_context(|| format!("the artifact {name:?}"))
}

/// An absent hash becomes an empty `hashout`. The caller on heph's side must then
/// compute it before the artifact is stored (`content_hashout` of
/// `driver-support`). An empty hash would leave the content out of the keys of
/// every target that depends on this one.
pub fn output_artifact_from_pb(a: pb::OutputArtifactRef) -> anyhow::Result<OutputArtifact> {
    let pb::OutputArtifactRef {
        group,
        name,
        r#type,
        hashout,
        content,
        __buffa_unknown_fields: _,
    } = a;
    let name = required(name, "OutputArtifactRef.name")?;
    let shown = name.clone();
    (|| {
        check_name(&name)?;
        anyhow::Ok(made!(OutputArtifact::new(
            r#type: match required_enum(r#type, "OutputArtifactRef.type")? {
                pb::ArtifactType::Output => Type::Output,
                pb::ArtifactType::Log => Type::Log,
                pb::ArtifactType::SupportFile => Type::SupportFile,
                pb::ArtifactType::Unspecified => bail!(missing("OutputArtifactRef.type")),
            },
            content: content_from_pb(required(content, "OutputArtifactRef.content")?)?,
            hashout: hashout
                .map(|h| not_empty(Some(h), "OutputArtifactRef.hashout"))
                .transpose()?
                .unwrap_or_default(),
        ) {
            group: group.unwrap_or_default(),
            name,
        }))
    })()
    .with_context(|| format!("the artifact {shown:?}"))
}

fn type_to_pb(t: &Type) -> pb::ArtifactType {
    match t {
        Type::Output => pb::ArtifactType::Output,
        Type::Log => pb::ArtifactType::Log,
        Type::SupportFile => pb::ArtifactType::SupportFile,
        #[cfg(not(feature = "in-tree"))]
        _ => pb::ArtifactType::Unspecified,
    }
}

fn content_to_pb(c: &Content) -> anyhow::Result<pb::output_artifact_ref::Content> {
    use pb::output_artifact_ref::Content as Pb;
    Ok(match c {
        Content::File(file) => {
            take_apart!(let ContentFile {
                source_path,
                out_path,
                // heph packs the file, and takes the executable bit from its mode.
                x: _,
                // It says whether heph may read the file in place. heph copies a file that crosses.
                passthrough: _,
            } = file);
            Pb::from(pb::ContentFile {
                source_path: Some(source_path.clone()),
                out_path: Some(out_path.clone()),
                __buffa_unknown_fields: Default::default(),
            })
        }
        Content::Raw(raw) => {
            take_apart!(let ContentRaw { data, path, x } = raw);
            Pb::from(pb::ContentRaw {
                data: Some(data.clone()),
                path: Some(path.clone()),
                executable: Some(*x),
                __buffa_unknown_fields: Default::default(),
            })
        }
        // `owned` says whether heph may take the file for itself. heph leaves a file that crosses.
        Content::TarPath(tar) => {
            take_apart!(let ContentPath { path, owned: _ } = tar);
            Pb::TarPath(path.clone())
        }
        Content::CpioPath(_) => bail!("a cpio archive does not cross"),
        Content::View(_) => bail!("a view of another artifact does not cross"),
        Content::InProcess(_) => bail!("a content that a part of heph holds does not cross"),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a content of a kind that this plugin does not know"),
    })
}

fn content_from_pb(c: pb::output_artifact_ref::Content) -> anyhow::Result<Content> {
    use pb::output_artifact_ref::Content as Pb;
    Ok(match c {
        Pb::File(f) => {
            let pb::ContentFile {
                source_path,
                out_path,
                __buffa_unknown_fields: _,
            } = *f;
            let source_path = required(source_path, "ContentFile.source_path")?;
            check_absolute(&source_path, "ContentFile.source_path")?;
            let out_path = not_empty(out_path, "ContentFile.out_path")?;
            check_inside(out_path.as_bytes(), "ContentFile.out_path")?;
            Content::File(made!(ContentFile::new(source_path, out_path) {
                // heph reads `x` only for a file used in place, and never uses this one in place.
                x: false,
                passthrough: false,
            }))
        }
        Pb::Raw(r) => {
            let pb::ContentRaw {
                data,
                path,
                executable,
                __buffa_unknown_fields: _,
            } = *r;
            let path = not_empty(path, "ContentRaw.path")?;
            check_inside(path.as_bytes(), "ContentRaw.path")?;
            Content::Raw(
                made!(ContentRaw::new(data: data.unwrap_or_default(), path) {
                    x: executable.unwrap_or(false),
                }),
            )
        }
        Pb::TarPath(path) => {
            check_absolute(&path, "OutputArtifactRef.tar_path")?;
            Content::TarPath(ContentPath::borrowed(path))
        }
    })
}

// ---- Names ----

fn check_name(name: &str) -> anyhow::Result<()> {
    // The name is often that of a file that an author asked for, such as
    // `my report.txt`. So any name that one file of the store can have is allowed.
    if name.is_empty() || name.len() > ARTIFACT_NAME_MAX_BYTES || name.contains(['/', '\0']) {
        bail!(
            "OutputArtifactRef.name is {name:?}, and it is 1 to {ARTIFACT_NAME_MAX_BYTES} bytes, \
             without `/` and without a zero byte"
        );
    }
    Ok(())
}

/// The suffixes that heph's store adds to a name.
const ADDED: [&str; 5] = [".tar", ".zst", ".raw", ".tar.zst", ".tar.raw"];

/// Whether two artifacts, each a type and a name, would be one file in heph's
/// store.
pub fn one_name(a: (&Type, &str), b: (&Type, &str)) -> bool {
    let behind = |long: &str, short: &str| {
        long.strip_prefix(short)
            .is_some_and(|rest| rest.is_empty() || ADDED.contains(&rest))
    };
    a.0 == b.0 && (behind(a.1, b.1) || behind(b.1, a.1))
}

/// The rule for the names within a run. It does not cover the artifacts that heph
/// collects itself. heph must check those names, because only heph knows them.
pub(super) fn names_fit(artifacts: &[OutputArtifact]) -> anyhow::Result<()> {
    for (i, a) in artifacts.iter().enumerate() {
        let clash = |b: &&OutputArtifact| one_name((&a.r#type, &a.name), (&b.r#type, &b.name));
        if let Some(b) = artifacts.iter().take(i).find(clash) {
            bail!(
                "RunOutput.artifacts has {:?} and {:?}, which are one name to heph's store",
                b.name,
                a.name
            );
        }
    }
    Ok(())
}

/// The artifacts of a failed run that `f` can convert. An artifact that can't be
/// converted is left out, so the error that says what went wrong is not lost.
pub(super) fn output_artifacts_that_cross<T, U>(
    artifacts: impl IntoIterator<Item = T>,
    f: impl Fn(T) -> anyhow::Result<U>,
) -> Vec<U> {
    artifacts
        .into_iter()
        .filter_map(|a| {
            f(a).inspect_err(|e| {
                tracing::debug!(error = %format!("{e:#}"), "left out an artifact of a failed run");
            })
            .ok()
        })
        .collect()
}

// ---- An artifact to read ----

/// An artifact of a target's result, as heph hands it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactInfo {
    /// Which of the reply's references is the artifact.
    pub artifact: u32,
    pub hashout: String,
    pub byte_size: Option<u64>,
    /// Where the archive is on disk, if heph has it there as a tar archive.
    pub path: Option<PathBuf>,
    pub group: String,
}

/// The path is for a plugin on heph's machine, so it is sent only if both sides
/// agreed on `artifact.local_path`. A path that isn't UTF-8 is left out too. The
/// plugin can read the same bytes without the path.
pub fn artifact_info_to_pb(a: ArtifactInfo, features: &Features) -> pb::ArtifactInfo {
    let ArtifactInfo {
        artifact,
        hashout,
        byte_size,
        path,
        group,
    } = a;
    pb::ArtifactInfo {
        artifact: Some(artifact),
        hashout: Some(hashout),
        byte_size,
        path: path
            .filter(|_| features.has(&ARTIFACT_LOCAL_PATH))
            .and_then(|p| p.into_os_string().into_string().ok()),
        group: Some(group),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn artifact_info_from_pb(a: pb::ArtifactInfo) -> anyhow::Result<ArtifactInfo> {
    let pb::ArtifactInfo {
        artifact,
        hashout,
        byte_size,
        path,
        group,
        __buffa_unknown_fields: _,
    } = a;
    Ok(ArtifactInfo {
        artifact: required(artifact, "ArtifactInfo.artifact")?,
        hashout: not_empty(hashout, "ArtifactInfo.hashout")?,
        byte_size,
        path: path
            .map(|p| path_from_pb(Some(p), "ArtifactInfo.path"))
            .transpose()?,
        group: required(group, "ArtifactInfo.group")?,
    })
}
