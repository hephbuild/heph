//! How a driver tells the host that a target references a credential.
//!
//! The reference is an ordinary [`Input`] with `hashed: false, runtime: false`,
//! marked with the annotation below. That graph edge stages no files through the
//! normal input path and adds nothing to the parent's key.
//!
//! [`scratch`](crate::scratch) works the same way. Annotations are how a driver
//! tells the *host* something about a dependency edge, so a credential reference
//! needs no field of its own on `TargetDef` or `Input`.
//!
//! The two differ in what reaches the sandbox. For a scratch it is a symlink
//! that the driver places. For a credential it is a
//! [`CredentialMount`](hplugin::driver::CredentialMount) that the host resolved,
//! acquired and wrote, because the material belongs to the host and must never
//! be visible to the graph. The edge lets `heph query revdeps` and
//! `heph inspect deps` show the reference, and tells the engine which
//! credentials a target may receive.
//!
//! The *settings* never travel this way. They are in the spec config of the
//! referenced `credential` target, which the host reads directly. So there is
//! one copy of them, and two consumers cannot disagree about which identity to
//! use.
//!
//! [`Input`]: hplugin::driver::targetdef::Input

/// Input annotation marking a dep edge as a credential reference. Value must be
/// the string `"true"`.
///
/// The driver of the target that declared the reference sets it (pluginexec's
/// `credentials` attribute). The engine reads it, resolves the referenced
/// declaration, tries its sources in order and presents the material. An input
/// without it is an ordinary dependency.
pub use hplugin::driver::input_facts::CREDENTIAL_ANNOTATION;

/// `origin_id` prefix for credential inputs, followed by `|` and the
/// reference's position. A credential is unhashed, so its position reaches no
/// cache key.
///
/// It differs from the dep prefixes, so a credential can never collide with a
/// dep group named `credential`, and `heph inspect` shows what the id is.
pub const CREDENTIAL_ORIGIN_PREFIX: &str = "credential";

/// True when `annotations` marks an input as a credential reference.
pub fn is_credential(annotations: &std::collections::BTreeMap<String, String>) -> bool {
    annotations.get(CREDENTIAL_ANNOTATION).map(String::as_str) == Some("true")
}

/// How many credentials `target` declared: its inputs the engine treats as
/// credential references (both flags false *and* the annotation, the engine's
/// own predicate).
pub fn declared(target: hplugin::driver::RunDef<'_>) -> usize {
    target
        .inputs()
        .filter(|i| !i.hashed && !i.runtime && is_credential(i.annotations))
        .count()
}

/// Whether a run of `target` authenticates with the `mounts` the host
/// presented: `false` when it declared no credentials and received none.
///
/// For a driver that uses the mounts itself and does not give them to a
/// subprocess. A target that declared credentials and received fewer mounts is
/// refused. Without this check, a mount lost between host and driver would make
/// the run anonymous, and the 401 that follows would point at the server, not at
/// the lost mount.
pub fn check_presented(
    target: hplugin::driver::RunDef<'_>,
    mounts: &[hplugin::driver::CredentialMount],
) -> anyhow::Result<bool> {
    let declared = declared(target);
    if declared == 0 && mounts.is_empty() {
        return Ok(false);
    }
    anyhow::ensure!(
        mounts.len() >= declared,
        "{} declares {declared} credential(s), but the host presented {}. The host is likely \
         older than the driver; upgrade heph",
        target.addr.format(),
        mounts.len()
    );
    Ok(true)
}

/// The dep edges for a target's `credentials` attribute, resolved against
/// `package`.
///
/// Both flags must be false: nothing about a credential may enter `hashin`. That
/// covers the material, the chosen source, the declaration and the names of the
/// variables it presents. So adding a credential to a target cannot move its
/// cache key.
///
/// The edge puts the credential in the graph. `heph query revdeps` answers "who
/// needs this identity?", `heph inspect deps` shows it, and a bad addr is an
/// ordinary `TargetNotFoundError`, not a 403 much later.
///
/// Every driver that takes the attribute calls this function, so they all have
/// the same origin ids, annotation and refusal of duplicates.
pub fn inputs(
    refs: &[String],
    package: &hmodel::htpkg::PkgBuf,
) -> anyhow::Result<Vec<hplugin::driver::targetdef::Input>> {
    use anyhow::Context as _;
    use hplugin::driver::targetdef::{Input, InputMode, InputOrigin};
    use std::collections::BTreeMap;

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(refs.len());
    for (i, raw) in refs.iter().enumerate() {
        let r#ref = hplugin::driver::TargetAddr::parse(raw, package)
            .with_context(|| format!("credentials[{i}] {raw:?}"))?;
        let key = r#ref.to_string();
        if let Some(first) = seen.insert(key.clone(), i) {
            anyhow::bail!(
                "credential {key} is referenced twice (positions {first} and {i}) — a credential \
                 presents one set of variables and files, so referencing it again does nothing; \
                 drop the duplicate"
            );
        }
        let input = Input::standard(
            r#ref,
            InputMode::Standard,
            format!("{CREDENTIAL_ORIGIN_PREFIX}|{i}"),
            BTreeMap::from([(CREDENTIAL_ANNOTATION.to_string(), "true".to_string())]),
        );
        out.push(
            input
                .with_hashed(false)
                .with_runtime(false)
                .with_origin(InputOrigin::Credentials),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn ann(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_the_exact_true_marker_counts() {
        assert!(is_credential(&ann(&[("credential", "true")])));
        assert!(!is_credential(&ann(&[])));
        assert!(!is_credential(&ann(&[("credential", "false")])));
        // Only the exact string `true` counts. Otherwise a typo could make the
        // engine treat an ordinary dependency as a credential.
        assert!(!is_credential(&ann(&[("credential", "1")])));
        assert!(!is_credential(&ann(&[("credential", "True")])));
    }

    #[test]
    fn a_scratch_annotation_does_not_mark_a_credential() {
        assert!(!is_credential(&ann(&[("scratch", "true")])));
    }

    fn def(n: usize) -> hplugin::driver::targetdef::TargetDef {
        let refs: Vec<String> = (0..n).map(|i| format!("//auth:c{i}")).collect();
        let addr = hmodel::htaddr::parse_addr("//dl:file").expect("addr");
        hplugin::driver::targetdef::TargetDef {
            inputs: inputs(&refs, &addr.package).expect("inputs"),
            addr,
            ..Default::default()
        }
    }

    fn mount() -> hplugin::driver::CredentialMount {
        hplugin::driver::CredentialMount {
            addr: hmodel::htaddr::parse_addr("//auth:c0").expect("addr"),
            env: BTreeMap::new(),
            path_prefix: vec![],
            redact: vec![],
            netrc: None,
            helper: None,
        }
    }

    /// A target that declared nothing and received nothing runs anonymously. A
    /// declaration without its mount is refused, never run anonymously.
    #[test]
    fn check_presented_refuses_a_lost_mount() {
        let [none, one, two] = [def(0), def(1), def(2)];
        assert_eq!(declared((&two).into()), 2);
        assert!(!check_presented((&none).into(), &[]).expect("anonymous"));
        assert!(check_presented((&one).into(), &[mount()]).expect("declared"));
        let err = format!(
            "{:#}",
            check_presented((&one).into(), &[]).expect_err("lost mount")
        );
        assert!(err.contains("declares 1 credential(s)"), "{err}");
    }
}
