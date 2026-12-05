// SPDX-License-Identifier: GPL-3.0-only
//! What a piece of code logged, for tests that pin a log line: its level,
//! its target and its fields.

use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt};

/// One logged event.
#[derive(Debug, Clone)]
pub(crate) struct Logged {
    pub level: tracing::Level,
    /// The module path, unless the line names a target of its own.
    pub target: String,
    pub message: String,
    /// Every other field as `name=value`, each followed by a space.
    pub fields: String,
}

impl Logged {
    /// The value of field `name`, as it was logged.
    pub fn field(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}=");
        self.fields
            .split(' ')
            .find_map(|pair| pair.strip_prefix(prefix.as_str()))
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    values: String,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.values
                .push_str(&format!("{}={:?} ", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.values
                .push_str(&format!("{}={} ", field.name(), value));
        }
    }
}

struct Capture(Arc<Mutex<Vec<Logged>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let logged = Logged {
            level: *event.metadata().level(),
            target: event.metadata().target().to_string(),
            message: fields.message,
            fields: fields.values,
        };
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(logged);
    }
}

/// Every event logged on this thread, at any level, while `run` runs.
pub(crate) fn logged(run: impl FnOnce()) -> Vec<Logged> {
    let events: Arc<Mutex<Vec<Logged>>> = Arc::default();
    let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&events)));
    let guard = tracing::subscriber::set_default(subscriber);
    // While a process has exactly one subscriber, tracing decides whether a
    // line it has not seen before is wanted by asking the thread that reaches
    // it first. Another test's thread, which has no subscriber, could so
    // decide for everybody that nobody wants the line. A second subscriber
    // makes tracing ask them all (see the same in `manager::dbus`'s tests).
    let second = tracing::Dispatch::new(tracing_subscriber::registry());
    run();
    drop(second);
    drop(guard);
    let seen = events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    seen
}
