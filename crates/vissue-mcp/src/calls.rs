//! Tool calls in flight, and the moment there are none.
//!
//! A call parses whole project files. The allocator keeps the pages the parse
//! frees, and the server keeps the catalog for the next call, so one burst
//! sets the size of the process until something gives both back. [`Calls`]
//! bounds how many calls work at the same time and says when the server has
//! been without one for a while.

use std::sync::Arc;
use std::time::Duration;

use rmcp::ErrorData as McpError;
use tokio::sync::{Semaphore, watch};

/// Calls that work on the tracker at the same time. The others wait.
const AT_ONCE: usize = 4;

/// The quiet window when `VISSUE_MCP_IDLE_DROP` names none.
const QUIET: Duration = Duration::from_secs(120);

/// How long the server is without a call before it gives its memory back:
/// `VISSUE_MCP_IDLE_DROP` in seconds, else [`QUIET`]. `None`, from `0`, keeps
/// the memory until the exit.
pub(crate) fn quiet_window() -> Option<Duration> {
    let window = std::env::var("VISSUE_MCP_IDLE_DROP")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .map_or(QUIET, Duration::from_secs);
    (!window.is_zero()).then_some(window)
}

/// The calls of one server.
#[derive(Debug, Clone)]
pub(crate) struct Calls {
    slots: Arc<Semaphore>,
    running: watch::Sender<usize>,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(AT_ONCE)),
            running: watch::Sender::new(0),
        }
    }
}

/// Counts a call as running until it is dropped, on a panic as well.
struct Running(watch::Sender<usize>);

impl Running {
    fn start(calls: &watch::Sender<usize>) -> Self {
        calls.send_modify(|running| *running += 1);
        Self(calls.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.send_modify(|running| *running -= 1);
    }
}

impl Calls {
    /// Run `f` on a blocking thread, once fewer than [`AT_ONCE`] others run.
    ///
    /// The slot goes with the thread, so a request the client gives up on
    /// holds it until its work ends.
    pub(crate) async fn run<T, F>(&self, f: F) -> Result<T, McpError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, McpError> + Send + 'static,
    {
        let slot = Arc::clone(&self.slots).acquire_owned().await;
        let running = Running::start(&self.running);
        blocking(move || {
            let _held = (slot, running);
            f()
        })
        .await
    }

    /// Call `release` each time the server has been without a call for
    /// `quiet`, once until the next call.
    pub(crate) async fn when_quiet(&self, quiet: Duration, release: impl Fn()) {
        let mut running = self.running.subscribe();
        loop {
            let idle = *running.borrow_and_update() == 0;
            if idle {
                if tokio::time::timeout(quiet, running.changed()).await.is_ok() {
                    continue;
                }
                release();
            }
            if running.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Run `f` on a blocking thread. For work that only waits: it takes no slot
/// from the calls that read, and the server counts as quiet meanwhile.
pub(crate) async fn blocking<T, F>(f: F) -> Result<T, McpError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, McpError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| McpError::internal_error(format!("blocking task failed: {e}"), None))?
}

/// Have glibc return the free end of a heap once it is longer than its
/// documented 128 KiB.
///
/// Without this call glibc raises that limit to twice the largest block it
/// has freed, up to 64 MiB, and the text of one large project is such a block.
/// The heap of a thread is never longer than 64 MiB, so it would keep all it
/// ever held: `malloc_trim` returns the end of the main heap and no other.
///
/// Call it before the process has a second thread.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[expect(unsafe_code, reason = "glibc offers no safe call for it")]
pub(crate) fn return_free_ends() {
    const KEPT: libc::c_int = 128 * 1024;
    // SAFETY: mallopt takes no pointer, and no other thread allocates yet.
    unsafe {
        libc::mallopt(libc::M_TRIM_THRESHOLD, KEPT);
    }
}

/// Return the free pages between the allocator's blocks to the system. glibc
/// keeps them for a later call.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[expect(unsafe_code, reason = "glibc offers no safe call for it")]
pub(crate) fn return_free_pages() {
    // SAFETY: malloc_trim takes no pointer and is safe from any thread.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Other allocators return free memory without being asked.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn return_free_ends() {}

/// Other allocators return free pages without being asked.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn return_free_pages() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// One release for each quiet spell, and none while a call runs, however
    /// long it takes.
    #[tokio::test(start_paused = true)]
    async fn memory_goes_once_the_last_call_is_a_window_old() {
        let calls = Calls::default();
        let released = Arc::new(AtomicUsize::new(0));
        tokio::spawn({
            let (calls, released) = (calls.clone(), Arc::clone(&released));
            async move {
                let count = || {
                    released.fetch_add(1, Ordering::SeqCst);
                };
                calls.when_quiet(QUIET, count).await;
            }
        });
        tokio::time::sleep(QUIET * 5).await;
        assert_eq!(released.load(Ordering::SeqCst), 1);

        let (finish, finished) = mpsc::channel::<()>();
        let call = tokio::spawn({
            let calls = calls.clone();
            async move {
                calls
                    .run(move || finished.recv().map_err(|_| unreachable!()))
                    .await
            }
        });
        let mut running = calls.running.subscribe();
        running.wait_for(|running| *running == 1).await.unwrap();
        tokio::time::advance(QUIET * 5).await;
        assert_eq!(released.load(Ordering::SeqCst), 1);

        finish.send(()).unwrap();
        call.await.unwrap().unwrap();
        tokio::time::sleep(QUIET / 2).await;
        assert_eq!(released.load(Ordering::SeqCst), 1);
        tokio::time::sleep(QUIET * 5).await;
        assert_eq!(released.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_burst_runs_a_few_calls_at_a_time() {
        let calls = Calls::default();
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut burst = tokio::task::JoinSet::new();
        for _ in 0..AT_ONCE * 4 {
            let (calls, now, most) = (calls.clone(), Arc::clone(&now), Arc::clone(&most));
            burst.spawn(async move {
                calls
                    .run(move || {
                        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(5));
                        now.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            });
        }
        while let Some(done) = burst.join_next().await {
            done.unwrap().unwrap();
        }
        assert!((1..=AT_ONCE).contains(&most.load(Ordering::SeqCst)));
        assert_eq!(*calls.running.borrow(), 0);
    }

    /// A call that panics answers with an error and gives its slot back.
    #[tokio::test]
    async fn a_panic_leaves_no_call_running() {
        let calls = Calls::default();
        for _ in 0..=AT_ONCE {
            let answer: Result<(), McpError> = calls.run(|| panic!("a bug in a tool")).await;
            assert!(answer.unwrap_err().message.contains("blocking task failed"));
        }
        assert_eq!(*calls.running.borrow(), 0);
    }
}
