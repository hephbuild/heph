use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use std::sync::Arc;

use crate::tui::log_sink::{LogSink, MakeLogSink};
use crate::tui::session::SessionSlot;

// Three dependencies are capped, so that their real failures still show:
// - fuser logs a lot at info! and warn! when it mounts and unmounts: error!.
// - object_store logs an info! ("fetching token from metadata server") on every
//   cloud token fetch: warn!.
// - oci_client logs a warn! once per push for a registry problem that it has
//   already worked around (no manifest `Location` header, chunked push falling
//   back to monolithic). A user can do nothing about it: error!.
//
// Users raise any of them with `HEPH_LOG=fuser=debug`,
// `HEPH_LOG=object_store=info` or `HEPH_LOG=oci_client=warn`.
//
// `HEPH_LOG`, not `RUST_LOG`: a `RUST_LOG` set for another Rust tool in the same
// shell must not change what heph logs.
const LOG_ENV: &str = "HEPH_LOG";
const DEFAULT_FILTER: &str = "info,fuser=error,object_store=warn,oci_client=error";
const QUIET_FILTER: &str = "warn,fuser=error,oci_client=error";

/// Install the subscriber. `quiet` is `heph run --raw`, whose stderr carries only
/// failures: it changes the default to `warn`, and `HEPH_LOG` still overrides it.
/// The views need no quiet form of their own, because on a healthy run they print
/// only `info!`.
///
/// The returned sink records into `session` once a run opens it.
pub fn init(quiet: bool, session: Arc<SessionSlot>) -> LogSink {
    let sink = LogSink::new_direct_with(session);

    let default_filter = if quiet { QUIET_FILTER } else { DEFAULT_FILTER };
    let (filter, directives) = match EnvFilter::try_from_env(LOG_ENV) {
        Ok(filter) => (filter, std::env::var(LOG_ENV).unwrap_or_default()),
        Err(_) => (EnvFilter::new(default_filter), default_filter.to_string()),
    };
    // Plugins get the same filter, so they do not send heph the events that this
    // subscriber would drop.
    hplugin_runtime::logs::set_plugin_log_filter(&directives, filter.max_level_hint());

    // tracing_subscriber turns ANSI on whatever the writer is. This writer is
    // stderr, so use color only when stderr supports it. Otherwise a redirected
    // or piped stderr gets raw escape codes like `^[[32m INFO^[[0m`.
    let fmt_layer = fmt::layer()
        .with_target(false)
        .without_time()
        .with_ansi(sink.color_enabled())
        .with_writer(MakeLogSink::new(sink.clone()));

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .init();

    // Bridge `log` crate records into the tracing subscriber so dependencies
    // that emit via `log` are captured. Error means it was already initialized.
    drop(tracing_log::LogTracer::init());

    sink
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_FILTER, QUIET_FILTER};
    use std::sync::{Arc, Mutex};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    /// Records the level of each event that got past the filter.
    struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

    impl<S: Subscriber> Layer<S> for Levels {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            self.0.lock().expect("lock").push(*event.metadata().level());
        }
    }

    /// oci_client logs a warn! once per push for a workaround it already applied
    /// ("Registry is not respecting the OCI Distribution Specification … Working
    /// around this issue..."). The default and quiet filters drop these, and still
    /// show its errors.
    #[test]
    fn default_filters_drop_oci_client_workaround_warnings() {
        for filter in [DEFAULT_FILTER, QUIET_FILTER] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sub = tracing_subscriber::registry()
                .with(EnvFilter::new(filter))
                .with(Levels(seen.clone()));
            hcore::blocking::with_default(&tracing::Dispatch::new(sub), || {
                tracing::warn!(target: "oci_client::client", "working around");
                tracing::error!(target: "oci_client::client", "push failed");
            });
            assert_eq!(
                *seen.lock().expect("lock"),
                vec![tracing::Level::ERROR],
                "filter {filter:?}"
            );
        }
    }
}
