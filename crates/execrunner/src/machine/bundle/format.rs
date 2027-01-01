//! The text of a bundle: one comment, and then the certificates as PEM. Tools skip
//! the comment.
//!
//! ```text
//! # heph CA bundle {"version":1,"replaced":{"SSL_CERT_FILE":"L2V0…"},"runner_cas":["5f70…"]}
//! -----BEGIN CERTIFICATE-----
//! ```

use super::{Bundle, Opened};
use crate::machine::certs::{self, CertSet, hex};
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pem::{EncodeConfig, LineEnding, Pem};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

const COMMENT: &str = "# heph CA bundle ";
const VERSION: u32 = 1;

/// The JSON in the comment.
#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    /// [`Bundle::replaced`]. The values are base64, because JSON holds only text and
    /// a path can be other bytes.
    replaced: BTreeMap<String, Option<String>>,
    /// The SHA-256 of each certificate that is a runner's.
    runner_cas: BTreeSet<String>,
}

pub(super) fn write(bundle: &Bundle) -> anyhow::Result<String> {
    let encoded = |value: &OsString| STANDARD.encode(value.as_bytes());
    let header = Header {
        version: VERSION,
        replaced: bundle
            .replaced
            .iter()
            .map(|(name, value)| (name.clone(), value.as_ref().map(encoded)))
            .collect(),
        runner_cas: bundle.runner.iter().map(|(sha, _)| hex(sha)).collect(),
    };
    let header = serde_json::to_string(&header).context("write the comment of a CA bundle")?;
    Ok(format!("{COMMENT}{header}\n{}", pem_of(&bundle.certs)))
}

/// `None` if heph did not write `text`.
pub(super) fn read(text: &[u8]) -> Option<Opened> {
    let line = text.split(|b| *b == b'\n').next()?;
    let header: Header = serde_json::from_slice(line.strip_prefix(COMMENT.as_bytes())?).ok()?;
    if header.version != VERSION {
        return None;
    }
    let decoded = |value: String| {
        let value = STANDARD.decode(value).ok()?;
        // An environment cannot hold a NUL.
        (!value.contains(&0)).then(|| OsString::from_vec(value))
    };
    let replaced = header.replaced.into_iter().map(|(name, value)| {
        let value = match value {
            Some(value) => Some(decoded(value)?),
            None => None,
        };
        Some((name, value))
    });
    let runner: CertSet = if header.runner_cas.is_empty() {
        CertSet::default()
    } else {
        let all: CertSet = certs::parse(text).ok()?.into_iter().collect();
        all.iter()
            .filter(|(sha, _)| header.runner_cas.contains(&hex(sha)))
            .map(|(_, cert)| cert.clone())
            .collect()
    };
    Some(Opened {
        replaced: replaced.collect::<Option<_>>()?,
        runner: (runner.len() == header.runner_cas.len()).then_some(runner)?,
    })
}

/// The certificates `certs` as PEM.
pub fn pem_of(certs: &CertSet) -> String {
    let config = EncodeConfig::new().set_line_ending(LineEnding::LF);
    certs
        .iter()
        .map(|(_, cert)| pem::encode_config(&Pem::new("CERTIFICATE", cert.to_vec()), config))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::OwnEnv;
    use crate::machine::certs::tests::der;
    use crate::machine::table::CA_VARS;

    fn set(certs: &[u8]) -> CertSet {
        certs.iter().map(|n| der(*n)).collect()
    }

    fn bundle(own: &OwnEnv, copied: &[&str], runner: &[u8]) -> Bundle {
        Bundle::new(own, copied.iter().copied(), set(&[1, 2, 3]), set(runner))
    }

    #[test]
    fn a_bundle_says_what_hephs_own_values_were_and_whose_the_cas_are() {
        let odd = OsString::from_vec(b"/corp \xff\n\".pem".to_vec());
        let own = OwnEnv::from([
            ("SSL_CERT_FILE".into(), odd.clone()),
            ("OTHER_CA".into(), odd.clone()),
            ("TOKEN".into(), "secret".into()),
        ]);
        let text = write(&bundle(&own, &["OTHER_CA"], &[2])).expect("write");
        let opened = read(text.as_bytes()).expect("read");
        assert_eq!(opened.runner, set(&[2]));
        assert_eq!(opened.replaced.len(), CA_VARS.len() + 1);
        for (name, value) in opened.replaced {
            let set = ["SSL_CERT_FILE", "OTHER_CA"].contains(&&*name);
            assert_eq!(value, set.then(|| odd.clone()), "{name}");
        }
    }

    /// Tools read the file, and they need the lines of PEM. The comment may not hide
    /// a certificate from them or add one.
    #[test]
    fn a_tool_finds_the_certificates_and_one_comment() {
        let own = OwnEnv::from([(
            "SSL_CERT_FILE".into(),
            "/x\n-----BEGIN CERTIFICATE-----\n".into(),
        )]);
        let text = write(&bundle(&own, &[], &[2])).expect("write");
        let found: CertSet = certs::parse(text.as_bytes())
            .expect("parse")
            .into_iter()
            .collect();
        assert_eq!(found, set(&[1, 2, 3]));
        let (comment, pem) = text.split_once('\n').expect("a comment");
        assert!(comment.starts_with("# ") && pem.starts_with("-----BEGIN"));
        assert!(pem.lines().all(|l| l.len() <= 64 && !l.contains('\r')));
        assert!(pem.ends_with("-----END CERTIFICATE-----\n"));
    }

    #[test]
    fn a_comment_that_heph_did_not_write_says_nothing() {
        let good = r#"{"version":1,"replaced":{"A":"L2E="},"runner_cas":[]}"#;
        assert!(read(format!("{COMMENT}{good}").as_bytes()).is_some());
        for bad in [
            "",
            "{}",
            "1",
            good.strip_suffix('}').expect("an object"),
            &good.replace(":1,", ":2,"),
            &good.replace("L2E=", "not base64"),
            // A NUL.
            &good.replace("L2E=", "AA=="),
            &good.replace("[]", r#"["00"]"#),
        ] {
            assert_eq!(read(format!("{COMMENT}{bad}\n").as_bytes()), None, "{bad}");
        }
        assert_eq!(read(good.as_bytes()), None);
    }
}
