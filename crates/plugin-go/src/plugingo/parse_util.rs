//! What the Go drivers' `parse` share besides their deps (for those, see
//! [`deps`](super::deps)): package-relative outputs and the def hash.

use hcore::debug_hash::DebugHasher;
use hmodel::htaddr::Addr;
use hplugin::driver::targetdef::Output;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use xxhash_rust::xxh3::Xxh3Default;

/// `path` (package-relative) as a workspace-relative path.
pub(crate) fn pkg_path(pkg: &str, path: &str) -> String {
    if pkg.is_empty() {
        path.to_string()
    } else {
        format!("{pkg}/{path}")
    }
}

/// A target's `out`, each package-relative path a collected file output under
/// `pkg`, written back as `codegen` says. Sorted by group: a target's artifacts
/// come in the order of its outputs, and the order of a map differs from run to
/// run.
pub(crate) fn pkg_outputs(
    pkg: &str,
    out: &HashMap<String, Vec<String>>,
    codegen: &CodegenMode,
) -> Vec<Output> {
    let mut out: Vec<_> = out.iter().collect();
    out.sort_unstable_by_key(|(group, _)| *group);
    out.into_iter()
        .map(|(group, paths)| Output {
            group: group.clone(),
            paths: paths
                .iter()
                .map(|p| Path {
                    content: Content::FilePath(pkg_path(pkg, p)),
                    codegen_tree: codegen.clone(),
                    collect: true,
                })
                .collect(),
        })
        .collect()
}

/// The def hash of a `driver` target at `addr`: `def`'s `Hash`, as lowercase hex
/// bytes. `driver` only names the `HEPH_DEBUG_HASH` dump.
pub(crate) fn def_hash(driver: &str, addr: &Addr, def: &impl Hash) -> Vec<u8> {
    let mut h = DebugHasher::new(Xxh3Default::new(), || format!("{driver}_{}", addr.format()));
    def.hash(&mut h);
    format!("{:x}", h.finish()).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs_are_sorted_by_group() {
        let groups = ["", "addrs", "embed", "hdr", "lib", "pkg", "test", "xtest"];
        let out = groups
            .iter()
            .rev()
            .map(|g| (g.to_string(), vec![format!("{g}.b"), format!("{g}.a")]))
            .collect();
        let outputs = pkg_outputs("p", &out, &CodegenMode::None);
        let got: Vec<&str> = outputs.iter().map(|o| o.group.as_str()).collect();
        assert_eq!(got, groups);
        let paths: Vec<_> = outputs.iter().flat_map(|o| &o.paths).take(2).collect();
        assert!(
            matches!(&*paths, [
                Path { content: Content::FilePath(b), .. },
                Path { content: Content::FilePath(a), .. },
            ] if b == "p/.b" && a == "p/.a"),
            "a group's paths stay in their order: {paths:?}"
        );
    }
}
