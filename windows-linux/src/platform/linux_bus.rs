//! The connection to the accessibility bus, and how long to wait on it.
//!
//! Apps answer AT-SPI requests on their main thread, and neither D-Bus nor
//! zbus gives up on one that never does: one frozen app would hang every call
//! that asks all of them something. Three bounds, from impatient to generous:
//!
//! * [`GREETING`]: every app at once is asked its name. One that takes longer
//!   is left out of the wait, but its request stays open, so the answer shows
//!   by itself when it recovers.
//! * [`PATIENCE`]: an app a call is about gets this long to answer at all.
//! * [`SILENCE`]: once it has answered, only a stretch this long without a
//!   single reply ends a read. A slow app keeps answering, and is read whole.

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use atspi::proxy::accessible::AccessibleProxy;
use futures_lite::future::zip;

pub const GREETING: Duration = Duration::from_millis(300);
pub const PATIENCE: Duration = Duration::from_secs(5);
pub const SILENCE: Duration = Duration::from_secs(10);

/// The connection `block_on` closes when it gives up.
static CURRENT: Mutex<Option<zbus::Connection>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<zbus::Connection>> {
    CURRENT.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A plain connection to the accessibility bus. `AccessibilityConnection` from
/// the atspi crate asks every app for a peer address while it connects, and
/// waits forever for a frozen one.
pub struct Bus(zbus::Connection);

impl Bus {
    pub fn connect() -> zbus::Result<Self> {
        let address = futures_lite::future::block_on(async {
            let session = zbus::Connection::session().await?;
            atspi::proxy::bus::BusProxy::new(&session).await?.get_address().await
        })?;
        Self::at(&address)
    }

    pub fn at(address: &str) -> zbus::Result<Self> {
        let connection = futures_lite::future::block_on(zbus::connection::Builder::address(address)?.build())?;
        *current() = Some(connection.clone());
        Ok(Self(connection))
    }

    pub fn connection(&self) -> &zbus::Connection {
        &self.0
    }

    /// Whether `block_on` gave up on an app, which closed this connection.
    pub fn gave_up(&self) -> bool {
        current().is_none()
    }
}

/// Wakes the thread that waits for a reply.
struct Unpark {
    thread: std::thread::Thread,
    woken: AtomicBool,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Run `future` to its end, or give up after `limit`: in all, or with
/// `silence`, without any reply arriving.
fn drive<F: Future>(mut future: Pin<&mut F>, limit: Duration, silence: bool) -> Option<F::Output> {
    let unpark = Arc::new(Unpark { thread: std::thread::current(), woken: AtomicBool::new(false) });
    let waker = Waker::from(unpark.clone());
    let mut context = Context::from_waker(&waker);
    let mut since = Instant::now();
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        if silence {
            since = Instant::now();
        }
        loop {
            let left = limit.saturating_sub(since.elapsed());
            if left.is_zero() {
                return None;
            }
            if unpark.woken.swap(false, Ordering::Acquire) {
                break;
            }
            std::thread::park_timeout(left);
        }
    }
}

/// The future's output, or None when it takes longer than `limit`.
pub fn within<F: Future>(limit: Duration, future: F) -> Option<F::Output> {
    drive(pin!(future), limit, false)
}

/// Wait for replies from the bus. When none arrives for [`SILENCE`], the
/// connection is closed: that fails the requests still open, and every later
/// one at once, so whatever was reading the app ends instead of waiting again
/// for each element. `Bus::gave_up` then tells.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    if let Some(output) = drive(future.as_mut(), SILENCE, true) {
        return output;
    }
    let connection = current().take();
    futures_lite::future::block_on(zip(future, async {
        if let Some(connection) = connection {
            let _ = connection.close().await;
        }
    }))
    .0
}

/// A request for an app's name that stays open until the app answers.
pub struct Greeting {
    request: Pin<Box<dyn Future<Output = String> + Send>>,
    answer: Option<String>,
    asked: Instant,
    /// What to call the app meanwhile, when it never told its name.
    pub guess: Option<String>,
}

impl Greeting {
    pub fn new(connection: &zbus::Connection, bus: String, path: String) -> Self {
        let connection = connection.clone();
        Self::from_request(async move {
            let name = async {
                AccessibleProxy::builder(&connection)
                    .destination(bus)?
                    .path(path)?
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await?
                    .name()
                    .await
            };
            name.await.unwrap_or_default()
        })
    }

    fn from_request(request: impl Future<Output = String> + Send + 'static) -> Self {
        Self { request: Box::pin(request), answer: None, asked: Instant::now(), guess: None }
    }

    pub fn answer(&self) -> Option<&String> {
        self.answer.as_ref()
    }

    /// What is left of `limit`, counted from when the app was asked.
    pub fn left(&self, limit: Duration) -> Duration {
        limit.saturating_sub(self.asked.elapsed())
    }

}

impl Future for Greeting {
    type Output = String;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<String> {
        if self.answer.is_none()
            && let Poll::Ready(name) = self.request.as_mut().poll(context)
        {
            self.answer = Some(name);
        }
        self.answer.clone().map_or(Poll::Pending, Poll::Ready)
    }
}

/// Collect the answers that have arrived, and wait for the others until each
/// app has had `limit` since it was asked.
pub fn listen<'a>(greetings: impl Iterator<Item = &'a mut Greeting>, limit: Duration) {
    let mut greetings: Vec<_> = greetings.map(|greeting| (greeting.left(limit), greeting)).collect();
    let longest = greetings.iter().map(|(left, _)| *left).max().unwrap_or_default();
    within(longest, poll_fn(|context| {
        let mut waiting = false;
        for (left, greeting) in &mut greetings {
            waiting |= Pin::new(&mut **greeting).poll(context).is_pending() && !left.is_zero();
        }
        if waiting { Poll::Pending } else { Poll::Ready(()) }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::{pending, ready, yield_now};

    /// Answers after `delay`, from another thread, as a reply does.
    fn reply(delay: u64, name: &str) -> impl Future<Output = String> + Send + 'static {
        let (arrived, name) = (Arc::new(AtomicBool::new(false)), name.to_string());
        let mut started = false;
        poll_fn(move |context| {
            if arrived.load(Ordering::Acquire) {
                return Poll::Ready(name.clone());
            }
            if !std::mem::replace(&mut started, true) {
                let (arrived, waker) = (arrived.clone(), context.waker().clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(delay));
                    arrived.store(true, Ordering::Release);
                    waker.wake();
                });
            }
            Poll::Pending
        })
    }

    #[test]
    fn a_wait_ends_at_its_limit_even_while_replies_keep_coming() {
        assert_eq!(within(Duration::ZERO, ready(1)), Some(1), "what is there already costs no wait");
        assert_eq!(within(Duration::from_millis(20), pending::<()>()), None);
        let chatty = async { loop { yield_now().await } };
        assert_eq!(within::<_>(Duration::from_millis(20), async { let () = chatty.await; }), None);
    }

    #[test]
    fn a_slow_app_that_keeps_answering_is_waited_for() {
        // Three answers 60 ms apart: longer than the limit in all, never silent for it.
        let slow = async { [reply(60, "a").await, reply(60, "b").await, reply(60, "c").await].concat() };
        assert_eq!(drive(pin!(slow), Duration::from_millis(150), true).as_deref(), Some("abc"));
        assert_eq!(drive(pin!(pending::<()>()), Duration::from_millis(30), true), None);
    }

    #[test]
    fn a_silent_app_does_not_hold_up_the_others_and_its_late_answer_still_counts() {
        let mut greetings = [
            Greeting::from_request(reply(10, "editor")),
            Greeting::from_request(reply(150, "thawed")),
            Greeting::from_request(pending()),
        ];
        listen(greetings.iter_mut(), Duration::from_millis(60));
        assert_eq!(greetings.each_ref().map(|greeting| greeting.answer().map(String::as_str)), [Some("editor"), None, None]);
        std::thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        listen(greetings.iter_mut(), Duration::from_millis(60));
        assert!(start.elapsed() < Duration::from_millis(50), "an app known to be silent is not waited for again");
        assert_eq!(greetings.each_ref().map(|greeting| greeting.answer().map(String::as_str)), [Some("editor"), Some("thawed"), None]);
    }
}
