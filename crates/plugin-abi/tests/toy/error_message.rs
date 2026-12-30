//! What the toy's `Error` has to say for a session, and the errors that its arms stand for.

use super::{features, pb};
use pb::error::Typed;
use plugin_abi::feature::{Absent, Side, Why};
use plugin_abi::session::error::{Arm, ErrorMessage, Link, Parts, over};
use std::sync::Arc;

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("cancelled")]
pub struct Cancelled;

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("//{package}:{name} failed")]
pub struct Failed {
    pub package: String,
    pub name: String,
}

/// An error with a chain of its own that `chain` doesn't show, like one of heph's memoizer.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct Shared(pub Arc<anyhow::Error>);

impl ErrorMessage for pb::Error {
    type Typed = Typed;

    const ARMS: &'static [Arm<Typed>] = &[
        |link| {
            link.downcast_ref::<Cancelled>()?;
            Some(pb::error::Cancelled::default().into())
        },
        |link| {
            let Absent { feature, why } = link.context_ref::<Absent>()?;
            let lacks = match why {
                Why::Predates | Why::LeftOut => Some(feature.side),
                Why::OtherPredates => Some(feature.side.other()),
                Why::HostCannotCarry => None,
                // The arm can't say it, so the text does.
                Why::Differs | Why::Switch(_) | Why::NotImplemented => return None,
            };
            let lacks = lacks.map(|side| match side {
                Side::Heph => pb::End::Heph,
                Side::Plugin => pb::End::Plugin,
            });
            let absent = pb::error::Absent {
                feature: Some(feature.name.to_owned()),
                lacks: lacks.map(Into::into),
                ..Default::default()
            };
            Some(absent.into())
        },
        |link| {
            let Failed { package, name } = link.downcast_ref()?;
            let addr = pb::Addr::default().with_package(package).with_name(name);
            Some(addr.into())
        },
    ];

    fn from_parts(parts: Parts<Typed>) -> Self {
        let Parts {
            frames,
            typed,
            causes,
        } = parts;
        Self {
            frames,
            typed,
            causes,
            ..Default::default()
        }
    }

    fn into_parts(self) -> Parts<Typed> {
        Parts {
            frames: self.frames,
            typed: self.typed,
            causes: self.causes,
        }
    }

    fn raise(typed: Typed, causes: Option<anyhow::Error>) -> Option<anyhow::Error> {
        match typed {
            Typed::Cancelled(_) => Some(over(causes, Cancelled)),
            Typed::Absent(absent) => {
                let Some(name) = absent.feature else {
                    return causes;
                };
                let why = match absent.lacks {
                    Some(_) => Why::Predates,
                    None => Why::HostCannotCarry,
                };
                let feature = features::ALL.iter().find(|feature| feature.name == name);
                Some(match feature {
                    Some(feature) => over(causes, Absent { feature, why }),
                    // The other side is newer.
                    None => over(causes, format!("`{name}` is not known here")),
                })
            }
            Typed::Target(addr) => {
                let pb::Addr { package, name, .. } = *addr;
                let failed = Failed {
                    package: package.unwrap_or_default(),
                    name: name.unwrap_or_default(),
                };
                Some(over(causes, failed))
            }
        }
    }

    fn links(error: &anyhow::Error) -> Vec<Link<'_>> {
        let links = error.chain().map(|item| match item.downcast_ref() {
            Some(Shared(inner)) => Self::links(inner),
            None => vec![Link::new(error, item)],
        });
        links.flatten().collect()
    }
}
