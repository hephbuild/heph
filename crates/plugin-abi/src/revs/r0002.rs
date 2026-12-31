//! A failure says which run wrote its log, not only where the log is.

use crate::protocol::{reshapes::Reshape0002, wire};
use crate::reshape::{Hop, Refuse};

pub struct R0002;

impl Reshape0002 for R0002 {
    fn up_failure(&self, m: &mut wire::Failure, _: &mut Hop<'_>) -> Result<(), Refuse> {
        if let Some(path) = m.log_file.take() {
            m.log = wire::FailureLog {
                path: Some(path),
                ..Default::default()
            }
            .into();
        }
        Ok(())
    }

    fn down_failure(&self, m: &mut wire::Failure, _: &mut Hop<'_>) -> Result<(), Refuse> {
        let Some(log) = m.log.take() else {
            return Ok(());
        };
        // `failure.log_id` is off below number 2, and its fallback has left the id out.
        if log.fill_id.is_some() {
            return Err(Refuse::malformed("a log that says which run wrote it"));
        }
        let path = log.path.ok_or(Refuse::malformed("a log without a path"))?;
        m.log_file = Some(path);
        Ok(())
    }
}

/// What `r0002.vectors` records.
#[cfg(test)]
pub fn examples(to: &mut crate::vectors::record::Recording) {
    let failure = |log_file: Option<&str>| wire::Failure {
        outputs_dir: Some("o".to_owned()),
        log_file: log_file.map(str::to_owned),
        ..Default::default()
    };
    let reshaped = |path: Option<&str>| wire::Failure {
        outputs_dir: Some("o".to_owned()),
        log: wire::FailureLog {
            path: path.map(str::to_owned),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    to.message(
        vec![failure(None), failure(Some("")), failure(Some("p"))],
        vec![
            failure(None),
            reshaped(None),
            reshaped(Some("")),
            reshaped(Some("p")),
        ],
    );
}

/// The vectors have only what crosses with the features of number 1.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{Message as _, Past as _};
    use crate::feature::{Features, Why};
    use crate::op::Terms;
    use crate::protocol::{features, pb};
    use crate::reshape::Reshaped;
    use buffa::Message as _;

    /// The terms of a connection at number 1.
    fn terms() -> Terms {
        Terms {
            number: 1,
            features: Features::new(features::ALL, |f| (f.since > 1).then_some(Why::Predates)),
            decode: buffa::DecodeOptions::new(),
            longest: u32::MAX,
            longest_raw: usize::MAX,
        }
    }

    fn up(mut m: wire::Failure) -> Result<wire::Failure, Refuse> {
        m.up(2, &mut Hop::of(&terms())).map(|()| m)
    }

    fn down(mut m: wire::Failure) -> Result<wire::Failure, Refuse> {
        m.down(2, &mut Hop::of(&terms())).map(|()| m)
    }

    fn old(log_file: Option<&str>) -> wire::Failure {
        wire::Failure {
            log_file: log_file.map(str::to_owned),
            exit_text: Some("e".to_owned()),
            ..Default::default()
        }
    }

    fn new(path: Option<&str>, fill_id: Option<&str>) -> wire::Failure {
        wire::Failure {
            log: wire::FailureLog {
                path: path.map(str::to_owned),
                fill_id: fill_id.map(str::to_owned),
                ..Default::default()
            }
            .into(),
            ..old(None)
        }
    }

    #[test]
    fn down_up_is_identity() {
        for x in [old(None), old(Some("")), old(Some("p"))] {
            assert_eq!(up(x.clone()).and_then(down), Ok(x));
        }
    }

    #[test]
    fn up_down_is_identity() {
        for y in [old(None), new(Some(""), None), new(Some("p"), None)] {
            assert_eq!(down(y.clone()).and_then(up), Ok(y));
        }
    }

    #[test]
    fn no_path_is_refused() {
        let why = Refuse::malformed("a log without a path").of("Failure");
        assert_eq!(down(new(None, None)), Err(why));
    }

    #[test]
    fn an_id_is_refused() {
        let why = Refuse::malformed("a log that says which run wrote it").of("Failure");
        assert_eq!(down(new(Some("p"), Some("f"))), Err(why));
    }

    /// This does what a call to number 1 does. The feature is off there, so its fallback takes the
    /// id out, and the converter gets a log with only a path.
    #[test]
    fn without_the_feature_the_path_crosses() {
        let sent = |features: &Features| {
            let mut failure = pb::Failure {
                log: pb::FailureLog::default()
                    .with_path("p")
                    .with_fill_id("f")
                    .into(),
                exit_text: Some("e".to_owned()),
                ..Default::default()
            };
            failure.outgoing(features).expect("goes out");
            wire::Failure::decode_from_slice(&failure.encode_to_vec()).expect("decodes")
        };
        let at_1 = terms().features;
        assert_eq!(sent(&at_1), new(Some("p"), None));
        let crossed = down(sent(&at_1)).expect("a path alone");
        assert_eq!(crossed, old(Some("p")));
        assert_eq!(crossed.check(1, &at_1), Ok(()));

        let all = Features::new(features::ALL, |_| None);
        assert_eq!(sent(&all), new(Some("p"), Some("f")));
    }
}
