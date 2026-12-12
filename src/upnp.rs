//! Reads what librqbit's UPnP code logs, so that the app can say whether the router took the
//! port forward. librqbit reports this nowhere else.

use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Upnp {
    /// Nothing logged yet.
    #[default]
    Unknown,
    /// The search for a router got no answer.
    NoRouter,
    Forwarded,
    Failed(String),
}

static STATE: Mutex<Upnp> = Mutex::new(Upnp::Unknown);

pub fn state() -> Upnp {
    STATE.lock().unwrap().clone()
}

/// What one log line of librqbit_upnp means. None = no news.
pub fn read(message: &str, now: &Upnp) -> Option<Upnp> {
    if message.starts_with("successfully port forwarded") {
        Some(Upnp::Forwarded)
    } else if let Some(e) = message.strip_prefix("failed to forward port: ") {
        Some(Upnp::Failed(e.chars().take(160).collect()))
    } else if *now == Upnp::Unknown && (message.starts_with("discovered 0 endpoints") || message.starts_with("failed to run SSDP/UPNP discovery")) {
        Some(Upnp::NoRouter)
    } else {
        None
    }
}

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// Takes only the events of librqbit_upnp; everything else is switched off at the call site.
struct Log;

impl Subscriber for Log {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.is_event() && m.target().starts_with("librqbit_upnp") && *m.level() <= Level::DEBUG
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, e: &Event<'_>) {
        let mut text = Text(String::new());
        e.record(&mut text);
        let mut state = STATE.lock().unwrap();
        if let Some(new) = read(&text.0, &state) {
            *state = new;
        }
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

pub fn install() {
    let _ = tracing::subscriber::set_global_default(Log);
}
