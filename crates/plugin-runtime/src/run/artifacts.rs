//! Checks the artifacts that a plugin's run hands over (`artifact.proto`), before anything is stored.

use anyhow::{Context as _, bail, ensure};
use hcore::hartifactcontent::tar_check;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{checked_archive_hashout, collected_names, content_hashout};
use hdriver_support::stop::{run_blocking, run_blocking_until_dropped};
use hplugin::driver::outputartifact::{Content, OutputArtifact, Type};
use hplugin::driver::targetdef::TargetDef;
use hplugin::error::is_cancelled;
use plugin_abi::convert::run::artifact::one_name;
use std::fs::{self, File};

/// `artifacts`, each with a hash. An archive without one is read once, for both the hash and the
/// check. `refused` is the context of the error for an artifact that breaks the rules.
pub(super) async fn taken(
    mut artifacts: Vec<OutputArtifact>,
    target: &TargetDef,
    token: &(dyn Cancellable + Send + Sync),
    refused: impl Fn() -> String,
) -> anyhow::Result<Vec<OutputArtifact>> {
    let ours = collected_names(target);
    for artifact in &artifacts {
        fits(artifact, &ours).with_context(&refused)?;
    }
    let plain = |a: &OutputArtifact| {
        !lacks_hash(a) && !matches!(a.content, Content::TarPath(_) | Content::CpioPath(_))
    };
    if artifacts.iter().all(plain) {
        return Ok(artifacts);
    }
    let check = move |stop: &(dyn Fn() -> bool + Sync)| {
        for artifact in &mut artifacts {
            let checked = checked(artifact, stop);
            let hashout = checked.with_context(|| format!("the artifact {:?}", artifact.name))?;
            if let Some(hashout) = hashout {
                artifact.hashout = hashout;
            }
        }
        Ok(artifacts)
    };
    let checked = run_blocking(token, check).await;
    checked.map_err(|why| match is_cancelled(&why) {
        true => why,
        false => why.context(refused()),
    })
}

/// Those `artifacts` of a failed run that keep the rules. Nothing depends on them, so they need no hash.
/// One that breaks a rule is left out without an error, because the run's own error matters more. A
/// cancelled run hands over artifacts too, so its token does not stop this.
pub(super) async fn taken_of_failure(
    artifacts: Vec<OutputArtifact>,
    target: &TargetDef,
) -> Vec<OutputArtifact> {
    if artifacts.is_empty() {
        return artifacts;
    }
    let ours = collected_names(target);
    let check = move |stop: &(dyn Fn() -> bool + Sync)| {
        let mut kept: Vec<OutputArtifact> = Vec::with_capacity(artifacts.len());
        for artifact in artifacts {
            let fits = fits(&artifact, &ours).and_then(|()| {
                let twice = kept.iter().find(|a| same(a, &artifact));
                ensure!(twice.is_none(), "another has its name");
                match &artifact.content {
                    Content::TarPath(archive) => check_archive(&archive.path, stop),
                    _ => Ok(()),
                }
            });
            match fits {
                Ok(()) => kept.push(artifact),
                Err(why) => tracing::debug!(
                    artifact = artifact.name,
                    error = %format!("{why:#}"),
                    "left out an artifact of a failed run"
                ),
            }
        }
        Ok(kept)
    };
    run_blocking_until_dropped(check).await.unwrap_or_default()
}

fn same(a: &OutputArtifact, b: &OutputArtifact) -> bool {
    one_name((&a.r#type, &a.name), (&b.r#type, &b.name))
}

/// `ours` are the types and names of the artifacts that heph makes itself for the target.
fn fits(artifact: &OutputArtifact, ours: &[(Type, String)]) -> anyhow::Result<()> {
    let name = &artifact.name;
    let taken = |(of, own): &&(Type, String)| one_name((of, own), (&artifact.r#type, name));
    if let Some((_, own)) = ours.iter().find(taken) {
        bail!("the artifact {name:?} has the name of {own:?}, which heph makes itself");
    }
    Ok(())
}

/// The key of a dependent holds the hash of an artifact, so an empty hash would hide its content from
/// that key. A log needs no hash, because it is in no key.
fn lacks_hash(artifact: &OutputArtifact) -> bool {
    artifact.hashout.is_empty() && !matches!(artifact.r#type, Type::Log)
}

/// The hash of `artifact`, if it lacks one.
fn checked(artifact: &OutputArtifact, stop: &dyn Fn() -> bool) -> anyhow::Result<Option<String>> {
    let lacks = lacks_hash(artifact);
    match &artifact.content {
        Content::TarPath(archive) if lacks => {
            check_regular(&archive.path)?;
            let check = |read: &mut dyn std::io::Read| tar_check::check(read, stop);
            checked_archive_hashout(&archive.path, check).map(Some)
        }
        Content::TarPath(archive) => check_archive(&archive.path, stop).map(|()| None),
        content if lacks => content_hashout(content).context("hashing it").map(Some),
        _ => Ok(None),
    }
}

fn check_archive(path: &str, stop: &dyn Fn() -> bool) -> anyhow::Result<()> {
    check_regular(path)?;
    let archive = File::open(path).with_context(|| format!("opening {path}"))?;
    tar_check::check_headers(archive, stop)
}

/// Without this check, opening a FIFO would wait until a process writes to it.
fn check_regular(path: &str) -> anyhow::Result<()> {
    let found = fs::metadata(path).with_context(|| format!("looking at {path}"))?;
    ensure!(found.is_file(), "{path} is no file");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::driver::outputartifact::ContentRaw;
    use hplugin::driver::targetdef::Output;
    use hplugin::driver::targetdef::path::{CodegenMode, Content as PathContent, Path};

    fn path(collect: bool) -> Path {
        Path {
            content: PathContent::FilePath("a/f".to_owned()),
            codegen_tree: CodegenMode::None,
            collect,
        }
    }

    fn named(of: Type, name: &str) -> OutputArtifact {
        OutputArtifact {
            group: String::new(),
            name: name.to_owned(),
            r#type: of,
            content: Content::Raw(ContentRaw {
                data: Vec::new(),
                path: "a/f".to_owned(),
                x: false,
            }),
            hashout: "h".to_owned(),
        }
    }

    /// An artifact of the plugin may not have a name that heph's store gives to what heph collects.
    /// Every other name is allowed.
    #[tokio::test]
    async fn an_artifact_does_not_take_the_name_of_what_heph_collects() {
        let output = |group: &str, collect| Output {
            group: group.to_owned(),
            paths: vec![path(collect)],
        };
        let target = TargetDef {
            outputs: vec![output("", true), output("g", true), output("own", false)],
            support_files: vec![path(true)],
            ..Default::default()
        };
        let bare = TargetDef::default();
        let token = hcore::hasync::StdCancellationToken::new();
        let refused = || "refused".to_owned();
        for (of, name, fits) in [
            (Type::Output, ".tar", false),
            (Type::Output, "g.tar", false),
            // The store adds the rest.
            (Type::Output, "g", false),
            (Type::Output, "g.tar.zst", false),
            (Type::SupportFile, "support.tar", false),
            (Type::SupportFile, "support", false),
            // Another type, and a group that the plugin hands over itself.
            (Type::Log, "g.tar", true),
            (Type::Output, "support.tar", true),
            (Type::Output, "own.tar", true),
            (Type::Output, "gg.tar", true),
        ] {
            let artifacts = || vec![named(of.clone(), name)];
            let got = taken(artifacts(), &target, &token, refused).await;
            assert_eq!(got.is_ok(), fits, "{of:?} {name}");
            if let Err(why) = got {
                let why = format!("{why:#}");
                assert!(
                    why.starts_with(&format!("refused: the artifact {name:?} ")),
                    "{why}"
                );
            }
            let left = taken_of_failure(artifacts(), &target).await;
            assert_eq!(left.len(), usize::from(fits), "{of:?} {name}");
            let got = taken(artifacts(), &bare, &token, refused).await;
            got.expect("heph collects nothing for this one");
        }
        let twice = vec![named(Type::Log, "log"), named(Type::Log, "log")];
        assert_eq!(taken_of_failure(twice, &bare).await.len(), 1);
    }
}
