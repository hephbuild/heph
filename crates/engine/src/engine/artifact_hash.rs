//! The hash of an artifact whose driver left it out.
//!
//! The hashout is all that a dependent's key holds of an artifact, so an empty
//! one would let the content change under the key. A loaded plugin's artifacts
//! have theirs from `plugin-runtime`, which reads an archive once for the hash and
//! its checks; this is for every other driver.

use crate::engine::driver::outputartifact::{Content, OutputArtifact, Type};
use anyhow::{Context as _, ensure};
use hcore::hartifactcontent::Content as _;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::content_hashout;

/// `artifacts`, each with a hash. A log is in no key and may lack one.
pub(crate) async fn hashed(
    mut artifacts: Vec<OutputArtifact>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Vec<OutputArtifact>> {
    if !artifacts.iter().any(lacks_hash) {
        return Ok(artifacts);
    }
    hdriver_support::stop::run_blocking(ctoken, move |stop| {
        for artifact in artifacts.iter_mut().filter(|a| lacks_hash(a)) {
            if stop() {
                return Err(hdriver_support::stop::cancelled());
            }
            artifact.hashout = hashout(&artifact.content)
                .with_context(|| format!("hashing the artifact {:?}", artifact.name))?;
        }
        Ok(artifacts)
    })
    .await
}

fn lacks_hash(artifact: &OutputArtifact) -> bool {
    artifact.hashout.is_empty() && !matches!(artifact.r#type, Type::Log)
}

fn hashout(content: &Content) -> anyhow::Result<String> {
    let own = match content {
        // What its reader compares the file with when a dependent reads it.
        Content::File(file) if file.passthrough => {
            let hash = hwalk::file_hashout(file.source_path.as_ref(), file.x)?;
            return Ok(hwalk::fs_entry_hashout(&file.out_path, &hash));
        }
        Content::View(view) => view.view.hashout()?,
        Content::InProcess(made) => made.content.hashout()?,
        content => return content_hashout(content),
    };
    ensure!(!own.is_empty(), "its content has no hash");
    Ok(own)
}

#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "tests assert inside `anyhow::Result` bodies so setup failures carry context"
)]
mod tests {
    use super::*;
    use crate::engine::driver::outputartifact::{
        ContentFile, ContentInProcess, ContentPath, ContentRaw, ContentView,
    };
    use hcore::hartifactcontent::ViewContent;
    use hcore::hasync::StdCancellationToken;
    use std::sync::Arc;

    fn made(r#type: Type, content: Content, hashout: &str) -> OutputArtifact {
        OutputArtifact {
            group: String::new(),
            name: "made".to_owned(),
            r#type,
            content,
            hashout: hashout.to_owned(),
        }
    }

    fn raw(data: &str) -> Content {
        Content::Raw(ContentRaw {
            data: data.into(),
            path: "p/f".to_owned(),
            x: false,
        })
    }

    /// The hash after [`hashed`] of an artifact that has `given`.
    async fn after(r#type: Type, content: Content, given: &str) -> anyhow::Result<String> {
        let artifacts = vec![made(r#type, content, given)];
        let got = hashed(artifacts, &StdCancellationToken::new()).await?;
        Ok(got[0].hashout.clone())
    }

    #[tokio::test]
    async fn what_a_driver_leaves_out_is_the_hash_of_the_content() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("f");
        let source = path.to_str().context("a path")?.to_owned();
        let file = |passthrough| {
            Content::File(ContentFile {
                source_path: source.clone(),
                out_path: "p/f".to_owned(),
                x: false,
                passthrough,
            })
        };
        let archive = || {
            Content::TarPath(ContentPath {
                path: source.clone(),
                owned: false,
            })
        };
        for of in [Type::Output, Type::SupportFile] {
            let mut seen = Vec::new();
            for text in ["a", "b"] {
                std::fs::write(&path, text)?;
                for content in [raw(text), file(false), file(true), archive()] {
                    let hashout = after(of.clone(), content.clone(), "").await?;
                    assert!(!hashout.is_empty());
                    assert_eq!(after(of.clone(), content, "own").await?, "own");
                    seen.push(hashout);
                }
            }
            // A file and the same text inline are stored as one archive.
            let [
                raw_a,
                file_a,
                through_a,
                tar_a,
                raw_b,
                file_b,
                through_b,
                tar_b,
            ] = &seen[..]
            else {
                panic!("{seen:?}");
            };
            assert_eq!([raw_a, raw_b], [file_a, file_b]);
            for (a, b) in [(raw_a, raw_b), (through_a, through_b), (tar_a, tar_b)] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(after(Type::Log, raw("a"), "").await?, "");
        Ok(())
    }

    /// What is part of another artifact has its own, or the run fails.
    #[tokio::test]
    async fn a_content_that_says_its_hash_is_asked_for_it() -> anyhow::Result<()> {
        for (own, want) in [("own", Some("own")), ("", None)] {
            let inner = made(Type::Output, raw("a"), own);
            let content = Content::InProcess(ContentInProcess {
                content: Arc::new(inner.clone()),
            });
            let got = after(Type::Output, content, "").await;
            assert_eq!(got.as_deref().ok(), want);
        }
        let inner = made(Type::Output, raw("a"), "own");
        let mapping = [("p/f".into(), "q/f".into())].into_iter().collect();
        let view = Arc::new(ViewContent::new(Arc::new(inner), mapping));
        let want = view.hashout()?;
        let content = Content::View(ContentView { view });
        assert_eq!(after(Type::Output, content, "").await?, want);
        Ok(())
    }
}
