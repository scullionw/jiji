//! Headless benchmark clock. A hidden window has no display link.
//!
//! A deadline on a separate thread keeps the requested frequency
//! independent of the platform executor's delayed-task coalescing.
//! The UI asks for just one future tick at a time. If it misses a
//! deadline there is no backlog and no burst of catch-up frames.

use futures::channel::oneshot;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::timing;

type Request = (Instant, oneshot::Sender<()>);

pub(super) struct Clock {
    period: Duration,
    origin: Instant,
    thread: Option<mpsc::Sender<Request>>,
}

impl Clock {
    pub(super) fn configured() -> Option<Self> {
        let hz = std::env::var("JIJI_FRAME_HZ")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|hz| (24..=240).contains(hz))?;
        let thread = if std::env::var("JIJI_FRAME_CLOCK").as_deref() == Ok("timer") {
            // Keep the original executor timer for direct comparisons.
            timing("clock-timer", "-", hz);
            None
        } else {
            let (tx, rx) = mpsc::channel::<Request>();
            std::thread::Builder::new()
                .name("jiji-frame-clock".into())
                .spawn(move || {
                    while let Ok((deadline, reply)) = rx.recv() {
                        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                        if reply.send(()).is_err() {
                            break;
                        }
                    }
                })
                .expect("start the headless frame clock");
            timing("clock-periodic", "-", hz);
            Some(tx)
        };
        Some(Self {
            period: Duration::from_nanos(1_000_000_000 / hz as u64),
            origin: Instant::now(),
            thread,
        })
    }

    pub(super) async fn next(&self, tick: Instant, cx: &gpui::AsyncApp) {
        let due = if let Some(thread) = &self.thread {
            let due = next_tick(self.origin, Instant::now(), self.period);
            let (reply, ready) = oneshot::channel();
            thread.send((due, reply)).expect("request the next frame");
            ready.await.expect("frame clock exited during a run");
            due
        } else {
            let now = Instant::now();
            let due = next_tick(tick, now, self.period);
            cx.background_executor().timer(due - now).await;
            due
        };
        // Include queueing on the main thread, even if nothing needs drawing.
        timing("tick", "-", due.elapsed().as_micros() as usize);
    }
}

fn next_tick(origin: Instant, now: Instant, period: Duration) -> Instant {
    let into_period = (now - origin).as_nanos() % period.as_nanos();
    now + (period - Duration::from_nanos(into_period as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_frames_skip_deadlines_without_shifting_the_clock() {
        let start = Instant::now();
        let period = Duration::from_nanos(8_333_333);
        let due = |elapsed| next_tick(start, start + elapsed, period) - start;
        assert_eq!(due(Duration::ZERO), period);
        assert_eq!(due(Duration::from_millis(7)), period);
        assert_eq!(due(period), period * 2);
        assert_eq!(due(period * 2 + Duration::from_millis(5)), period * 3);
        assert_eq!(due(period * 12), period * 13);
    }
}
