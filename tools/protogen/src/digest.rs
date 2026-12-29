//! The digest's lines, and the digests over them. The format is frozen: the goldens in
//! `tests/ledger.rs` hold every form a line can take.

use crate::model::{Fallback, Gate, Life, Protocol, Scope};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// `digest(0)`.
pub const ZERO: [u8; 8] = [0; 8];

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn gate(life: &Life) -> String {
    match &life.gate {
        Gate::Base => "base".to_owned(),
        Gate::Feature(name) => format!("feature:{name}"),
        Gate::Replaces(key) => format!("replaces:{key}"),
    }
}

/// The lines of number `n`, sorted by bytes, each ending in LF. `converters` has the SHA-256 of
/// the vectors file of each number that has one.
pub fn lines(protocol: &Protocol, converters: &BTreeMap<u32, [u8; 32]>, n: u32) -> Vec<String> {
    let mut out = Vec::new();
    for f in protocol.features.values().filter(|f| f.since == n) {
        let (name, side) = (&f.name, f.side.as_str());
        let scope = match f.scope {
            Scope::Connection => "connection",
            Scope::Component => "component",
        };
        let fallback = match &f.fallback {
            Fallback::Drop { .. } => "drop".to_owned(),
            Fallback::Refuse => "refuse".to_owned(),
            Fallback::Marker => "marker".to_owned(),
            Fallback::Default { reply, .. } if reply.is_empty() => "default:-".to_owned(),
            Fallback::Default { reply, .. } => format!("default:{}", hex(reply)),
        };
        let link = if f.link { " link=1" } else { "" };
        out.push(format!(
            "feature {name} side={side} scope={scope} fallback={fallback}{link}\n"
        ));
    }
    for m in protocol.messages.values() {
        let message = &m.name;
        if m.since == n {
            let unset = if m.unset { " unset=1" } else { "" };
            let cancel = if m.cancel { " cancel=1" } else { "" };
            out.push(format!("message {message}{unset}{cancel}\n"));
        }
        for f in m.fields.iter().filter(|f| f.life.since == n) {
            let (number, name, ty, label) = (f.number, &f.name, &f.ty, &f.label);
            let gate = gate(&f.life);
            let records = match &f.records {
                Some(record) => format!(" records={record}"),
                None => String::new(),
            };
            out.push(format!(
                "field {message}.{number} name={name} type={ty} label={label} gate={gate}{records}\n"
            ));
        }
    }
    for e in protocol.enums.values() {
        for v in e.values.iter().filter(|v| v.life.since == n) {
            let (number, name, gate) = (v.number, &v.name, gate(&v.life));
            out.push(format!(
                "value {}.{number} name={name} gate={gate}\n",
                e.name
            ));
        }
    }
    for op in protocol.ops.values().filter(|op| op.life.since == n) {
        let (id, name, to, kind) = (op.id, op.full_name(), op.to.as_str(), op.kind.as_str());
        let (req, reply, gate) = (&op.request, &op.reply, gate(&op.life));
        out.push(format!(
            "op {id} name={name} to={to} kind={kind} req={req} reply={reply} gate={gate}\n"
        ));
    }
    let retired = protocol.lives().filter(|(_, life)| life.until == Some(n));
    out.extend(retired.map(|(key, _)| format!("retire {key}\n")));
    if let Some(sha256) = converters.get(&n) {
        out.push(format!("converter sha256={}\n", hex(sha256)));
    }
    out.sort_unstable();
    out
}

/// SHA-256 over a number's lines.
pub fn fingerprint(lines: &[String]) -> [u8; 32] {
    Sha256::digest(lines.concat()).into()
}

/// `digest(N)` from `digest(N-1)` and the lines of N.
pub fn next(previous: [u8; 8], lines: &[String]) -> [u8; 8] {
    let mut sha = Sha256::new();
    sha.update(previous);
    sha.update(fingerprint(lines));
    let full: [u8; 32] = sha.finalize().into();
    let mut out = ZERO;
    for (to, from) in out.iter_mut().zip(full) {
        *to = from;
    }
    out
}
