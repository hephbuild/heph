//! How a driver tells the host about scratch references.
//!
//! A target that references a scratch cache records it as an ordinary [`Input`]
//! with `hashed: false, runtime: false`, marked with the annotation below. That
//! is a graph edge that materializes nothing and adds nothing to the parent's
//! key.
//!
//! A driver uses annotations to tell the *host* something about a dependency
//! edge. [`stage::READ_ONLY_ANNOTATION`](crate::stage::READ_ONLY_ANNOTATION) and
//! [`stage::STAGE_PER_FILE_ANNOTATION`](crate::stage::STAGE_PER_FILE_ANNOTATION)
//! are two others. Between heph and a loaded plugin the annotation travels as the
//! input's `role`, `SCRATCH`, and each side converts one to the other.
//!
//! The *settings* never travel this way. They are in the spec config of the
//! referenced `scratch` target, which the host reads directly. There is one copy
//! of them, so two consumers cannot disagree.

/// Input annotation marking a dep edge as a scratch reference. Value must be the
/// string `"true"`.
///
/// A driver sets it when the target declares the reference (pluginexec's
/// `scratch` attribute). The engine reads it, resolves the referenced declaration
/// and mounts its directory. An input without it is an ordinary dependency.
pub use hplugin::driver::input_facts::SCRATCH_ANNOTATION;

/// `origin_id` prefix for scratch inputs, followed by `|` and the reference's
/// position. A scratch is unhashed, so its position reaches no cache key.
///
/// It differs from the dep prefixes, so a scratch can never collide with a dep
/// group named `scratch`, and `heph inspect` shows what the id is.
pub const SCRATCH_ORIGIN_PREFIX: &str = "scratch";

/// True when `annotations` marks an input as a scratch reference.
pub fn is_scratch(annotations: &std::collections::BTreeMap<String, String>) -> bool {
    annotations.get(SCRATCH_ANNOTATION).map(String::as_str) == Some("true")
}

/// The dep edge for the `i`th scratch reference of a target.
///
/// `hashed: false, runtime: false` is the contract. A scratch materializes no
/// artifacts, because its declaration has none. It must not change the target's
/// cache key, because a target's outputs must be identical whether its scratch is
/// warm, cold, or absent.
///
/// The edge puts the scratch in the graph: `heph query revdeps` answers "who
/// shares this cache?", and a bad addr is an ordinary `TargetNotFoundError`.
///
/// Every driver that references a scratch uses this function, so the origin id,
/// the annotation and the flags are the same for all of them.
pub fn input(r#ref: hplugin::driver::TargetAddr, i: usize) -> hplugin::driver::targetdef::Input {
    use hplugin::driver::targetdef::{Input, InputMode, InputOrigin};
    let annotations =
        std::collections::BTreeMap::from([(SCRATCH_ANNOTATION.to_string(), "true".to_string())]);
    Input::standard(
        r#ref,
        InputMode::Standard,
        format!("{SCRATCH_ORIGIN_PREFIX}|{i}"),
        annotations,
    )
    .with_hashed(false)
    .with_runtime(false)
    .with_origin(InputOrigin::Scratch)
}

/// The dep edges for a target's `scratch` attribute, resolved against
/// `package`, each built by [`input`].
///
/// Order is the declared order. A repeated reference is refused, not silently
/// merged: it would mount one directory twice and set one env var twice, which is
/// a mistake in the target's definition.
pub fn inputs(
    refs: &[String],
    package: &hmodel::htpkg::PkgBuf,
) -> anyhow::Result<Vec<hplugin::driver::targetdef::Input>> {
    let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut out = Vec::with_capacity(refs.len());
    for (i, raw) in refs.iter().enumerate() {
        let r#ref = hplugin::driver::TargetAddr::parse(raw, package)?;
        let key = r#ref.to_string();
        if let Some(first) = seen.insert(key.clone(), i) {
            anyhow::bail!(
                "scratch {key} is referenced twice (positions {first} and {i}) — a scratch \
                 mounts at one path and sets one environment variable, so referencing it \
                 again does nothing; drop the duplicate"
            );
        }
        out.push(input(r#ref, i));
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
        assert!(is_scratch(&ann(&[("scratch", "true")])));
        assert!(!is_scratch(&ann(&[])));
        assert!(!is_scratch(&ann(&[("scratch", "false")])));
        // Only the exact string counts. If near-misses counted, a typo would
        // silently mean "yes".
        assert!(!is_scratch(&ann(&[("scratch", "1")])));
        assert!(!is_scratch(&ann(&[("scratch", "True")])));
    }

    #[test]
    fn an_unrelated_annotation_does_not_mark_a_scratch() {
        assert!(!is_scratch(&ann(&[("read_only", "true")])));
    }

    #[test]
    fn inputs_are_unhashed_annotated_edges_in_declared_order() {
        let pkg = hmodel::htpkg::PkgBuf::from("app");
        let got = inputs(&["//c:b".to_string(), ":a".to_string()], &pkg).expect("inputs");
        let summary: Vec<_> = got
            .iter()
            .map(|i| {
                (
                    i.r#ref.to_string(),
                    i.origin_id.as_str(),
                    is_scratch(&i.annotations),
                    i.annotations.len(),
                    i.hashed,
                    i.runtime,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("//c:b".to_string(), "scratch|0", true, 1, false, false),
                ("//app:a".to_string(), "scratch|1", true, 1, false, false),
            ]
        );
    }

    #[test]
    fn a_repeated_reference_is_refused_with_both_positions() {
        let pkg = hmodel::htpkg::PkgBuf::from("app");
        // `:a` and `//app:a` are the same target: the check is on the resolved addr.
        let Err(err) = inputs(
            &[":a".to_string(), "//x:y".to_string(), "//app:a".to_string()],
            &pkg,
        ) else {
            panic!("a duplicate must be refused");
        };
        assert_eq!(
            err.to_string(),
            "scratch //app:a is referenced twice (positions 0 and 2) — a scratch mounts at one \
             path and sets one environment variable, so referencing it again does nothing; drop \
             the duplicate"
        );
    }

    #[test]
    fn no_references_is_no_edges() {
        let pkg = hmodel::htpkg::PkgBuf::from("app");
        assert!(inputs(&[], &pkg).expect("inputs").is_empty());
    }
}
