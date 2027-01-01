//! Every limit of the plugin protocol, in one table.
//!
//! A limit is part of the interface, and no digest covers it. So `protocol/limits.txt` holds all
//! limits, and a change to that file is reviewed like one to the ledger. A plugin author reads the
//! limits in the comments of `proto/protocol`. A test checks that those comments have each limit's
//! words, with the number of this table. No test finds a limit that only a comment has: add its row
//! here. [`Later`] says what a later version may do to a limit:
//!
//! - A limit above which heph refuses what a plugin sends is never lowered, and heph never adds one:
//!   an existing plugin may send more. The same holds for what a plugin refuses from heph.
//! - A limit is raised under a feature of the side that receives, which takes a protocol number.
//!   Otherwise the sender cannot know that the other side takes more.
//! - A limit at which text is only cut to be shown may move either way.

/// The unit of a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Things: names, messages, entries, lines.
    Count,
    Bytes,
    /// Unicode scalar values.
    Chars,
}

/// Whose limit it is: the side that receives. The other side never sends more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receiver {
    Heph,
    Plugin,
    /// heph and the plugin alike, each for what it receives.
    Both,
}

/// What the receiver does with something over the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// The call fails, or there is no connection.
    Refused,
    /// The first part is kept. This is only for what is shown.
    Cut,
    /// It reads as absent.
    Dropped,
}

/// Which way a later version may move the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Later {
    Never,
    /// Up, under a feature of the side that receives, or a marker where nothing else changes.
    Up,
    /// Up without a feature: no plugin sends or reads what it limits.
    UpFreely,
    Either,
}

/// One row, as `protocol/limits.txt` has it.
#[derive(Debug, Clone, Copy)]
pub struct Limit {
    pub name: &'static str,
    pub value: usize,
    pub unit: Unit,
    pub receiver: Receiver,
    pub over: Over,
    pub later: Later,
    /// Where a plugin author reads it: files of `proto/protocol`, each with the words of a comment.
    /// Empty: no plugin sends or reads what it limits.
    pub said: &'static [(&'static str, &'static str)],
}

macro_rules! limits {
    ($($(#[$doc:meta])* $name:ident = $value:expr, $unit:ident, $receiver:ident, $over:ident, $later:ident,
        [$(($file:literal, $words:literal)),* $(,)?];)*) => {
        $($(#[$doc])* pub const $name: usize = $value;)*

        /// All of them, in the order of `protocol/limits.txt`.
        pub const LIMITS: &[Limit] = &[$(Limit {
            name: stringify!($name),
            value: $name,
            unit: Unit::$unit,
            receiver: Receiver::$receiver,
            over: Over::$over,
            later: Later::$later,
            said: &[$(($file, $words)),*],
        }),*];
    };
}

const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;

limits! {
    // The handshake. A peer that was built with one of these limits refuses more forever.

    /// The most bytes an encoded hello may have.
    HELLO_MAX_BYTES = MIB, Bytes, Both, Refused, Never,
        [("hello.proto", "at most 1 MiB"), ("hello.proto", "a hello is longer than 1 MiB")];
    /// The most names one list of a hello may have.
    NAMES_MAX = 4096, Count, Both, Refused, Never,
        [
            ("hello.proto", "`provides` or `needs` has more than 4096 names"),
            ("host.proto", "as in a hello: at most 4096, each of at most 64 bytes"),
        ];
    /// The most bytes in the name of a feature.
    NAME_MAX_BYTES = 64, Bytes, Both, Refused, Never,
        [
            ("hello.proto", "a name in them is longer than 64 bytes"),
            ("host.proto", "as in a hello: at most 4096, each of at most 64 bytes"),
        ];
    /// The bytes that one protocol number takes in a hello's `digests`. Fewer are refused too.
    DIGEST_BYTES = 8, Bytes, Both, Refused, Never,
        [
            ("hello.proto", "`digests` is not 8 bytes for each number"),
            ("hello.proto", "8 bytes for each number from `min` to `max`, in that order"),
        ];
    /// How much of a peer's `software` is shown.
    SOFTWARE_SHOWN_BYTES = 256, Bytes, Both, Cut, Either,
        [("hello.proto", "at most 256 bytes of it, control characters escaped")];
    /// How much of a plugin's `refusal` is shown.
    REFUSAL_SHOWN_BYTES = 4 * KIB, Bytes, Heph, Cut, Either,
        [("hello.proto", "at most 4 KiB of it with control characters escaped")];

    // Any message. `decode_options` has those that a decoder checks.

    /// The most bytes of one message, or of one record of a file.
    MESSAGE_MAX_BYTES = 256 * MIB, Bytes, Both, Refused, Up,
        [("value.proto", "a message, or one record of a file: 256 MiB")];
    /// How many messages deep a message goes below the outermost one. An entry of a map is no level
    /// of its own.
    MESSAGE_MAX_DEPTH = 100, Count, Both, Refused, Up,
        [("value.proto", "100 deep below the outermost one")];
    /// The most references to objects in one message.
    MESSAGE_REFERENCES_MAX = 1 << 20, Count, Both, Refused, Up,
        [("value.proto", "references to objects in one message: 1,048,576")];
    /// The most bytes of a payload that is no message.
    RAW_MAX_BYTES = 4 * MIB, Bytes, Both, Refused, Up,
        [("value.proto", "the bytes themselves: 4 MiB")];
    /// The most bytes of a run's standard input in one `run.next_input`. heph splits more. It equals
    /// the limit of a raw payload. The input would be one if the reply had no other arms.
    STDIN_MAX_BYTES = 4 * MIB, Bytes, Plugin, Refused, Up,
        [("attached.proto", "at least one and at most 4 MiB")];
    /// The most entries of one page of a list.
    PAGE_MAX = 1024, Count, Heph, Refused, Up,
        [
            ("provider.proto", "depend on a query. A page has 1024 at most"),
            ("provider.proto", "heph sorts them. A page has 1024 at most"),
        ];
    /// The most events of one `hook.events`. heph splits a longer batch.
    EVENTS_MAX = 1024, Count, Plugin, Refused, Up,
        [("hook.proto", "1024 at most")];
    /// The most fields of one log event. More are not shown.
    LOG_FIELDS_MAX = 128, Count, Heph, Cut, Either,
        [("heph.proto", "At most 128: a sender with more sends the first 128")];

    // Specs, defs and runs.

    /// The most bytes in the name of an output group.
    GROUP_MAX_BYTES = 128, Bytes, Heph, Refused, Up,
        [("def.proto", "at most 128 bytes, without a zero byte"),
         ("def.proto", "at most 128 bytes, without `/`")];
    /// The most bytes in the name of an artifact.
    ARTIFACT_NAME_MAX_BYTES = 128, Bytes, Heph, Refused, Up,
        [("artifact.proto", "1 to 128 bytes, without `/`")];
    /// The most links that a link in an archive leads through, itself included.
    TAR_LINK_HOPS_MAX = 32, Count, Heph, Refused, Up,
        [("artifact.proto", "at most 32 links in")];
    /// The most pools a def reserves from.
    RESOURCE_POOLS_MAX = 16, Count, Heph, Refused, Up,
        [("value.proto", "a def's `resources`: 16 pools")];
    /// The most bytes in the name of a pool.
    RESOURCE_POOL_NAME_MAX_BYTES = 64, Bytes, Heph, Refused, Up,
        [("def.proto", "`[a-z][a-z0-9_]{0,63}`")];
    /// The most paths outside the sandbox that a run's outputs name.
    HOST_PATHS_MAX = 64, Count, Heph, Refused, Up,
        [("run.proto", "At most 64, absolute")];
    /// The most bytes of a run's `hashin`. A plugin may use one as an image's tag.
    HASHIN_MAX_BYTES = 64, Bytes, Plugin, Refused, Never,
        [("run.proto", "1 to 64 bytes of `[a-z0-9-]`")];
    /// The most bytes of a listed driver's name; heph asks `provider.get` about a longer one.
    LISTED_DRIVER_MAX_BYTES = 256, Bytes, Heph, Dropped, Up,
        [("provider.proto", "Absent, or longer than 256 bytes: not known")];
    /// The most bytes of one part of a cache object's key, between two `/`. A file's name may have as
    /// many, so a backend can store objects as files.
    CACHE_KEY_PART_MAX_BYTES = 255, Bytes, Plugin, Refused, Up,
        [("backend.proto", "A part is 1 to 255 ASCII letters")];
    /// The most bytes that a `${read://…}` stands for. Over it, heph refuses the target, not a
    /// message of a plugin.
    READ_VALUE_MAX_BYTES = 64 * KIB, Bytes, Heph, Refused, UpFreely, [];

    // What a provider says about a target beside its config.

    PARAMS_MAX = 8, Count, Heph, Refused, Up,
        [("spec.proto", "a name is there once, and there are at most 8 params")];
    PARAM_NAME_MAX_BYTES = 32, Bytes, Heph, Refused, Up,
        [("spec.proto", "The param's name, `[a-z][a-z0-9_]{0,31}`")];
    /// Of a param's default. A value in an address has the same limit.
    PARAM_VALUE_MAX_BYTES = 64 * KIB, Bytes, Heph, Refused, Up,
        [("spec.proto", "What it is without one, at most 64 KiB")];
    ATTACH_ENTRIES_MAX = 32, Count, Heph, Refused, Up,
        [("spec.proto", "At most 32 entries")];
    ATTACH_PATTERN_MAX_BYTES = 64 * KIB, Bytes, Heph, Refused, Up,
        [("spec.proto", "at most one group, the symbol, and at most 64 KiB long")];
    ENDPOINTS_MAX = 8, Count, Heph, Refused, Up,
        [("spec.proto", "a name is there once, and there are at most 8 endpoints")];
    ENDPOINT_NAME_MAX_BYTES = 32, Bytes, Heph, Refused, Up,
        [("spec.proto", "The endpoint's name, `[a-z][a-z0-9_]{0,31}`")];
    ENDPOINT_PROTOCOL_MAX_BYTES = 32, Bytes, Heph, Refused, Up,
        [("spec.proto", "What is spoken there, `[a-z0-9-]{1,32}`")];
    /// Of a target's doc, title included.
    DOC_MAX_BYTES = 16 * KIB, Bytes, Heph, Cut, Either,
        [("spec.proto", "a text over 16 KiB")];
    DOC_TITLE_MAX_CHARS = 120, Chars, Heph, Cut, Either,
        [("spec.proto", "a title over 120 characters")];

    // Hosts.

    /// Of the text in which a host says what it takes in `requires`.
    HOST_REQUIRES_SUMMARY_MAX_BYTES = 256, Bytes, Heph, Refused, Up,
        [("host.proto", "`API level 1 to 3`. At most 256 bytes")];

    // Credentials.

    STATE_FILE_MAX_BYTES = MIB, Bytes, Heph, Refused, Up,
        [("credential.proto", "A file holds at most 1 MiB")];
    /// Of a state file's path, relative to the source's directory.
    STATE_PATH_MAX_BYTES = KIB, Bytes, Heph, Refused, Up,
        [("credential.proto", "at most 1024 bytes in all")];
    STATE_PATH_PART_MAX_BYTES = 255, Bytes, Heph, Refused, Up,
        [("credential.proto", "parts of `[A-Za-z0-9._-]`, 1 to 255 of them each")];
    /// Of the name of a choice that the user makes.
    STATE_CHOICE_MAX_BYTES = 32, Bytes, Heph, Refused, Up,
        [("credential.proto", "What is chosen: `role`. `[a-z0-9]{1,32}`")];
    STATE_SCOPE_MAX_BYTES = 64, Bytes, Heph, Refused, Up,
        [("credential.proto", "`[a-z0-9]{1,64}` each")];
    /// Of what a presenter hands over to be written, and of a listener's answer.
    RENDERED_MAX_BYTES = MIB, Bytes, Heph, Refused, Up,
        [
            ("credential.proto", "What heph is to write. At most 1 MiB in all"),
            ("credential.proto", "SECRET. At most 1 MiB"),
        ];
    /// Of a request to a listener. Over it, heph refuses the tool that sent it, not the plugin.
    LISTENER_BODY_MAX_BYTES = 64 * KIB, Bytes, Heph, Refused, Up,
        [("credential.proto", "heph answers 413 to one over 64 KiB")];
    /// Of what a tool writes to a helper, and of what a driver asks one.
    HELPER_INPUT_MAX_BYTES = 64 * KIB, Bytes, Heph, Refused, Up,
        [
            ("credential.proto", "heph reads it: at most 64 KiB"),
            ("attached.proto", "At most 64 KiB of UTF-8"),
        ];
    /// Of the word that a driver adds to what it asks a credential.
    CREDENTIAL_OPERATION_MAX_BYTES = 256, Bytes, Heph, Refused, Up,
        [("attached.proto", "`get`, `store`. At most 256 bytes")];
    /// Of a presenter's answer to a tool or to a driver. heph refuses a longer one of the presenter's,
    /// so no driver gets it.
    CREDENTIAL_ANSWER_MAX_BYTES = MIB, Bytes, Heph, Refused, Up,
        [
            ("attached.proto", "The presenter's answer, byte for byte, at most 1 MiB"),
            ("credential.proto", "heph refuses an answer of over 1 MiB"),
        ];
    /// Of the credentials in a run's environment. Over it, heph refuses the target, not a message of
    /// a plugin.
    CREDENTIAL_ENV_MAX_BYTES = 32 * KIB, Bytes, Heph, Refused, UpFreely, [];

    // What is only shown.

    /// How much of the `remedy` of an opened cache is shown.
    REMEDY_SHOWN_BYTES = KIB, Bytes, Heph, Cut, Either,
        [("backend.proto", "at most 1 KiB of it with control characters escaped")];
    /// The most `frames` of an error. Of a longer list, the outer and the inner frames are kept, half
    /// of the limit each.
    ERROR_FRAMES_MAX = 64, Count, Both, Cut, Either,
        [("value.proto", "64 `frames` and 64 `causes`")];
    /// The same for `causes`.
    ERROR_CAUSES_MAX = 64, Count, Both, Cut, Either,
        [("value.proto", "64 `frames` and 64 `causes`")];
    /// Of an error's whole text.
    ERROR_TEXT_MAX_BYTES = 256 * KIB, Bytes, Both, Cut, Either,
        [
            ("value.proto", "256 KiB of text in all"),
            ("error.proto", "a path over 256 KiB"),
        ];
    /// The most addresses of a cycle.
    ERROR_CYCLE_MAX = 1024, Count, Both, Cut, Either,
        [
            ("value.proto", "1024 addresses of a cycle"),
            ("error.proto", "one with more than 1024 addresses"),
        ];
    /// Of a diagnostic's message, and of each address in a cycle's path.
    DIAGNOSTIC_MESSAGE_MAX_BYTES = 2 * KIB, Bytes, Both, Cut, Either,
        [
            ("error.proto", "2 KiB of `message`"),
            ("error.proto", "an address over 2 KiB"),
        ];
    DIAGNOSTIC_HINTS_MAX = 8, Count, Both, Cut, Either,
        [("error.proto", "8 hints of 256 bytes")];
    DIAGNOSTIC_HINT_MAX_BYTES = 256, Bytes, Both, Cut, Either,
        [("error.proto", "8 hints of 256 bytes")];
    DIAGNOSTIC_SNIPPET_LINES_MAX = 10, Count, Both, Cut, Either,
        [("error.proto", "10 lines of `snippet` with 200 characters each")];
    DIAGNOSTIC_SNIPPET_LINE_MAX_CHARS = 200, Chars, Both, Cut, Either,
        [("error.proto", "10 lines of `snippet` with 200 characters each")];
    /// Of a location's file. A location with a longer one is dropped whole.
    DIAGNOSTIC_FILE_MAX_BYTES = KIB, Bytes, Both, Dropped, Either,
        [("error.proto", "longer than 1024 bytes")];
}

/// How a message of the protocol is decoded: every limit that the decoder can hold, set here so that
/// a default of `buffa` never decides one.
///
/// The memory of repeated elements has no limit here. The default of `buffa` is 32 MiB, counted by
/// the size of the elements in memory. A def with 120,000 inputs needs more, although its message has
/// only 2 MB. No limit is right for the native link, where both sides share a process. A link to a
/// peer that is not trusted has to set one.
pub fn decode_options() -> buffa::DecodeOptions {
    buffa::DecodeOptions::new()
        .with_recursion_limit(MESSAGE_MAX_DEPTH as u32)
        .with_max_message_size(MESSAGE_MAX_BYTES)
        .with_element_memory_limit(usize::MAX)
}

#[cfg(test)]
mod tests;
