//! Sends the plugin's log events to heph.
//!
//! The library has its own copy of `tracing`, which has no subscriber by default. Without the one set
//! here, every event is lost. heph's own subscriber shows the events, under their own targets.

use super::connection;
use crate::log_filter::{self, HOST_FILTER, HostFilter};
use anyhow::Context as _;
use pb::LogLevel;
use plugin_abi::link;
use plugin_abi::protocol::pb;
use std::fmt::Debug;
use std::sync::OnceLock;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_log::NormalizeEvent as _;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

/// An event is sent with at most this many fields.
const MOST_FIELDS: usize = 128;

/// A field in the form in which it is sent.
#[derive(Debug)]
struct Written {
    name: String,
    value: String,
    rendered: bool,
}

/// The fields of an event, or of a span.
#[derive(Default)]
struct Fields {
    /// The event is a bridged `log` record. Its `log.*` fields are left out: they say where it is
    /// from, and its target already says that.
    bridged: bool,
    /// The name of the span, if these are the fields of a span.
    span: Option<&'static str>,
    message: Option<String>,
    written: Vec<Written>,
}

impl Fields {
    fn of_span(span: &'static str) -> Self {
        Self {
            span: Some(span),
            ..Self::default()
        }
    }

    fn write(&mut self, field: &Field, value: String, rendered: bool) {
        let name = match self.span {
            // A span can record a field again. The new value replaces the old one.
            Some(span) => {
                let name = format!("{span}.{}", field.name());
                self.written.retain(|written| written.name != name);
                name
            }
            None if field.name() == "message" => {
                self.message = Some(value);
                return;
            }
            None if self.bridged && field.name().starts_with("log.") => return,
            None => field.name().to_owned(),
        };
        self.written.push(Written {
            name,
            value,
            rendered,
        });
    }
}

impl Visit for Fields {
    /// Also gets the values that are logged with `%`. They cannot be told apart from those logged with
    /// `?`.
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.write(field, format!("{value:?}"), true);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.write(field, value.to_owned(), false);
    }
}

/// Hands each event to `send`, with the fields of the spans around it.
struct Forward<Send> {
    filter: &'static HostFilter,
    send: Send,
}

impl<S, Send> Layer<S> for Forward<Send>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    Send: Fn(pb::LogRequestView<'_>) + 'static,
{
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        log_filter::interest(self.filter, meta)
    }

    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, S>) -> bool {
        log_filter::would_forward(self.filter, meta)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        log_filter::max_level_hint(self.filter)
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, cx: Context<'_, S>) {
        // Skip the spans that tokio puts around each task and thread of the plugin. They say nothing
        // about what the plugin does.
        if attrs.metadata().name().starts_with("runtime.") {
            return;
        }
        let mut fields = Fields::of_span(attrs.metadata().name());
        attrs.record(&mut fields);
        if let Some(span) = cx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, cx: Context<'_, S>) {
        if let Some(span) = cx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, cx: Context<'_, S>) {
        // An event from the `log` crate has the target `log`, and its real target in a field.
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let mut own = Fields {
            bridged: normalized.is_some(),
            ..Fields::default()
        };
        event.record(&mut own);
        let mut fields = own.written;
        // From the innermost span to the outermost.
        for span in cx.event_scope(event).into_iter().flatten() {
            if let Some(of_span) = span.extensions().get::<Fields>() {
                fields.extend(of_span.written.iter().map(|field| Written {
                    name: field.name.clone(),
                    value: field.value.clone(),
                    rendered: field.rendered,
                }));
            }
        }
        let fields = fields.iter().take(MOST_FIELDS);
        let fields = fields.map(|field| pb::LogFieldView {
            name: Some(&field.name),
            value: Some(&field.value),
            rendered: field.rendered.then_some(true),
            ..Default::default()
        });
        (self.send)(pb::LogRequestView {
            level: Some(level(*meta.level()).into()),
            target: Some(meta.target()),
            message: own.message.as_deref(),
            fields: fields.collect::<Vec<_>>().into(),
            ..Default::default()
        });
    }
}

fn level(level: Level) -> LogLevel {
    match level {
        Level::ERROR => LogLevel::Error,
        Level::WARN => LogLevel::Warn,
        Level::INFO => LogLevel::Info,
        Level::DEBUG => LogLevel::Debug,
        Level::TRACE => LogLevel::Trace,
    }
}

/// Sends `event` to heph. Without an open connection the event is lost.
fn send(event: pb::LogRequestView<'_>) {
    let Some(connection) = connection::current() else {
        return;
    };
    let (level, target) = (event.level, event.target);
    if let Err(why) = connection.heph.log(event) {
        // For example, the event is too long for the interface.
        let message = format!("a log line of the plugin did not reach heph: {why:#}");
        let _told = connection.heph.log(pb::LogRequestView {
            level,
            target,
            message: Some(&message),
            ..Default::default()
        });
    }
}

/// Starts to send the library's events to heph. Every connection may call this. Only the first call
/// sets the subscriber.
pub(super) fn install() {
    if link::one_copy() {
        // heph and the plugin share one `tracing`, so heph's subscriber gets the events directly.
        return;
    }
    static MISSING: OnceLock<Option<String>> = OnceLock::new();
    let missing = MISSING.get_or_init(|| {
        let forward = Forward {
            filter: &HOST_FILTER,
            send,
        };
        let subscriber = tracing_subscriber::registry().with(forward);
        subscriber.try_init().err().map(|why| why.to_string())
    });
    if let Some(why) = missing {
        let message = format!("the plugin's log lines do not reach heph: {why}");
        send(pb::LogRequestView {
            level: Some(LogLevel::Warn.into()),
            target: Some(module_path!()),
            message: Some(&message),
            ..Default::default()
        });
    }
}

/// Sets which events are sent to heph.
pub(super) fn set_filter(filter: &pb::LogFilter) -> anyhow::Result<()> {
    if link::one_copy() {
        return targets(filter).map(drop);
    }
    replace(&HOST_FILTER, filter)
}

/// Puts `filter` into `slot`. If `filter` is refused, `slot` keeps the filter that it has.
fn replace(slot: &HostFilter, filter: &pb::LogFilter) -> anyhow::Result<()> {
    log_filter::set_filter(slot, targets(filter)?);
    Ok(())
}

fn targets(filter: &pb::LogFilter) -> anyhow::Result<Targets> {
    let directives = filter.directives.iter().map(|directive| {
        // Refuse a missing prefix. Read as "every target", it could drop events that heph shows.
        let prefix = directive.target_prefix.as_deref();
        let prefix = prefix.context("LogFilter.Directive.target_prefix")?;
        anyhow::Ok((prefix, level_filter(directive.level)))
    });
    let directives = directives.collect::<anyhow::Result<Vec<_>>>()?;
    let default = level_filter(filter.default_level);
    Ok(log_filter::merged(default, directives))
}

/// A level that this build does not know admits everything, because heph filters the events again.
fn level_filter(level: Option<buffa::EnumValue<LogLevel>>) -> LevelFilter {
    match level.and_then(|level| level.as_known()) {
        Some(LogLevel::Off) => LevelFilter::OFF,
        Some(LogLevel::Error) => LevelFilter::ERROR,
        Some(LogLevel::Warn) => LevelFilter::WARN,
        Some(LogLevel::Info) => LevelFilter::INFO,
        Some(LogLevel::Debug) => LevelFilter::DEBUG,
        Some(LogLevel::Trace | LogLevel::Unspecified) | None => LevelFilter::TRACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_filter::tests::own_slot;
    use std::sync::{Arc, Mutex};

    type Line = (
        Option<LogLevel>,
        String,
        String,
        Vec<(String, String, bool)>,
    );

    /// The events that are sent while `f` runs, without a filter.
    fn sent(f: impl FnOnce()) -> Vec<Line> {
        sent_through(own_slot(), f)
    }

    fn sent_through(filter: &'static HostFilter, f: impl FnOnce()) -> Vec<Line> {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        let forward = Forward {
            filter,
            send: move |event: pb::LogRequestView<'_>| {
                let fields = event.fields.iter().map(|field| {
                    let text = |text: Option<&str>| text.unwrap_or_default().to_owned();
                    let rendered = field.rendered.unwrap_or_default();
                    (text(field.name), text(field.value), rendered)
                });
                let line = (
                    event.level.and_then(|level| level.as_known()),
                    event.target.unwrap_or_default().to_owned(),
                    event.message.unwrap_or_default().to_owned(),
                    fields.collect(),
                );
                seen.lock().expect("lock").push(line);
            },
        };
        let subscriber = tracing_subscriber::registry().with(forward);
        hcore::blocking::with_default(&tracing::Dispatch::new(subscriber), f);
        std::mem::take(&mut *lines.lock().expect("lock"))
    }

    fn field(name: &str, value: &str, rendered: bool) -> (String, String, bool) {
        (name.to_owned(), value.to_owned(), rendered)
    }

    /// A string value is sent unescaped. Otherwise heph could not find a secret that has a line break
    /// in it.
    #[test]
    fn an_event_goes_with_its_fields_and_those_of_its_spans() {
        let lines = sent(|| {
            let outer = tracing::info_span!("build", target = "//a:b", tries = 1);
            let _outer = outer.enter();
            let inner = tracing::info_span!("fetch", url = tracing::field::Empty);
            let _inner = inner.enter();
            inner.record("url", "first");
            inner.record("url", "x\ny");
            tracing::debug!(target: "net::client", key = "a\nb", n = 3, at = %"here", "pulling");
            tracing::warn!(target: "plug", only = true);
        });
        let spans = [
            field("fetch.url", "x\ny", false),
            field("build.target", "//a:b", false),
            field("build.tries", "1", true),
        ];
        let with_spans = |own: &[(String, String, bool)]| [own, &spans].concat();
        assert_eq!(
            lines,
            [
                (
                    Some(LogLevel::Debug),
                    "net::client".to_owned(),
                    "pulling".to_owned(),
                    with_spans(&[
                        field("key", "a\nb", false),
                        field("n", "3", true),
                        field("at", "here", true),
                    ]),
                ),
                (
                    Some(LogLevel::Warn),
                    "plug".to_owned(),
                    String::new(),
                    with_spans(&[field("only", "true", true)]),
                ),
            ]
        );
    }

    /// An event that a dependency logs through `log` has its own target, and no field that repeats it.
    #[test]
    fn a_record_of_log_keeps_its_target() {
        let lines = sent(|| {
            let record = log::Record::builder()
                .level(log::Level::Debug)
                .target("reqwest::connect")
                .args(format_args!("starting new connection"))
                .build();
            tracing_log::format_trace(&record).expect("bridge");
        });
        let (target, message) = ("reqwest::connect", "starting new connection");
        let line = (
            Some(LogLevel::Debug),
            target.to_owned(),
            message.to_owned(),
            vec![],
        );
        assert_eq!(lines, [line]);
    }

    type Directive<'a> = (Option<&'a str>, Option<buffa::EnumValue<LogLevel>>);

    /// A filter as this heph, or a later one, may send it.
    fn filter(
        default: Option<buffa::EnumValue<LogLevel>>,
        directives: &[Directive<'_>],
    ) -> pb::LogFilter {
        let directives = directives.iter();
        let directives = directives.map(|(prefix, level)| pb::log_filter::Directive {
            target_prefix: prefix.map(str::to_owned),
            level: *level,
            ..Default::default()
        });
        pb::LogFilter {
            default_level: default,
            directives: directives.collect(),
            ..Default::default()
        }
    }

    /// The targets of the events that are sent while `f` runs, if heph's filter is `filter`.
    fn passed(filter: &pb::LogFilter, f: impl FnOnce()) -> Vec<String> {
        let slot = own_slot();
        log_filter::set_filter(slot, targets(filter).expect("a filter"));
        let lines = sent_through(slot, f).into_iter();
        lines.map(|(_, target, _, _)| target).collect()
    }

    /// The order in which heph sends the directives does not matter.
    #[test]
    fn the_longest_target_prefix_wins() {
        let (long, short) = (
            (Some("net_client"), Some(LogLevel::Debug.into())),
            (Some("net"), Some(LogLevel::Warn.into())),
        );
        for directives in [[long, short], [short, long]] {
            let filter = filter(Some(LogLevel::Off.into()), &directives);
            let targets = passed(&filter, || {
                tracing::debug!(target: "net_client::client", "goes: net_client=debug");
                tracing::trace!(target: "net_client::client", "stays: net_client=debug");
                tracing::info!(target: "net_spec::image", "stays: net=warn");
                tracing::warn!(target: "net_spec::image", "goes: net=warn");
                tracing::error!(target: "reqwest", "stays: off by default");
            });
            assert_eq!(targets, ["net_client::client", "net_spec::image"]);
        }
    }

    #[test]
    fn a_prefix_that_is_there_twice_has_its_more_verbose_level() {
        let (more, less) = (
            (Some("x"), Some(LogLevel::Debug.into())),
            (Some("x"), Some(LogLevel::Off.into())),
        );
        for directives in [[more, less], [less, more]] {
            let filter = filter(Some(LogLevel::Off.into()), &directives);
            let targets = passed(&filter, || {
                tracing::debug!(target: "x::y", "goes");
                tracing::trace!(target: "x::y", "stays");
            });
            assert_eq!(targets, ["x::y"]);
        }
    }

    /// The level comes from a later heph, or is missing. An event that is not sent is lost, and heph
    /// filters the events again. So the event is sent.
    #[test]
    fn a_level_that_nobody_knows_here_forwards() {
        let off = Some(LogLevel::Off.into());
        let unknown = Some(buffa::EnumValue::from(99));
        assert_eq!(unknown.and_then(|level| level.as_known()), None);
        for level in [unknown, Some(LogLevel::Unspecified.into()), None] {
            let of_one = filter(off, &[(Some("later"), level)]);
            let everywhere = filter(level, &[(Some("quiet"), off)]);
            let log = || {
                tracing::trace!(target: "later::x", "goes");
                tracing::error!(target: "quiet::x", "stays");
            };
            assert_eq!(passed(&of_one, log), ["later::x"], "{level:?}");
            assert_eq!(passed(&everywhere, log), ["later::x"], "{level:?}");
        }
    }

    /// Read as "every target", such a directive could drop events that heph shows.
    #[test]
    fn a_directive_without_a_prefix_is_refused() {
        let filter = filter(None, &[(None, Some(LogLevel::Off.into()))]);
        let why = targets(&filter).expect_err("refused");
        assert!(format!("{why:#}").contains("target_prefix"), "{why:#}");
    }

    #[test]
    fn a_filter_that_is_refused_leaves_the_one_before() {
        let slot = own_slot();
        let warn = filter(Some(LogLevel::Warn.into()), &[]);
        replace(slot, &warn).expect("a filter");
        let refused = filter(None, &[(None, Some(LogLevel::Off.into()))]);
        replace(slot, &refused).expect_err("refused");
        let lines = sent_through(slot, || {
            tracing::warn!(target: "goes", "the first filter shows it");
            tracing::info!(target: "stays", "it does not show this one");
        });
        let targets: Vec<_> = lines.iter().map(|(_, target, ..)| target).collect();
        assert_eq!(targets, ["goes"]);
    }

    /// `tracing` asks once for each log statement whether its events are wanted, and keeps the answer.
    /// Without a refresh, a new filter would have no effect on a statement that has already run.
    #[test]
    fn a_filter_that_comes_late_holds_for_lines_that_were_sent_before() {
        // Both filters use one subscriber, because a new subscriber already makes `tracing` ask again.
        let slot = own_slot();
        let log = |message: &'static str| tracing::debug!(target: "late_filter", "{message}");
        let lines = sent_through(slot, || {
            log("before");
            let info = filter(Some(LogLevel::Info.into()), &[]);
            log_filter::set_filter(slot, targets(&info).expect("a filter"));
            log("after it");
            let debug = filter(Some(LogLevel::Debug.into()), &[]);
            log_filter::set_filter(slot, targets(&debug).expect("a filter"));
            log("after another");
        });
        let messages = lines.iter().map(|(_, _, message, _)| message.as_str());
        let messages: Vec<_> = messages.collect();
        assert_eq!(messages, ["before", "after another"]);
    }

    /// The filter sees the own target of an event that a dependency logs through `log`, not the target
    /// `log`.
    #[test]
    fn a_record_of_log_is_filtered_by_its_own_target() {
        use tracing_log::log::Log as _;
        let filter = filter(
            Some(LogLevel::Info.into()),
            &[
                (Some("reqwest"), Some(LogLevel::Debug.into())),
                (Some("log"), Some(LogLevel::Trace.into())),
            ],
        );
        let record = |target: &str| {
            let record = log::Record::builder()
                .level(log::Level::Debug)
                .target(target)
                .args(format_args!("connecting"))
                .build();
            tracing_log::LogTracer::new().log(&record);
        };
        let targets = passed(&filter, || {
            record("reqwest::connect");
            record("hyper::client");
        });
        assert_eq!(targets, ["reqwest::connect"]);
    }

    #[test]
    fn a_long_event_loses_the_fields_of_its_outermost_spans() {
        let lines = sent(|| {
            let spans: Vec<_> = (0..100)
                .map(|depth| tracing::info_span!("s", depth, x = 1).entered())
                .collect();
            tracing::info!("deep");
            // Leave the innermost span first.
            spans.into_iter().rev().for_each(drop);
        });
        let (_, _, _, fields) = lines.first().expect("a line");
        assert_eq!(fields.len(), MOST_FIELDS);
        assert_eq!(fields.first(), Some(&field("s.depth", "99", true)));
    }
}
