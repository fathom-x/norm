//! Idle tracking for `owallet serve --idle-timeout` (fathom-x/norm#25).
//!
//! An unlocked serve can sign and spend, and nothing used to stop one: a
//! serve norm started outlived every norm window. With an idle timeout the
//! serve exits, which drops the decrypted database, once no request has
//! been seen for that long.
//!
//! "Seen" means started *or still in flight*. A response is counted until
//! its body has been sent or dropped, so a long-lived stream (an `/mcp`
//! SSE session, a streamed `/v1` completion) keeps the serve awake while it
//! is open, and the clock starts again when it closes. Every route counts,
//! `/health` included: the serve is local, and a client polling it is a
//! client using it.

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use tokio::time::Instant;

/// Shared activity clock for every router of one serve process.
#[derive(Clone, Debug)]
pub struct IdleTracker {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    last_activity: Mutex<Instant>,
    in_flight: AtomicUsize,
}

impl Default for IdleTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleTracker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                last_activity: Mutex::new(Instant::now()),
                in_flight: AtomicUsize::new(0),
            }),
        }
    }

    /// Wrap `router` so every request it serves counts as activity.
    pub fn layer(&self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(self.clone(), track))
    }

    /// Requests (or response bodies) still open.
    pub fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::SeqCst)
    }

    fn touch(&self) {
        if let Ok(mut last) = self.inner.last_activity.lock() {
            *last = Instant::now();
        }
    }

    fn last_activity(&self) -> Instant {
        self.inner
            .last_activity
            .lock()
            .map(|last| *last)
            .unwrap_or_else(|_| Instant::now())
    }

    fn begin(&self) -> ActiveGuard {
        self.inner.in_flight.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ActiveGuard {
            tracker: self.clone(),
        }
    }

    /// Resolves once nothing has been in flight for `timeout`. Never
    /// resolves while a request or a response stream is open.
    pub async fn idle_for(&self, timeout: Duration) {
        loop {
            if self.in_flight() > 0 {
                // A stream can stay open for hours; look again later.
                tokio::time::sleep(timeout.min(Duration::from_secs(5))).await;
                continue;
            }
            let deadline = self.last_activity() + timeout;
            if Instant::now() >= deadline {
                // Re-check: a request may have begun between the two reads.
                if self.in_flight() == 0 && Instant::now() >= self.last_activity() + timeout {
                    return;
                }
                continue;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

/// Counts one request until its response body is finished or dropped.
struct ActiveGuard {
    tracker: IdleTracker,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        // Touch before decrementing, so a waiter that sees zero in flight
        // also sees this request's end as the latest activity.
        self.tracker.touch();
        self.tracker.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn track(State(tracker): State<IdleTracker>, request: Request, next: Next) -> Response {
    let guard = tracker.begin();
    let response = next.run(request).await;
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(GuardedBody {
            inner: body,
            _guard: guard,
        }),
    )
}

/// A response body that holds its request's [`ActiveGuard`] until it is
/// dropped, i.e. until the body has been sent or the client went away.
struct GuardedBody {
    inner: Body,
    _guard: ActiveGuard,
}

impl http_body::Body for GuardedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Parse an `--idle-timeout` value: a whole number followed by `s`, `m`,
/// `h` or `d` (`90s`, `30m`, `2h`), or a bare number of seconds. `0` (with
/// or without a unit) means no timeout.
pub fn parse_idle_timeout(value: &str) -> Result<Option<Duration>, String> {
    let value = value.trim();
    let (digits, unit) = match value.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => value.split_at(i),
        None => (value, "s"),
    };
    let amount: u64 = digits.parse().map_err(|_| {
        format!("invalid idle timeout {value:?}: expected a number with s, m, h or d (e.g. 30m)")
    })?;
    let unit_secs = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" => 86_400,
        other => {
            return Err(format!(
                "invalid idle timeout unit {other:?} in {value:?}: use s, m, h or d (e.g. 30m)"
            ))
        }
    };
    let secs = amount
        .checked_mul(unit_secs)
        .ok_or_else(|| format!("idle timeout {value:?} is too long"))?;
    Ok((secs > 0).then(|| Duration::from_secs(secs)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn parses_units_and_bare_seconds() {
        assert_eq!(parse_idle_timeout("90s"), Ok(Some(Duration::from_secs(90))));
        assert_eq!(
            parse_idle_timeout("30m"),
            Ok(Some(Duration::from_secs(1800)))
        );
        assert_eq!(
            parse_idle_timeout("2h"),
            Ok(Some(Duration::from_secs(7200)))
        );
        assert_eq!(
            parse_idle_timeout("1d"),
            Ok(Some(Duration::from_secs(86_400)))
        );
        assert_eq!(parse_idle_timeout("45"), Ok(Some(Duration::from_secs(45))));
        assert_eq!(parse_idle_timeout("0"), Ok(None));
        assert_eq!(parse_idle_timeout("0m"), Ok(None));
        assert!(parse_idle_timeout("").is_err());
        assert!(parse_idle_timeout("m").is_err());
        assert!(parse_idle_timeout("30x").is_err());
        assert!(parse_idle_timeout("-5m").is_err());
        assert!(parse_idle_timeout("99999999999999999999d").is_err());
    }

    fn app(tracker: &IdleTracker) -> Router {
        tracker.layer(Router::new().route("/", get(|| async { "ok" })))
    }

    #[tokio::test(start_paused = true)]
    async fn fires_after_the_timeout_with_no_requests() {
        let tracker = IdleTracker::new();
        let started = Instant::now();
        tracker.idle_for(Duration::from_secs(60)).await;
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(61));
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_pushes_the_deadline_back() {
        let tracker = IdleTracker::new();
        let app = app(&tracker);
        let started = Instant::now();

        let waiter = tokio::spawn({
            let tracker = tracker.clone();
            async move { tracker.idle_for(Duration::from_secs(60)).await }
        });
        tokio::time::sleep(Duration::from_secs(50)).await;
        let response = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        response.into_body().collect().await.unwrap();

        waiter.await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(110));
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_response_body_keeps_it_awake() {
        let tracker = IdleTracker::new();
        let app = app(&tracker);
        let started = Instant::now();

        // A response whose body has not been read yet: like an SSE stream
        // the client is still holding open.
        let response = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(tracker.in_flight(), 1);

        let waiter = tokio::spawn({
            let tracker = tracker.clone();
            async move { tracker.idle_for(Duration::from_secs(60)).await }
        });
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(!waiter.is_finished(), "fired while a stream was open");

        drop(response);
        assert_eq!(tracker.in_flight(), 0);
        waiter.await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(660));
    }
}
