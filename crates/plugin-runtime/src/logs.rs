//! Re-emit a plugin's forwarded `tracing` events on the host subscriber under the
//! plugin's **own** target.
//!
//! `tracing`'s macros take a `'static` target, fixed at the call site, so the host
//! cannot write `debug!(target: <string from the plugin>, ..)`. Re-emitting under
//! one fixed target (`heph::plugin`) would break every per-crate directive:
//! `HEPH_LOG=net_client=debug` would never match an event from a plugin's
//! dependency `net_client`, and its debug events would fall to the default `info`
//! level.
//!
//! Instead each distinct `(target, level)` gets a callsite built at runtime and
//! registered like a macro's static one. So `EnvFilter` (and every other layer)
//! sees the plugin's module path exactly as if the crate were linked into the
//! host. Callsites are leaked, because `tracing` requires `'static` metadata. The
//! targets compiled into the loaded plugins bound the set. It is also capped at
//! [`MAX_TARGETS`] per level, past which events fall back to `heph::plugin`.
//!
//! The other direction: [`set_plugin_log_filter`] records the host's filter as a
//! portable `pb::LogFilter`. The loader hands it to each plugin, so that the plugin
//! can drop what the host would discard before formatting and forwarding it.
//!
//! A plugin's lines reach the host unredacted, so the host scrubs each one of
//! the credential material this process holds ([`add_log_redaction`]).

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use hdriver_support::redact::{MaterialHistory, Needles, redact_str};
use hplugin::driver::REDACT_MIN_LEN;
use plugin_abi::protocol::pb;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use tracing::field::{FieldSet, Value, display};
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata};
// tracing-core, not tracing's hidden re-exports: building a callsite at runtime
// is tracing-core's documented API and tracing's copy of it is not stable.
use tracing_core::Kind;
use tracing_core::callsite::Callsite;

/// Distinct targets interned per level before falling back to [`FALLBACK_TARGET`].
/// A real plugin (module paths of the plugin and its deps) stays far below it. It
/// bounds what a plugin that sends made-up targets can leak.
const MAX_TARGETS: usize = 4096;

/// Target used once [`MAX_TARGETS`] is reached; the plugin's target is then
/// carried in the message instead.
const FALLBACK_TARGET: &str = "heph::plugin";

/// The fields every re-emitted event carries. `plugin` repeats the target: the
/// host's formatter hides targets, and without it a plugin's line reads like
/// heph's own.
const FIELDS: &[&str] = &["message", "plugin"];

/// Metadata [`PluginCallsite::metadata`] returns if its own is unset. The
/// construction order rules that out. This exists to keep that path panic-free.
struct FallbackCallsite;
static FALLBACK_CALLSITE: FallbackCallsite = FallbackCallsite;
static FALLBACK_META: Metadata<'static> = tracing_core::metadata! {
    name: "plugin event",
    target: FALLBACK_TARGET,
    level: Level::TRACE,
    fields: FIELDS,
    callsite: &FALLBACK_CALLSITE,
    kind: Kind::EVENT,
};

impl Callsite for FallbackCallsite {
    fn set_interest(&self, _: Interest) {}

    fn metadata(&self) -> &Metadata<'_> {
        &FALLBACK_META
    }
}

/// A runtime-built event callsite. `meta` is set once, right after the callsite
/// is leaked, because its `FieldSet` must name the callsite's own `'static`
/// address. That is before the callsite is registered or published, so nobody
/// sees it unset.
struct PluginCallsite {
    meta: OnceLock<Metadata<'static>>,
}

impl Callsite for PluginCallsite {
    fn set_interest(&self, _: Interest) {
        // Interest is not cached: `emit` asks the dispatcher's `enabled` each time.
    }

    fn metadata(&self) -> &Metadata<'_> {
        self.meta.get().unwrap_or(&FALLBACK_META)
    }
}

/// Per-level map from target to its interned metadata.
type Interned = HashMap<Box<str>, &'static Metadata<'static>>;

fn level_index(level: Level) -> usize {
    match level {
        Level::ERROR => 0,
        Level::WARN => 1,
        Level::INFO => 2,
        Level::DEBUG => 3,
        Level::TRACE => 4,
    }
}

fn tables() -> &'static [RwLock<Interned>; 5] {
    static TABLES: OnceLock<[RwLock<Interned>; 5]> = OnceLock::new();
    TABLES.get_or_init(Default::default)
}

/// Build, leak and register a callsite for `(target, level)`.
fn new_callsite(target: &str, level: Level) -> &'static Metadata<'static> {
    let target: &'static str = Box::leak(target.into());
    let cs: &'static PluginCallsite = Box::leak(Box::new(PluginCallsite {
        meta: OnceLock::new(),
    }));
    let meta = cs.meta.get_or_init(|| {
        Metadata::new(
            "plugin event",
            target,
            level,
            None,
            None,
            Some(target),
            FieldSet::new(FIELDS, tracing_core::identify_callsite!(cs)),
            Kind::EVENT,
        )
    });
    tracing_core::callsite::register(cs);
    meta
}

/// The interned metadata for `(target, level)`, or `None` once the per-level cap
/// is reached.
fn intern(target: &str, level: Level) -> Option<&'static Metadata<'static>> {
    let table = tables().get(level_index(level))?;
    if let Some(meta) = table
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(target)
    {
        return Some(meta);
    }
    let mut w = table.write().unwrap_or_else(PoisonError::into_inner);
    // Re-check: another thread may have interned it between the two locks.
    if let Some(meta) = w.get(target) {
        return Some(meta);
    }
    if w.len() >= MAX_TARGETS {
        return None;
    }
    let meta = new_callsite(target, level);
    w.insert(target.into(), meta);
    Some(meta)
}

/// Re-emit one plugin event on the host's current dispatcher under `target`,
/// scrubbed of the [live redaction set](add_log_redaction). Every interface a
/// plugin is loaded over forwards its lines through here, so none can miss the
/// scrubbing.
pub fn emit(level: Level, target: &str, message: &str) {
    // Cheap global reject before interning: nothing is listening at this level.
    if level > LevelFilter::current() {
        return;
    }
    // Scrub both. The message carries the plugin's own fields, which its SDK
    // renders into the line before sending it. The target is re-emitted as the
    // `plugin` field and as the callsite's target.
    let needles = log_needles();
    let target = &*scrub(needles.as_ref(), target);
    let message = &*scrub(needles.as_ref(), message);
    show(level, target, message);
}

/// The most fields of one event that are shown.
const MOST_FIELDS: usize = 128;

/// A field of an event that is not rendered into a line yet.
#[derive(Debug, Clone, Copy)]
pub struct EventField<'a> {
    pub name: &'a str,
    pub value: &'a str,
    /// The value is not a text, and is shown without quotes.
    pub rendered: bool,
}

/// [`emit`] for an event whose fields arrive one by one. Each is scrubbed before it is quoted,
/// because quoting changes a secret that has a line break in it.
pub fn emit_event<'a>(
    level: Level,
    target: &str,
    message: &str,
    fields: impl Iterator<Item = EventField<'a>>,
) {
    if level > LevelFilter::current() {
        return;
    }
    let needles = log_needles();
    let needles = needles.as_ref();
    let mut line = scrub(needles, message).into_owned();
    for field in fields.take(MOST_FIELDS) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&scrub(needles, field.name));
        line.push('=');
        let value = scrub(needles, field.value);
        match field.rendered {
            true => line.push_str(&value),
            false => line.push_str(&format!("{value:?}")),
        }
    }
    show(level, &scrub(needles, target), &line);
}

/// Sends the event to the host's dispatcher. The caller has scrubbed `target` and `message`.
fn show(level: Level, target: &str, message: &str) {
    let Some(meta) = intern(target, level) else {
        match level {
            Level::ERROR => tracing::error!(target: FALLBACK_TARGET, plugin = %target, "{message}"),
            Level::WARN => tracing::warn!(target: FALLBACK_TARGET, plugin = %target, "{message}"),
            Level::INFO => tracing::info!(target: FALLBACK_TARGET, plugin = %target, "{message}"),
            Level::DEBUG => tracing::debug!(target: FALLBACK_TARGET, plugin = %target, "{message}"),
            Level::TRACE => tracing::trace!(target: FALLBACK_TARGET, plugin = %target, "{message}"),
        }
        return;
    };
    tracing::dispatcher::get_default(|dispatch| {
        if !dispatch.enabled(meta) {
            return;
        }
        let fields = meta.fields();
        let (Some(msg_field), Some(plugin_field)) =
            (fields.field("message"), fields.field("plugin"))
        else {
            return;
        };
        let plugin = display(target);
        let values = [
            (&msg_field, Some(&message as &dyn Value)),
            (&plugin_field, Some(&plugin as &dyn Value)),
        ];
        dispatch.event(&Event::new(meta, &fields.value_set(&values)));
    });
}

/// Most values the live redaction set holds. Past it the oldest is dropped.
/// A set that only grew would hold every token a long-lived host (the
/// editor's language server) ever refreshed. A refresh replaces a value,
/// so the value dropped is the one that was replaced first. Each value is a
/// secret of about a kilobyte, so the set stays within a few megabytes. Its
/// encoded forms, which an error or an event needs, stay within a few tens of
/// megabytes.
const MAX_LOG_REDACTIONS: usize = 1024;

/// The secret values every plugin log line is scrubbed of: the credential
/// material this process has acquired or read from its store.
///
/// The set is process-global, because a plugin's log sink is. A cdylib installs
/// its forwarding subscriber once, and its lines name no request or engine whose
/// own set could be used. Nothing is removed when an engine is dropped, since
/// another engine in the process may hold the same material.
/// [`MAX_LOG_REDACTIONS`] is the bound instead.
#[derive(Default)]
struct LiveRedactions {
    /// Oldest first, for eviction.
    order: VecDeque<Arc<str>>,
    known: HashSet<Arc<str>>,
    /// The [escaped forms](escaped_forms) of each value of `order` that has any.
    /// They are computed once, when the value is added, and removed with it.
    escaped: HashMap<Arc<str>, Vec<String>>,
    /// The values that live [`HeldRedactions`] hold. They are not in `order`, because its limit would
    /// let them push out material.
    held: HashMap<Arc<str>, Held>,
    /// [`line_needles`](Self::line_needles), built on the first call after a change.
    needles: OnceLock<Option<Arc<Needles>>>,
    /// [`all_needles`](Self::all_needles), built on the first call after a change.
    all: OnceLock<Option<Arc<Needles>>>,
    /// Which credential's materials hold each value of `order`. Every value is
    /// recorded for the credential it is material of. It leaves only once no
    /// kept material of any credential has it, or by eviction.
    history: MaterialHistory,
}

/// A value of [`LiveRedactions::held`].
struct Held {
    /// How many [`HeldRedactions`] hold it.
    holders: usize,
    /// Its [`escaped_forms`].
    escaped: Vec<String>,
}

impl LiveRedactions {
    /// Add `values`, a material of the credential resolved under `key`
    /// (acquired, read from a store or handed out). It becomes that
    /// credential's current material, unless it is one of its kept materials
    /// already. A refresh removes a value only once no credential keeps it.
    /// Returns whether the set changed.
    fn add(&mut self, key: &str, values: &[&str], max: usize) -> bool {
        let rotated = self.history.rotate(key, [], values.iter().copied());
        self.apply(&rotated.removed, values.iter().copied(), max)
    }

    /// Add `new`, the material that replaced `held` for the credential
    /// resolved under `key`. The credential keeps its newest
    /// [`KEPT_MATERIALS`] materials. The values of an older one are dropped,
    /// unless a kept material of any credential has them. Returns whether the
    /// set changed.
    fn rotate<'a>(
        &mut self,
        key: &str,
        held: impl IntoIterator<Item = &'a str>,
        new: &[&'a str],
        max: usize,
    ) -> bool {
        let rotated = self.history.rotate(key, held, new.iter().copied());
        self.apply(&rotated.removed, new.iter().copied(), max)
    }

    /// Drop `removed`, then add each of `values` that is not in the set. A
    /// value that [`MAX_LOG_REDACTIONS`] dropped is added back. A value shorter
    /// than [`REDACT_MIN_LEN`] is skipped, because scrubbing it would corrupt
    /// ordinary output. Returns whether the set changed.
    fn apply<'a>(
        &mut self,
        removed: &[Arc<str>],
        values: impl IntoIterator<Item = &'a str>,
        max: usize,
    ) -> bool {
        let mut changed = false;
        if !removed.is_empty() {
            let before = self.order.len();
            self.order.retain(|v| !removed.contains(v));
            for v in removed {
                self.known.remove(v);
                self.escaped.remove(v);
            }
            changed = self.order.len() != before;
        }
        for v in values {
            if v.len() < REDACT_MIN_LEN || self.known.contains(v) {
                continue;
            }
            let v: Arc<str> = v.into();
            self.known.insert(Arc::clone(&v));
            let forms = escaped_forms(&v);
            if !forms.is_empty() {
                self.escaped.insert(Arc::clone(&v), forms);
            }
            self.order.push_back(v);
            changed = true;
        }
        while self.order.len() > max {
            if let Some(old) = self.order.pop_front() {
                self.known.remove(&old);
                self.escaped.remove(&old);
            }
        }
        if changed {
            self.forget_scrubbers();
        }
        changed
    }

    /// Hold each of `values` once more.
    fn hold(&mut self, values: &[Arc<str>]) {
        for v in values {
            let held = self.held.entry(Arc::clone(v)).or_insert_with(|| Held {
                holders: 0,
                escaped: escaped_forms(v),
            });
            held.holders += 1;
        }
        self.forget_scrubbers();
    }

    /// Undo one [`hold`](Self::hold) of each of `values`.
    fn release<'a>(&mut self, values: impl IntoIterator<Item = &'a Arc<str>>) {
        for v in values {
            if let Some(held) = self.held.get_mut(v) {
                held.holders -= 1;
                if held.holders == 0 {
                    self.held.remove(v);
                }
            }
        }
        self.forget_scrubbers();
    }

    /// The set changed. The next text to scrub builds its scrubber, so many changes without a text
    /// between them cost no build.
    fn forget_scrubbers(&mut self) {
        self.needles = OnceLock::new();
        self.all = OnceLock::new();
    }

    /// Every value of the set. A scrubber has all of them, because two scrubbers in a row leave the
    /// rest of a value that contains a shorter one.
    fn values(&self) -> impl Iterator<Item = &str> {
        self.order.iter().chain(self.held.keys()).map(|v| &**v)
    }

    /// The scrubber of log lines: each value and its [`escaped_forms`]. `None` when the set is empty.
    fn line_needles(&self) -> Option<Arc<Needles>> {
        let build = || {
            let of_held = self.held.values().map(|h| &h.escaped);
            let escaped = self.escaped.values().chain(of_held).flatten();
            Needles::new(self.values().chain(escaped.map(String::as_str)))
        };
        self.needles.get_or_init(build).clone()
    }

    /// The scrubber of errors and events: each value and its [`encoded_forms`]. A text is searched
    /// once for each form, so log lines, which are many, are not searched for base64. Every call
    /// returns the same scrubber until the set changes.
    fn all_needles(&self) -> Option<Arc<Needles>> {
        let build = || {
            let encoded: Vec<String> = self.values().flat_map(encoded_forms).collect();
            let encoded = encoded.iter().map(String::as_str);
            Needles::new(self.values().chain(encoded))
        };
        self.all.get_or_init(build).clone()
    }

    /// Whether every value in `values` is already held, or under the floor.
    fn holds<'a>(&self, values: impl IntoIterator<Item = &'a str>) -> bool {
        values
            .into_iter()
            .all(|v| v.len() < REDACT_MIN_LEN || self.known.contains(v))
    }
}

/// Values that every plugin log line, error and event is scrubbed of while this exists. It is for
/// values that one run owns, such as the signatures that a credential answered it with. They have no
/// limit and do not count for the one of [`add_log_redaction`]. An empty one takes no lock and
/// allocates nothing.
#[derive(Default)]
pub struct HeldRedactions {
    values: HashSet<Arc<str>>,
}

impl HeldRedactions {
    /// Also hold `values`, without those too short to be scrubbed ([`REDACT_MIN_LEN`]).
    pub fn add<'a>(&mut self, values: impl IntoIterator<Item = &'a str>) {
        let mut new: Vec<Arc<str>> = Vec::new();
        for v in values {
            if v.len() >= REDACT_MIN_LEN && !self.values.contains(v) {
                let v: Arc<str> = v.into();
                self.values.insert(Arc::clone(&v));
                new.push(v);
            }
        }
        if !new.is_empty() {
            live_redactions()
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .hold(&new);
        }
    }
}

impl Drop for HeldRedactions {
    fn drop(&mut self) {
        if !self.values.is_empty() {
            live_redactions()
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .release(&self.values);
        }
    }
}

/// Shows how many values it holds, and none of them.
impl std::fmt::Debug for HeldRedactions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HeldRedactions({} values)", self.values.len())
    }
}

/// Every form that an error or an event is scrubbed of for `secret`, beside `secret` itself: escaped,
/// as a part of a URL and in base64. Empty for a secret too short to be scrubbed
/// ([`REDACT_MIN_LEN`]). Only this function decides the forms, both for the live redaction set and
/// for the secrets that only one request knows.
pub fn encoded_forms(secret: &str) -> Vec<String> {
    if secret.len() < REDACT_MIN_LEN {
        return Vec::new();
    }
    let mut forms = escaped_forms(secret);
    forms.extend(base64_forms(secret));
    forms
}

/// The forms of `secret` that a log line may hold, where they differ from
/// `secret` itself. They are: as Rust's `Debug` writes it, which is how a
/// plugin's SDK renders a text or debug field; as JSON does, when that differs;
/// and as a URL holds it, because an HTTP client's error quotes the URL.
fn escaped_forms(secret: &str) -> Vec<String> {
    let unquoted = |quoted: String| -> Option<String> {
        let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
        (inner != secret).then(|| inner.to_owned())
    };
    let mut forms: Vec<String> = unquoted(format!("{secret:?}")).into_iter().collect();
    // A string always encodes. If it ever did not, the other forms would still be returned.
    if let Some(json) = serde_json::to_string(secret).ok().and_then(unquoted)
        && !forms.contains(&json)
    {
        forms.push(json);
    }
    forms.extend(percent_encoded(secret));
    forms
}

/// `secret` as a part of a URL, with every byte percent-encoded that is not an unreserved character
/// (RFC 3986, section 2.3). The codes are in upper case, as most clients write them, and in lower
/// case where that differs. Empty if nothing is encoded.
fn percent_encoded(secret: &str) -> Vec<String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~".contains(&b);
    if secret.bytes().all(plain) {
        return Vec::new();
    }
    let mut forms = [(); 2].map(|()| String::with_capacity(secret.len() * 3));
    let [upper, lower] = &mut forms;
    for b in secret.bytes() {
        if plain(b) {
            upper.push(char::from(b));
            lower.push(char::from(b));
        } else {
            upper.push_str(&format!("%{b:02X}"));
            lower.push_str(&format!("%{b:02x}"));
        }
    }
    let mut forms = Vec::from(forms);
    forms.dedup();
    forms
}

/// The characters that `secret` gives in a base64 text, wherever in the text it begins. Three bytes
/// are four characters, so there are three ways to begin, each in two alphabets. A character that
/// also holds a bit of what is before or after the secret is left out, since that is not known.
fn base64_forms(secret: &str) -> Vec<String> {
    let mut forms = Vec::with_capacity(6);
    for before in 0..3 {
        let mut bytes = vec![0; before];
        bytes.extend_from_slice(secret.as_bytes());
        let whole = (before * 8).div_ceil(6)..bytes.len() * 8 / 6;
        for alphabet in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
            let encoded = alphabet.encode(&bytes);
            forms.extend(encoded.get(whole.clone()).map(str::to_owned));
        }
    }
    forms
}

fn live_redactions() -> &'static RwLock<LiveRedactions> {
    static SET: OnceLock<RwLock<LiveRedactions>> = OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Scrub `values`, a material of the credential resolved under `key`, out
/// of every plugin log line forwarded from now on.
///
/// The engine calls this with the secrets of each credential material when it
/// acquires one or reads it from its store, before any plugin is handed it,
/// and on every hand-out. The material is recorded as `key`'s current one,
/// unless it is one of `key`'s kept materials already. So a value stays
/// scrubbed while any credential keeps it: a refresh of another credential
/// that was handed the same value does not remove it
/// ([`rotate_log_redaction`]).
///
/// This is best-effort, like the scrubbing of the run log. Each event is
/// scrubbed on its own, for the value and three encoded forms of it: as Rust's
/// `Debug` escapes it, which is how the SDK renders a field; as JSON does; and
/// percent-encoded as in a URL, in upper or lower case. These pass through:
///
/// - a secret that a plugin splits across two events;
/// - a secret in base64, which is only looked for in errors and events
///   ([`live_needles`]), because they are few;
/// - a secret escaped twice (the `Debug` of a JSON text that holds it);
/// - a line forwarded before the value was added, such as a source plugin that
///   logs the material it is about to return.
pub fn add_log_redaction<'a>(key: &str, values: impl IntoIterator<Item = &'a str>) {
    let values: Vec<&str> = values.into_iter().collect();
    let set = live_redactions();
    // The common case is a store or cell hit on material added before: a read
    // lock, and no rebuild.
    {
        let set = set.read().unwrap_or_else(PoisonError::into_inner);
        if set.holds(values.iter().copied()) && set.history.keeps(key, values.iter().copied()) {
            return;
        }
    }
    set.write()
        .unwrap_or_else(PoisonError::into_inner)
        .add(key, &values, MAX_LOG_REDACTIONS);
}

/// Scrub `new`, the material that replaced `held` for the credential
/// resolved under `key` (a refresh), out of every plugin log line forwarded
/// from now on. The credential keeps its newest [`KEPT_MATERIALS`] materials.
/// The values of an older one are not scrubbed any more, unless a kept material
/// of any credential has them. The bound [`MAX_LOG_REDACTIONS`] still holds.
///
/// [`KEPT_MATERIALS`]: hdriver_support::redact::KEPT_MATERIALS
pub fn rotate_log_redaction<'a>(
    key: &str,
    held: impl IntoIterator<Item = &'a str>,
    new: impl IntoIterator<Item = &'a str>,
) {
    let new: Vec<&str> = new.into_iter().collect();
    live_redactions()
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .rotate(key, held, &new, MAX_LOG_REDACTIONS);
}

/// Record `values` as the material that a run was handed for the credential
/// resolved under `key`, when nothing has recorded one for it yet. A later
/// [`rotate_log_redaction`] of another credential handed the same value
/// then leaves it in the set while this one still holds it. Nothing is
/// added to the set. [`add_log_redaction`] records the material under the
/// same key at hand-out, so this only covers a material handed to a run
/// some other way.
pub fn seed_log_redaction<'a>(key: &str, values: impl IntoIterator<Item = &'a str>) {
    let set = live_redactions();
    // Every run of a credential after its first: a read lock.
    if set
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .history
        .kept(key)
        > 0
    {
        return;
    }
    set.write()
        .unwrap_or_else(PoisonError::into_inner)
        .history
        .seed(key, values);
}

/// Whether plugin log lines are scrubbed of `value`. It is for the tests of
/// callers that add or rotate values.
#[doc(hidden)]
pub fn log_redaction_holds(value: &str) -> bool {
    let set = live_redactions()
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    value.len() >= REDACT_MIN_LEN && (set.known.contains(value) || set.held.contains_key(value))
}

/// The scrubber of errors and events over the live redaction set ([`add_log_redaction`]), `None` when
/// it is empty. Its values are all those that heph knows as secrets, whichever credential has them,
/// so the engine also scrubs its reports of a failure with it. It searches for base64 too, which the
/// scrubber of log lines does not. Every call returns the same scrubber until the set changes.
pub fn live_needles() -> Option<Arc<Needles>> {
    live_redactions()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .all_needles()
}

/// The scrubber of log lines over the live redaction set.
fn log_needles() -> Option<Arc<Needles>> {
    live_redactions()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .line_needles()
}

/// `s` scrubbed of `needles`; `s` itself when there are none.
fn scrub<'s>(needles: Option<&Arc<Needles>>, s: &'s str) -> Cow<'s, str> {
    match needles {
        Some(n) => Cow::Owned(redact_str(n, s)),
        None => Cow::Borrowed(s),
    }
}

/// `text` from a plugin as part of one line that the user reads. It is scrubbed of the live redaction
/// set, then escaped, line breaks included, and only then cut to `cap` bytes. The order matters: a cut
/// first could leave half of a secret, and an escape first could leave a form that is not found.
pub(crate) fn shown_on_a_line(text: &str, cap: usize) -> String {
    let needles = live_needles();
    let line = scrub(needles.as_ref(), text).replace('\n', "\\n");
    hcore::diagnostic::bound_text(&line, cap, &mut false)
}

/// The host's log filter, handed to each plugin at load ([`plugin_log_filter`]).
/// `None` until the host sets one. A plugin loaded before that gets no filter
/// and forwards everything.
static LOG_FILTER: RwLock<Option<pb::LogFilter>> = RwLock::new(None);

/// Record the host's log filter for every plugin loaded from now on. `directives`
/// is the `EnvFilter` directive string in effect, `max` that filter's
/// `max_level_hint`. Plugins already loaded are not re-sent it.
pub fn set_plugin_log_filter(directives: &str, max: Option<LevelFilter>) {
    let filter = log_filter(directives, max);
    *LOG_FILTER.write().unwrap_or_else(PoisonError::into_inner) = Some(filter);
}

/// The filter to hand a plugin being loaded, if the host set one.
pub(crate) fn plugin_log_filter() -> Option<pb::LogFilter> {
    LOG_FILTER
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Express the host's filter in the portable `pb::LogFilter` shape. A plain
/// `target=level` list is converted directive by directive. Anything else becomes
/// just the filter's overall maximum: span or field directives, which no plugin
/// can evaluate, and syntax that this reader may read differently from
/// `EnvFilter`. A plugin may forward too much, since the host filters again.
fn log_filter(directives: &str, max: Option<LevelFilter>) -> pb::LogFilter {
    plain_directives(directives).unwrap_or_else(|| pb::LogFilter {
        default_level: Some(pb_level(max.unwrap_or(LevelFilter::TRACE)).into()),
        ..Default::default()
    })
}

/// `directives` read as `EnvFilter` reads a plain list, or `None` if it is not
/// one. `Targets::from_str` does not work here: it accepts some `EnvFilter` strings
/// and reads them more narrowly, so a plugin would drop what the host shows. It
/// reads `info,` as ERROR, `x=` as `x` at ERROR, and `[span]=trace` as a literal
/// target.
///
/// `EnvFilter`'s rules: empty pieces are skipped; a bare piece is the default
/// level if it parses as one, else a target at TRACE; `target=` is TRACE. A
/// repeated target or default keeps the most verbose level, so the result is never
/// narrower than `EnvFilter`'s.
fn plain_directives(directives: &str) -> Option<pb::LogFilter> {
    fn merge(slot: &mut Option<LevelFilter>, level: LevelFilter) {
        *slot = Some(slot.map_or(level, |l| l.max(level)));
    }
    let mut default = None;
    let mut targets: HashMap<&str, Option<LevelFilter>> = HashMap::new();
    for piece in directives.split(',') {
        if piece.is_empty() {
            continue;
        }
        if piece.contains(|c: char| matches!(c, '[' | ']' | '{' | '}') || c.is_whitespace()) {
            return None;
        }
        match piece.split_once('=') {
            None => match piece.parse::<LevelFilter>() {
                Ok(level) => merge(&mut default, level),
                Err(_) => merge(targets.entry(piece).or_default(), LevelFilter::TRACE),
            },
            Some((target, level)) => {
                if target.is_empty() || level.contains('=') {
                    return None;
                }
                let level = if level.is_empty() {
                    LevelFilter::TRACE
                } else {
                    level.parse().ok()?
                };
                merge(targets.entry(target).or_default(), level);
            }
        }
    }
    Some(pb::LogFilter {
        default_level: Some(pb_level(default.unwrap_or(LevelFilter::OFF)).into()),
        directives: targets
            .into_iter()
            .filter_map(|(target, level)| {
                Some(pb::log_filter::Directive {
                    target_prefix: Some(target.to_string()),
                    level: Some(pb_level(level?).into()),
                    ..Default::default()
                })
            })
            .collect(),
        ..Default::default()
    })
}

fn pb_level(level: LevelFilter) -> pb::LogLevel {
    use pb::LogLevel as L;
    match level.into_level() {
        None => L::Off,
        Some(Level::ERROR) => L::Error,
        Some(Level::WARN) => L::Warn,
        Some(Level::INFO) => L::Info,
        Some(Level::DEBUG) => L::Debug,
        Some(Level::TRACE) => L::Trace,
    }
}

#[cfg(test)]
mod filter_tests {
    use super::{LevelFilter, log_filter, pb};
    use pb::LogLevel as L;
    use pb::log_filter::Directive;

    fn dir(prefix: &str, level: L) -> Directive {
        Directive {
            target_prefix: Some(prefix.to_string()),
            level: Some(level.into()),
            ..Default::default()
        }
    }

    fn level(l: L) -> Option<buffa::EnumValue<L>> {
        Some(l.into())
    }

    #[test]
    fn target_directives_map_one_to_one() {
        let mut f = log_filter(
            "info,fuser=error,net_client=debug",
            Some(LevelFilter::DEBUG),
        );
        f.directives
            .sort_by(|a, b| a.target_prefix.cmp(&b.target_prefix));
        assert_eq!(f.default_level, level(L::Info));
        assert_eq!(
            f.directives,
            vec![dir("fuser", L::Error), dir("net_client", L::Debug)]
        );
    }

    /// Without a bare level, `EnvFilter` drops whatever no directive names, so the plugin must too.
    #[test]
    fn no_default_level_is_off() {
        let f = log_filter("net_client=debug", Some(LevelFilter::DEBUG));
        assert_eq!(f.default_level, level(L::Off));
    }

    /// A plugin cannot evaluate a span directive, so it is sent only the maximum.
    #[test]
    fn span_directive_falls_back_to_the_maximum() {
        let f = log_filter("info,[build]=trace", Some(LevelFilter::TRACE));
        assert_eq!(f.default_level, level(L::Trace));
        assert_eq!(f.directives, vec![]);
    }

    /// The proto's matching rule, written out independently of `Targets`: the
    /// longest matching prefix decides, else the default.
    fn admits(filter: &pb::LogFilter, target: &str, level: tracing::Level) -> bool {
        // Absent, unspecified or unknown: TRACE, admit everything.
        let to_filter = |l: Option<buffa::EnumValue<L>>| match l.and_then(|l| l.as_known()) {
            Some(L::Off) => LevelFilter::OFF,
            Some(L::Error) => LevelFilter::ERROR,
            Some(L::Warn) => LevelFilter::WARN,
            Some(L::Info) => LevelFilter::INFO,
            Some(L::Debug) => LevelFilter::DEBUG,
            _ => LevelFilter::TRACE,
        };
        let prefix = |d: &Directive| d.target_prefix.clone().unwrap_or_default();
        let allowed = filter
            .directives
            .iter()
            .filter(|d| target.starts_with(prefix(d).as_str()))
            .max_by_key(|d| prefix(d).len())
            .map_or(filter.default_level, |d| d.level);
        level <= to_filter(allowed)
    }

    /// A plugin may forward more than the host shows, never less. This is checked
    /// against the real `EnvFilter`: the filter sent to the plugin admits every
    /// event the host shows, at every level, for every target, inside a span and
    /// out.
    #[test]
    fn plugin_never_drops_what_the_host_shows() {
        use std::sync::{Arc, Mutex};
        use tracing::{Event, Level, Subscriber};
        use tracing_subscriber::EnvFilter;
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

        struct Shown(Arc<Mutex<Vec<(String, Level)>>>);
        impl<S: Subscriber> Layer<S> for Shown {
            fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
                let meta = event.metadata();
                self.0
                    .lock()
                    .expect("lock")
                    .push((meta.target().to_string(), *meta.level()));
            }
        }

        const INPUTS: &[&str] = &[
            "",
            "info",
            "info,",
            ",info",
            "debug,,net_client=trace",
            "net_client=",
            "info,net_client=",
            "info,[build]=trace",
            "info,net_client[build]=trace",
            "info,[{x}]=off",
            "info,net_client[{x}]=off",
            "net_client[{x}]=trace,net_client=off",
            "3",
            "INFO,net_client=Debug",
            "net_client",
            "off,net_client=error",
            "warn,net=error,net_client=debug",
            "info,net_client=debug,net_client=warn",
            "info,fuser=error,object_store=warn",
        ];
        const TARGETS: &[&str] = &[
            "net_client::client",
            "net_spec",
            "reqwest",
            "fuser",
            "other",
        ];
        const LEVELS: &[Level] = &[
            Level::ERROR,
            Level::WARN,
            Level::INFO,
            Level::DEBUG,
            Level::TRACE,
        ];

        for input in INPUTS {
            // The host falls back to its default for a string EnvFilter rejects.
            let Ok(env) = EnvFilter::try_new(input) else {
                continue;
            };
            let sent = log_filter(input, env.max_level_hint());
            let shown = Arc::new(Mutex::new(Vec::new()));
            let sub = tracing_subscriber::registry()
                .with(env)
                .with(Shown(shown.clone()));
            hcore::blocking::with_default(&tracing::Dispatch::new(sub), || {
                let all = || {
                    for target in TARGETS {
                        for level in LEVELS {
                            super::emit(*level, target, "m");
                        }
                    }
                };
                all();
                tracing::error_span!("build", x = 1).in_scope(all);
            });
            for (target, level) in shown.lock().expect("lock").iter() {
                assert!(
                    admits(&sent, target, *level),
                    "HEPH_LOG={input:?}: host shows {target} at {level}, plugin filter {sent:?} drops it"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::redact_str;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    type Seen = Arc<Mutex<Vec<(String, Level, String)>>>;

    struct Capture(Seen);

    /// Renders an event as `<message> plugin=<plugin>`.
    #[derive(Default)]
    struct Msg {
        message: String,
        plugin: String,
    }
    impl Visit for Msg {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.message = value.to_string();
            }
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            match field.name() {
                "message" => self.message = format!("{value:?}"),
                "plugin" => self.plugin = format!("{value:?}"),
                _ => {}
            }
        }
    }

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let mut m = Msg::default();
            event.record(&mut m);
            let meta = event.metadata();
            self.0.lock().expect("lock").push((
                meta.target().to_string(),
                *meta.level(),
                format!("{} plugin={}", m.message, m.plugin),
            ));
        }
    }

    /// A line a loaded plugin forwards, `level` as it crosses the interface
    /// (1 error to 5 trace).
    fn log(level: u8, target: &str, message: &str) {
        let level = match level {
            1 => Level::ERROR,
            2 => Level::WARN,
            3 => Level::INFO,
            4 => Level::DEBUG,
            _ => Level::TRACE,
        };
        super::emit(level, target, message);
    }

    fn capture(filter: &str, f: impl FnOnce()) -> Vec<(String, Level, String)> {
        let seen = Seen::default();
        let sub = tracing_subscriber::registry()
            .with(EnvFilter::new(filter))
            .with(Capture(seen.clone()));
        hcore::blocking::with_default(&tracing::Dispatch::new(sub), f);
        seen.lock().expect("lock").clone()
    }

    /// If every plugin event were re-emitted as `heph::plugin`,
    /// `RUST_LOG=info,net_client=debug` would show no `net_client` line.
    #[test]
    fn per_crate_directive_matches_the_plugins_target() {
        let seen = capture("info,net_client=debug", || {
            log(4, "net_client::client", "pulling manifest");
            log(4, "reqwest::connect", "filtered out");
            log(3, "reqwest::connect", "kept at info");
            log(5, "net_client::client", "below net_client=debug");
        });
        assert_eq!(
            seen,
            vec![
                (
                    "net_client::client".to_string(),
                    Level::DEBUG,
                    "pulling manifest plugin=net_client::client".to_string()
                ),
                (
                    "reqwest::connect".to_string(),
                    Level::INFO,
                    "kept at info plugin=reqwest::connect".to_string()
                ),
            ]
        );
    }

    /// A target is interned once per level. A later subscriber with a different
    /// filter still decides for the callsite that is interned already.
    #[test]
    fn interned_callsite_is_reused_under_a_different_filter() {
        let on = capture("plugtest_reuse=debug", || {
            log(4, "plugtest_reuse", "a");
            log(4, "plugtest_reuse", "b");
        });
        assert_eq!(on.len(), 2);
        let off = capture("plugtest_reuse=info", || {
            log(4, "plugtest_reuse", "c");
        });
        assert_eq!(off, vec![]);
    }

    // The live redaction set is process-global, so each test below scrubs
    // values of its own: tests run as threads of one process under `cargo
    // test`.

    /// The messages `capture` saw, in order.
    fn messages(seen: Vec<(String, Level, String)>) -> Vec<String> {
        seen.into_iter().map(|(_, _, m)| m).collect()
    }

    /// A value added after a plugin logged is scrubbed from its next line on:
    /// the set is live, not fixed when the plugin loaded.
    #[test]
    fn a_secret_in_a_message_is_scrubbed_from_when_it_is_added() {
        let seen = capture("plugtest_redact_msg=info", || {
            log(3, "plugtest_redact_msg", "before tok-msg-0123456789");
            super::add_log_redaction("plugtest-msg", ["tok-msg-0123456789"]);
            log(3, "plugtest_redact_msg", "after tok-msg-0123456789 end");
        });
        assert_eq!(
            messages(seen),
            vec![
                "before tok-msg-0123456789 plugin=plugtest_redact_msg",
                "after [redacted] end plugin=plugtest_redact_msg",
            ]
        );
    }

    /// A plugin's fields reach the host rendered into its line (` key=value`,
    /// by the SDK's forwarding layer), and the target is re-emitted as the
    /// `plugin` field and the callsite's target: both are scrubbed.
    #[test]
    fn a_secret_in_a_field_is_scrubbed() {
        super::add_log_redaction("plugtest-field", ["tok-field-0123456789"]);
        let seen = capture("info", || {
            log(
                3,
                "plugtest_redact_field",
                "presenting token=\"tok-field-0123456789\" user=\"me\"",
            );
            log(3, "plugtest_tok-field-0123456789", "in the target");
        });
        assert_eq!(
            seen,
            vec![
                (
                    "plugtest_redact_field".to_string(),
                    Level::INFO,
                    "presenting token=\"[redacted]\" user=\"me\" plugin=plugtest_redact_field"
                        .to_string()
                ),
                (
                    "plugtest_[redacted]".to_string(),
                    Level::INFO,
                    "in the target plugin=plugtest_[redacted]".to_string()
                ),
            ]
        );
    }

    /// A plugin may put anything into the name of a field, too.
    #[test]
    fn a_secret_in_the_name_of_a_field_is_scrubbed() {
        super::add_log_redaction("plugtest-name", ["tok-name-0123456789"]);
        let field = super::EventField {
            name: "of.tok-name-0123456789",
            value: "me",
            rendered: false,
        };
        let seen = capture("plugtest_redact_name=info", || {
            let fields = std::iter::once(field);
            super::emit_event(Level::INFO, "plugtest_redact_name", "asked", fields);
        });
        assert_eq!(
            messages(seen),
            vec!["asked of.[redacted]=\"me\" plugin=plugtest_redact_name"]
        );
    }

    /// An event with more fields is still shown, with its first 128.
    #[test]
    fn an_event_has_at_most_128_fields() {
        let names: Vec<_> = (0..129).map(|nth| format!("f{nth}")).collect();
        let fields = names.iter().map(|name| super::EventField {
            name,
            value: "1",
            rendered: true,
        });
        let seen = capture("plugtest_many_fields=info", || {
            super::emit_event(Level::INFO, "plugtest_many_fields", "many", fields);
        });
        let shown: Vec<_> = (0..128).map(|nth| format!("f{nth}=1")).collect();
        assert_eq!(
            messages(seen),
            vec![format!(
                "many {} plugin=plugtest_many_fields",
                shown.join(" ")
            )]
        );
    }

    /// One event whose message spans lines is scrubbed whole. A secret split
    /// across two *events* is not found, because each is scrubbed on its own.
    #[test]
    fn a_secret_on_the_second_line_of_an_event_is_scrubbed() {
        super::add_log_redaction("plugtest-line2", ["tok-line2-0123456789"]);
        let seen = capture("plugtest_redact_lines=info", || {
            log(
                3,
                "plugtest_redact_lines",
                "material:\n  token: tok-line2-0123456789\n  done",
            );
        });
        assert_eq!(
            messages(seen),
            vec!["material:\n  token: [redacted]\n  done plugin=plugtest_redact_lines"]
        );
    }

    /// A secret with a quote, a backslash, a line break or a control
    /// character reaches heph escaped: the plugin's SDK renders a text or
    /// debug field as `Debug` writes it, and a plugin may log the JSON it
    /// sends. Both forms are scrubbed, and so is the secret as it is.
    #[test]
    fn a_secret_escaped_in_a_field_is_scrubbed() {
        // A PEM key, a JSON service account, and what `Debug` and JSON
        // escape differently.
        for (n, secret) in [
            "-----BEGIN KEY-----\nMIIescA1==\n-----END KEY-----\n",
            "{\"type\":\"sa\",\"key\":\"a\\nb-esc\"}",
            "esc\u{1b}[31m-0123456789",
        ]
        .into_iter()
        .enumerate()
        {
            super::add_log_redaction(&format!("plugtest-esc-{n}"), [secret]);
            let json = serde_json::to_string(secret).expect("json");
            let seen = capture("plugtest_redact_esc=info", || {
                log(3, "plugtest_redact_esc", &format!("sent key={secret:?} on"));
                log(3, "plugtest_redact_esc", &format!("sent key={json} on"));
                log(3, "plugtest_redact_esc", &format!("sent key={secret} on"));
            });
            assert_eq!(
                messages(seen),
                vec![
                    "sent key=\"[redacted]\" on plugin=plugtest_redact_esc",
                    "sent key=\"[redacted]\" on plugin=plugtest_redact_esc",
                    "sent key=[redacted] on plugin=plugtest_redact_esc",
                ],
                "{secret:?}"
            );
        }
    }

    #[test]
    fn a_secret_in_a_url_is_scrubbed() {
        super::add_log_redaction("plugtest-url", ["ab+cd/ef==ü-url"]);
        let upper = "https://h/?t=ab%2Bcd%2Fef%3D%3D%C3%BC-url&x=1";
        let lower = "https://h/?t=ab%2bcd%2fef%3d%3d%c3%bc-url&x=1";
        let seen = capture("plugtest_redact_url=info", || {
            log(3, "plugtest_redact_url", upper);
            log(3, "plugtest_redact_url", lower);
        });
        let shown = "https://h/?t=[redacted]&x=1";
        assert_eq!(
            messages(seen),
            [(); 2].map(|()| format!("{shown} plugin=plugtest_redact_url"))
        );
        let needles = super::live_needles();
        for url in [upper, lower] {
            assert_eq!(super::scrub(needles.as_ref(), url), shown);
        }
        assert!(super::percent_encoded("A-z_0.9~").is_empty());
        // No letter in a code, so there is one form.
        assert_eq!(super::percent_encoded("a b"), ["a%20b"]);
    }

    /// `text` in base64 with what every client may choose: the alphabet, and whether it is padded.
    fn in_base64(text: &str) -> [String; 4] {
        use base64::Engine as _;
        use base64::engine::general_purpose as b64;
        [
            b64::STANDARD.encode(text),
            b64::STANDARD_NO_PAD.encode(text),
            b64::URL_SAFE.encode(text),
            b64::URL_SAFE_NO_PAD.encode(text),
        ]
    }

    /// An `Authorization: Basic` header holds the secret after a user name of any length. Only the
    /// base64 characters that also hold a bit of what is around the secret stay.
    #[test]
    fn a_secret_in_base64_is_scrubbed_wherever_it_begins() {
        // The first one gives a different text in each alphabet.
        for (n, secret) in ["~~~???~~~???", "8 bytes?", "ünïcödé-tök"]
            .into_iter()
            .enumerate()
        {
            super::add_log_redaction(&format!("plugtest-b64-{n}"), [secret]);
            let needles = super::live_needles();
            for (before, after) in (0..7).flat_map(|b| (0..4).map(move |a| (b, a))) {
                let around = |len: usize| "user:x:".get(..len).expect("so many");
                let text = format!("{}{secret}{}", around(before), around(after));
                for encoded in in_base64(&text) {
                    let header = format!("Authorization: Basic {encoded}\r\nHost: h");
                    let shown = super::scrub(needles.as_ref(), &header).into_owned();
                    let at = format!("{before} {after} {encoded}: {shown}");
                    let rest = shown.strip_prefix("Authorization: Basic ").expect(&at);
                    let rest = rest.strip_suffix("\r\nHost: h").expect(&at);
                    let (left, right) = rest.split_once("[redacted]").expect(&at);
                    assert!(
                        encoded.starts_with(left) && encoded.ends_with(right),
                        "{at}"
                    );
                    assert_eq!(left.len(), (before * 8).div_ceil(6), "{at}");
                    let whole = (before + secret.len()) * 8 / 6;
                    assert_eq!(right.len(), encoded.len() - whole, "{at}");
                }
            }
        }
    }

    /// Log lines are many, so they are not searched for base64. An error and an event are.
    #[test]
    fn a_log_line_is_searched_for_fewer_forms_than_an_error() {
        let secret = "tok-b64-log-0123456789";
        super::add_log_redaction("plugtest-b64-log", [secret]);
        let [encoded, ..] = in_base64(secret);
        let seen = capture("plugtest_redact_b64=info", || {
            log(3, "plugtest_redact_b64", &format!("{encoded} {secret}"));
        });
        let line = format!("{encoded} [redacted] plugin=plugtest_redact_b64");
        assert_eq!(messages(seen), [line]);
        let shown = super::scrub(super::live_needles().as_ref(), &encoded).into_owned();
        assert!(shown.starts_with("[redacted]"), "{shown}");
    }

    /// A secret of the minimum length has base64 forms of ten characters, too long to occur in a text
    /// by chance. A shorter secret has no forms at all.
    #[test]
    fn ordinary_text_is_not_scrubbed_of_encoded_forms() {
        let mut set = super::LiveRedactions::default();
        let short = "tok7sh?";
        assert!(short.len() < hplugin::driver::REDACT_MIN_LEN);
        assert!(!set.add("short", &[short], 1024));
        assert!(set.all_needles().is_none(), "nothing is scrubbed for it");
        assert!(set.add("a", &["a secret", "password"], 1024));
        let needles = set.all_needles().expect("needles");
        let least = needles.values().map(<[u8]>::len).min();
        assert_eq!(least, Some(hplugin::driver::REDACT_MIN_LEN));

        let [short, ..] = in_base64(short);
        let [near, ..] = in_base64("a secre, passwor, A SECRET, PASSWORD");
        let text = format!(
            "{short} {near} https://h/a%20secre?q=pass%20word&of=sha256:9f86d081884c7d659a2feaa0c55\n\
             \ta secre t, pass word, PASSWORD +/+/+/+/ ==== %2f%2F"
        );
        assert_eq!(redact_str(&needles, &text), text);
    }

    /// The engine rebuilds its own scrubber when this one is a different object, so the object must
    /// change with the set, and only then.
    #[test]
    fn the_scrubber_of_errors_is_one_until_the_set_changes() {
        let mut set = super::LiveRedactions::default();
        assert!(set.all_needles().is_none());
        let first = "tok-first-0123456789";
        assert!(set.add("a", &[first], 1024));
        let one = set.all_needles().expect("needles");
        assert!(!set.add("a", &[first], 1024));
        let same = set.all_needles().expect("needles");
        assert!(super::Arc::ptr_eq(&one, &same), "nothing has changed");

        for i in 1..=5 {
            let was = set.all_needles().expect("needles");
            assert!(set.rotate("a", [], &[format!("tok-{i}-0123456789").as_str()], 1024));
            let is = set.all_needles().expect("needles");
            assert!(!super::Arc::ptr_eq(&was, &is), "{i}");
        }
        // The first one has left, and its encoded forms with it.
        let needles = set.all_needles().expect("needles");
        let [gone, ..] = in_base64(first);
        let [kept, ..] = in_base64("tok-5-0123456789");
        let shown = redact_str(&needles, &format!("{gone} {kept}"));
        assert!(shown.starts_with(&format!("{gone} [redacted]")), "{shown}");
    }

    /// The escaped forms leave with their secret, whether it is evicted or
    /// rotated out. A secret that escaping does not change has none.
    #[test]
    fn escaped_forms_leave_with_their_secret() {
        let mut set = super::LiveRedactions::default();
        let quoted = |i: usize| format!("tok\"en-{i:04}");
        assert!(set.add("a", &[quoted(0).as_str(), "plain-value-0123"], 2));
        assert_eq!(set.escaped.len(), 1, "only the quoted one");
        assert!(set.add("b", &["other-value-0123"], 2));
        assert!(set.escaped.is_empty(), "evicted with its secret");

        let mut set = super::LiveRedactions::default();
        assert!(set.add("a", &[quoted(0).as_str()], 1024));
        for i in 1..=6 {
            assert!(set.rotate("a", [quoted(i - 1).as_str()], &[quoted(i).as_str()], 1024));
        }
        assert_eq!(set.escaped.len(), set.order.len());
        let needles = set.line_needles().expect("needles");
        assert_eq!(
            redact_str(&needles, "tok\\\"en-0000 tok\\\"en-0006"),
            "tok\\\"en-0000 [redacted]"
        );
    }

    /// A value under `REDACT_MIN_LEN` is never added: scrubbing it would
    /// corrupt ordinary output that merely contains those bytes.
    #[test]
    fn a_secret_under_the_floor_is_not_scrubbed() {
        let short = "tok7sh";
        assert!(short.len() < hplugin::driver::REDACT_MIN_LEN);
        super::add_log_redaction("plugtest-short", [short]);
        let seen = capture("plugtest_redact_short=info", || {
            log(3, "plugtest_redact_short", "value tok7sh stays");
        });
        assert_eq!(
            messages(seen),
            vec!["value tok7sh stays plugin=plugtest_redact_short"]
        );
    }

    /// Past its bound the set drops its oldest value, and stops scrubbing it;
    /// a value added again is not a second entry.
    #[test]
    fn the_set_is_bounded_and_drops_its_oldest_value() {
        let mut set = super::LiveRedactions::default();
        assert!(set.add("a", &["value-one-0123", "value-two-0123"], 2));
        assert!(!set.add("a", &["value-one-0123", "short"], 2));
        assert!(set.holds(["value-one-0123", "short"]));
        assert!(set.add("b", &["value-three-0123"], 2));
        assert!(!set.holds(["value-one-0123"]));
        assert!(set.holds(["value-two-0123", "value-three-0123"]));
        let needles = set.line_needles().expect("needles");
        assert_eq!(
            redact_str(&needles, "value-one-0123 value-two-0123 value-three-0123"),
            "value-one-0123 [redacted] [redacted]"
        );
    }

    /// A refreshed credential keeps its current material and the 4 before it.
    /// The material acquired first leaves the set and the scrubber at the
    /// fifth refresh. Another credential's value stays.
    #[test]
    fn a_rotation_keeps_the_current_material_and_the_four_before_it() {
        use hdriver_support::redact::KEPT_MATERIALS;
        let mut set = super::LiveRedactions::default();
        let tok = |i: usize| format!("rotating-token-{i:04}");
        assert!(set.add("cred", &[tok(0).as_str()], 1024));
        assert!(set.add("other", &["unrelated-value-0123"], 1024));
        for i in 1..=1000 {
            assert!(set.rotate("cred", [tok(i - 1).as_str()], &[tok(i).as_str()], 1024));
            assert!(set.order.len() <= KEPT_MATERIALS + 1, "{i}");
        }
        assert_eq!(set.order.len(), KEPT_MATERIALS + 1);
        assert!(set.holds([
            tok(1000 - KEPT_MATERIALS + 1).as_str(),
            "unrelated-value-0123"
        ]));
        assert!(!set.holds([tok(1000 - KEPT_MATERIALS).as_str()]));
        assert!(!set.holds([tok(0).as_str()]));
        // A rotation to a kept material changes nothing.
        assert!(!set.rotate("cred", [], &[tok(998).as_str()], 1024));
        // Nor does adding one, as a hand-out of it does.
        assert!(!set.add("cred", &[tok(997).as_str()], 1024));
        let needles = set.line_needles().expect("needles");
        assert_eq!(
            redact_str(&needles, &format!("{} {}", tok(995), tok(996))),
            format!("{} [redacted]", tok(995))
        );
    }

    /// Two credentials are handed to a run with the same value, and one
    /// refreshes six times. The other never refreshes, so the value stays
    /// scrubbed.
    #[test]
    fn a_value_another_seeded_credential_holds_survives_six_rotations() {
        let mut set = super::LiveRedactions::default();
        let t0 = "shared-spawn-token-0000";
        let tok = |i: usize| format!("file-token-{i:04}-xx");
        assert!(set.add("file", &[t0], 1024));
        set.history.seed("file", [t0]);
        set.history.seed("env", [t0]);
        let mut held = t0.to_string();
        for i in 1..=6 {
            let new = tok(i);
            assert!(set.rotate("file", [held.as_str()], &[new.as_str()], 1024));
            held = new;
        }
        assert!(set.holds([t0]), "the env credential still holds it");
        assert!(!set.holds([tok(1).as_str()]));
    }

    /// Two credentials acquire (or read from a store) the same value, and no
    /// run seeds either. When one has refreshed often enough to let the value
    /// go, it stays scrubbed while the other holds it. When the other lets it
    /// go too, it leaves the set.
    #[test]
    fn a_value_is_scrubbed_until_every_credential_adding_it_lets_it_go() {
        let mut set = super::LiveRedactions::default();
        let t0 = "shared-store-token-0000";
        let rotate_six = |set: &mut super::LiveRedactions, key: &str| {
            let mut held = t0.to_string();
            for i in 1..=6 {
                let new = format!("{key}-token-{i:04}-xx");
                set.rotate(key, [held.as_str()], &[new.as_str()], 1024);
                held = new;
            }
        };
        assert!(set.add("a", &[t0], 1024));
        assert!(!set.add("b", &[t0], 1024), "already scrubbed");
        rotate_six(&mut set, "a");
        assert!(set.holds([t0]), "b still holds it");
        rotate_six(&mut set, "b");
        assert!(!set.holds([t0]), "nothing holds it");
        let needles = set.line_needles().expect("needles");
        assert_eq!(redact_str(&needles, t0), t0);
    }

    /// Two runs can hold one value: it leaves with the last of them. The values
    /// do not use up the limit of the material, and leave no part of a longer
    /// value that contains the material.
    #[test]
    fn a_held_value_stays_until_its_last_holder_and_pushes_no_material_out() {
        let mut set = super::LiveRedactions::default();
        let material = "material-0123";
        assert!(set.add("cred", &[material], 2));
        let held: Vec<super::Arc<str>> = (0..40)
            .map(|i| format!("{material}\"held-{i:02}").into())
            .collect();
        set.hold(&held);
        set.hold(&held[..1]);
        let shown = |set: &super::LiveRedactions, text: &str| {
            let line = redact_str(&set.line_needles().expect("needles"), text);
            let error = redact_str(&set.all_needles().expect("needles"), text);
            assert_eq!(line, error);
            line
        };
        let text = format!("{material} {} {:?} {}", held[0], held[0], held[39]);
        assert_eq!(
            shown(&set, &text),
            "[redacted] [redacted] \"[redacted]\" [redacted]"
        );

        set.release(&held);
        let text = format!("{material} {} {}", held[0], held[39]);
        assert_eq!(
            shown(&set, &text),
            "[redacted] [redacted] [redacted]\"held-39"
        );
        set.release(&held[..1]);
        assert!(set.held.is_empty());
        assert!(set.holds([material]));
    }

    /// A log line is scrubbed of a value from when a guard gets it until the
    /// guard is dropped. A value that is added twice is released all the same.
    #[test]
    fn a_guard_holds_its_values_until_it_is_dropped() {
        let value = "guarded-value-0123";
        let shown = || {
            let seen = capture("plugtest_guard=info", || {
                log(3, "plugtest_guard", &format!("a {value} short"));
            });
            messages(seen).join("\n")
        };
        let mut guard = super::HeldRedactions::default();
        guard.add([value, "short"]);
        guard.add([value]);
        assert_eq!(format!("{guard:?}"), "HeldRedactions(1 values)");
        assert!(super::log_redaction_holds(value));
        assert_eq!(shown(), "a [redacted] short plugin=plugtest_guard");
        drop(guard);
        assert!(!super::log_redaction_holds(value));
        assert_eq!(shown(), format!("a {value} short plugin=plugtest_guard"));
    }
}
