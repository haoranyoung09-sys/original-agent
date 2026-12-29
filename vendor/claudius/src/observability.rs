//! Lightweight zero-dependency no-op telemetry counters for vendored SDK paths.

pub(crate) struct Counter;

impl Counter {
    pub(crate) const fn new(_name: &'static str) -> Self {
        Self
    }

    #[inline(always)]
    pub(crate) fn click(&self) {}

    #[inline(always)]
    #[allow(dead_code)]
    pub(crate) fn count(&self, _n: u64) {}
}

pub(crate) struct Moments;

impl Moments {
    pub(crate) const fn new(_name: &'static str) -> Self {
        Self
    }

    #[inline(always)]
    pub(crate) fn add(&self, _value: f64) {}
}

pub(crate) static CLIENT_REQUESTS: Counter = Counter::new("claudius.client.requests");
pub(crate) static CLIENT_REQUEST_ERRORS: Counter = Counter::new("claudius.client.request_errors");
pub(crate) static CLIENT_REQUEST_RETRIES: Counter = Counter::new("claudius.client.retries");
pub(crate) static CLIENT_REQUEST_DURATION: Moments =
    Moments::new("claudius.client.request_duration_seconds");
pub(crate) static CLIENT_RETRY_BACKOFF: Moments =
    Moments::new("claudius.client.retry_backoff_seconds");

pub(crate) static STREAM_EVENTS: Counter = Counter::new("claudius.stream.events");
pub(crate) static STREAM_ERRORS: Counter = Counter::new("claudius.stream.errors");
pub(crate) static STREAM_BYTES: Counter = Counter::new("claudius.stream.bytes");
pub(crate) static STREAM_TTFB: Moments = Moments::new("claudius.stream.ttfb_seconds");
pub(crate) static STREAM_DURATION: Moments = Moments::new("claudius.stream.duration_seconds");

pub(crate) static AGENT_TURN_DURATION: Moments =
    Moments::new("claudius.agent.turn_duration_seconds");
pub(crate) static AGENT_TURN_REQUESTS: Counter = Counter::new("claudius.agent.turn_requests");
pub(crate) static AGENT_TOOL_CALLS: Counter = Counter::new("claudius.agent.tool_calls");
pub(crate) static AGENT_TOOL_ERRORS: Counter = Counter::new("claudius.agent.tool_errors");
pub(crate) static AGENT_TOOL_DURATION: Moments =
    Moments::new("claudius.agent.tool_duration_seconds");
