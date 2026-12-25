use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tracing::{
    callsite::Identifier,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    Dispatch, Event, Level, Metadata, Subscriber,
};
use tracing_subscriber::{layer::Context, registry::LookupSpan, Layer};

const DEDUP_WINDOW: Duration = Duration::from_secs(60);
const SUMMARY_TARGET: &str = "smg::log_dedup";
const FULL_EMISSION_TARGETS: &[&str] = &[
    "smg::worker::worker",
    "smg::worker::monitor",
    "smg::worker::circuit_breaker",
];

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

pub struct DedupLayer<L> {
    inner: L,
    windows: Mutex<HashMap<Identifier, Window>>,
    window: Duration,
    clock: Clock,
}

impl<L> DedupLayer<L> {
    pub fn new(inner: L) -> Self {
        Self {
            inner,
            windows: Mutex::new(HashMap::new()),
            window: DEDUP_WINDOW,
            clock: Arc::new(Instant::now),
        }
    }

    #[cfg(test)]
    fn with_window_and_clock(
        inner: L,
        window: Duration,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner,
            windows: Mutex::new(HashMap::new()),
            window,
            clock: Arc::new(clock),
        }
    }
}

struct Window {
    started_at: Instant,
    suppressed: u64,
    first_message: String,
}

#[derive(Debug, Eq, PartialEq)]
enum Decision {
    Forward,
    Suppress,
    Summary {
        suppressed: u64,
        first_message: String,
    },
}

fn advance_window(
    windows: &mut HashMap<Identifier, Window>,
    callsite: Identifier,
    now: Instant,
    window: Duration,
    message: String,
) -> Decision {
    let Some(state) = windows.get_mut(&callsite) else {
        windows.insert(
            callsite,
            Window {
                started_at: now,
                suppressed: 0,
                first_message: message,
            },
        );
        return Decision::Forward;
    };

    if now.duration_since(state.started_at) < window {
        state.suppressed += 1;
        return Decision::Suppress;
    }

    let suppressed = state.suppressed;
    let first_message = std::mem::replace(&mut state.first_message, message);
    state.started_at = now;
    state.suppressed = 0;
    Decision::Summary {
        suppressed,
        first_message,
    }
}

struct MessageVisitor {
    message: String,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        }
    }
}

fn emit_summary(level: Level, count: u64, metadata: &Metadata<'_>, message: &str) {
    let target = metadata.target();
    let module = metadata.module_path().unwrap_or(target);

    macro_rules! summary {
        ($level:expr) => {
            tracing::event!(
                target: SUMMARY_TARGET,
                $level,
                repeated = count,
                original_target = target,
                original_module = module,
                first_message = message,
                "repeated N={} times in the last minute: {}",
                count,
                message
            )
        };
    }

    match level {
        Level::WARN => summary!(Level::WARN),
        Level::INFO => summary!(Level::INFO),
        Level::DEBUG => summary!(Level::DEBUG),
        Level::TRACE => summary!(Level::TRACE),
        Level::ERROR => unreachable!("ERROR events are never deduplicated"),
    }
}

impl<S, L> Layer<S> for DedupLayer<L>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    L: Layer<S>,
{
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        self.inner.on_register_dispatch(subscriber);
    }

    fn on_layer_enabled(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.inner.on_layer_enabled(event, ctx);
    }

    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> tracing::subscriber::Interest {
        self.inner.register_callsite(metadata)
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.enabled(metadata, ctx)
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        self.inner.max_level_hint()
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        self.inner.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, span: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        self.inner.on_record(span, values, ctx);
    }

    fn on_follows_from(&self, span: &Id, follows: &Id, ctx: Context<'_, S>) {
        self.inner.on_follows_from(span, follows, ctx);
    }

    fn event_enabled(&self, event: &Event<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.event_enabled(event, ctx)
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if *metadata.level() == Level::ERROR
            || metadata.target() == SUMMARY_TARGET
            || FULL_EMISSION_TARGETS.contains(&metadata.target())
        {
            self.inner.on_event(event, ctx);
            return;
        }

        let mut visitor = MessageVisitor {
            message: String::new(),
        };
        event.record(&mut visitor);
        let decision = {
            let mut windows = self
                .windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            advance_window(
                &mut windows,
                metadata.callsite(),
                (self.clock)(),
                self.window,
                visitor.message,
            )
        };

        match decision {
            Decision::Forward => self.inner.on_event(event, ctx),
            Decision::Suppress => {}
            Decision::Summary {
                suppressed,
                first_message,
            } => {
                emit_summary(*metadata.level(), suppressed, metadata, &first_message);
                self.inner.on_event(event, ctx);
            }
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.inner.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.inner.on_exit(id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        self.inner.on_close(id, ctx);
    }

    fn on_id_change(&self, old: &Id, new: &Id, ctx: Context<'_, S>) {
        self.inner.on_id_change(old, new, ctx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    };

    use tracing_subscriber::{layer::SubscriberExt, Registry};

    use super::*;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct RecordedEvent {
        level: Level,
        target: String,
        message: String,
    }

    #[derive(Clone, Default)]
    struct RecordingLayer {
        events: Arc<Mutex<Vec<RecordedEvent>>>,
    }

    impl RecordingLayer {
        fn events(&self) -> Vec<RecordedEvent> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl<S: Subscriber> Layer<S> for RecordingLayer {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut visitor = MessageVisitor {
                message: String::new(),
            };
            event.record(&mut visitor);
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(RecordedEvent {
                    level: *event.metadata().level(),
                    target: event.metadata().target().to_owned(),
                    message: visitor.message,
                });
        }
    }

    struct Fixture {
        subscriber: impl Subscriber + Send + Sync,
        recording: RecordingLayer,
        elapsed_seconds: Arc<AtomicU64>,
        start: Instant,
    }

    fn fixture() -> Fixture {
        let elapsed_seconds = Arc::new(AtomicU64::new(0));
        let clock_time = Arc::clone(&elapsed_seconds);
        let start = Instant::now();
        let recording = RecordingLayer::default();
        let layer = DedupLayer::with_window_and_clock(recording.clone(), DEDUP_WINDOW, move || {
            start + Duration::from_secs(clock_time.load(Ordering::SeqCst))
        });
        Fixture {
            subscriber: Registry::default().with(layer),
            recording,
            elapsed_seconds,
            start: Instant::now(),
        }
    }

    impl Fixture {
        fn at(&self, seconds: u64, emit: impl FnOnce()) {
            self.elapsed_seconds.store(seconds, Ordering::SeqCst);
            tracing::subscriber::with_default(&self.subscriber, emit);
        }
    }

    fn info_event() {
        tracing::info!(target: "smg::test", "deduplicated request");
    }

    fn second_info_event() {
        tracing::info!(target: "smg::test", "independent request");
    }

    fn error_event() {
        tracing::error!(target: "smg::test", "preserve errors");
    }

    fn health_event() {
        tracing::warn!(target: "smg::worker::monitor", "preserve health changes");
    }

    #[test]
    fn first_instance_passes_and_repeats_are_counted() {
        let fixture = fixture();
        fixture.at(0, info_event);
        fixture.at(1, info_event);
        fixture.at(59, info_event);
        assert_eq!(fixture.recording.events().len(), 1);

        fixture.at(60, info_event);
        let events = fixture.recording.events();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].target, SUMMARY_TARGET);
        assert_eq!(events[1].level, Level::INFO);
        assert!(events[1].message.contains("repeated N=2 times in the last minute"));
        assert!(events[1].message.contains("deduplicated request"));
        assert_eq!(events[2].message, "deduplicated request");
    }

    #[test]
    fn emits_one_summary_at_each_window_rollover() {
        let fixture = fixture();
        fixture.at(0, info_event);
        fixture.at(1, info_event);
        fixture.at(60, info_event);
        fixture.at(61, info_event);
        fixture.at(120, info_event);

        let events = fixture.recording.events();
        let summaries: Vec<_> = events
            .iter()
            .filter(|event| event.target == SUMMARY_TARGET)
            .collect();
        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].message.contains("repeated N=1"));
        assert!(summaries[1].message.contains("repeated N=1"));
    }

    #[test]
    fn errors_pass_without_being_counted() {
        let fixture = fixture();
        for second in [0, 1, 59, 60, 61] {
            fixture.at(second, error_event);
        }
        let events = fixture.recording.events();
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(|event| event.level == Level::ERROR));
        assert!(events.iter().all(|event| event.target == "smg::test"));
    }

    #[test]
    fn allowlisted_state_changes_pass_without_being_counted() {
        let fixture = fixture();
        for second in [0, 1, 59, 60, 61] {
            fixture.at(second, health_event);
        }
        let events = fixture.recording.events();
        assert_eq!(events.len(), 5);
        assert!(events
            .iter()
            .all(|event| event.target == "smg::worker::monitor"));
    }

    #[test]
    fn windows_are_independent_per_callsite() {
        let fixture = fixture();
        fixture.at(0, info_event);
        fixture.at(0, second_info_event);
        fixture.at(1, info_event);
        fixture.at(1, second_info_event);
        assert_eq!(fixture.recording.events().len(), 2);

        fixture.at(60, info_event);
        assert_eq!(fixture.recording.events().len(), 4);
        fixture.at(60, second_info_event);
        let events = fixture.recording.events();
        assert_eq!(events.len(), 6);
        assert!(events[2].message.contains("deduplicated request"));
        assert!(events[4].message.contains("independent request"));
    }

    #[test]
    fn summary_has_the_required_format() {
        let fixture = fixture();
        fixture.at(0, info_event);
        fixture.at(1, info_event);
        fixture.at(fixture.start.elapsed().as_secs() + 60, info_event);
        let events = fixture.recording.events();
        assert!(events[1]
            .message
            .starts_with("repeated N=1 times in the last minute: deduplicated request"));
    }
}
