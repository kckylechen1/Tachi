//! Process-wide test serialisation for env-var and PATH fixtures.
//!
//! # Shared API (prefer this over per-crate `std::sync::Mutex` copies)
//!
//! Async tests that mutate process-wide env/`PATH` should call
//! [`GlobalTestLock::lock_async`] and hold the returned guard across `.await`.
//! That path uses `tokio::sync::Mutex`, so it does **not** need the clippy
//! `await_holding_lock` allow.
//!
//! Sync `#[test]` functions may keep using [`GlobalTestLock::lock`] (a
//! reentrant `std::sync::Mutex`). Do not call `.lock()` from `#[tokio::test]`
//! when migrating: switch those call sites to `.lock_async().await` and drop
//! the allow.
//!
//! `tachi-server` and `tachi-vault-tests` historically reimplemented the sync
//! lock. New call sites should import this module (`feature = "test-support"`)
//! instead of adding another `OnceLock<Mutex<()>>`.

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, OnceLock};
use tokio::sync::Mutex as AsyncMutex;

thread_local! {
    static LOCK_DEPTH: Cell<usize> = const { Cell::new(0) };
    static ASYNC_LOCK_DEPTH: Cell<usize> = const { Cell::new(0) };
}

fn sync_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn async_mutex() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

/// RAII guard for the process-wide sync test lock. Nested acquires on the same
/// thread increment a depth counter and do not re-lock the mutex.
pub struct TestLockGuard {
    /// `Some` only for the outermost acquire on this thread.
    /// Held solely for RAII unlock on drop (never read).
    #[allow(dead_code)]
    owned: Option<MutexGuard<'static, ()>>,
}

impl Drop for TestLockGuard {
    fn drop(&mut self) {
        LOCK_DEPTH.with(|depth| {
            let d = depth.get();
            debug_assert!(d > 0, "TestLockGuard drop with depth 0");
            depth.set(d.saturating_sub(1));
        });
        // `owned` drops here when this is the outermost guard.
    }
}

/// RAII guard for the shared async test lock (`tokio::sync::Mutex`).
///
/// Holding this across `.await` is intentional and clippy-clean.
pub struct AsyncTestLockGuard {
    /// `Some` only for the outermost acquire on this thread.
    #[allow(dead_code)]
    owned: Option<tokio::sync::MutexGuard<'static, ()>>,
}

impl Drop for AsyncTestLockGuard {
    fn drop(&mut self) {
        ASYNC_LOCK_DEPTH.with(|depth| {
            let d = depth.get();
            debug_assert!(d > 0, "AsyncTestLockGuard drop with depth 0");
            depth.set(d.saturating_sub(1));
        });
    }
}

/// Handle returned by [`global_test_lock`].
pub struct GlobalTestLock;

impl GlobalTestLock {
    /// Sync acquire (reentrant on the same thread).
    ///
    /// Prefer [`Self::lock_async`] in `#[tokio::test]` so the critical section
    /// does not need that clippy allow.
    pub fn lock(&self) -> TestLockGuard {
        LOCK_DEPTH.with(|depth| {
            if depth.get() == 0 {
                let guard = sync_mutex().lock().unwrap_or_else(|e| e.into_inner());
                depth.set(1);
                TestLockGuard { owned: Some(guard) }
            } else {
                depth.set(depth.get() + 1);
                TestLockGuard { owned: None }
            }
        })
    }

    /// Async acquire — shared test-serialisation path for `#[tokio::test]`.
    ///
    /// Holding the guard across `.await` does not trip
    /// `clippy::await_holding_lock`.
    pub async fn lock_async(&self) -> AsyncTestLockGuard {
        let outer = ASYNC_LOCK_DEPTH.with(|depth| depth.get() == 0);
        if outer {
            let guard = async_mutex().lock().await;
            ASYNC_LOCK_DEPTH.with(|depth| depth.set(1));
            AsyncTestLockGuard { owned: Some(guard) }
        } else {
            ASYNC_LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
            AsyncTestLockGuard { owned: None }
        }
    }
}

/// Process-wide lock for tests that mutate shared env vars (`TACHI_RERANK_*`,
/// `HOME`, provider keys, `PATH`, etc.).
///
/// Usage (async — preferred for new / migrated tests):
/// ```ignore
/// let _guard = tachi_llm::test_support::global_test_lock().lock_async().await;
/// ```
///
/// Usage (legacy sync / unmigrated async):
/// ```ignore
/// let _guard = crate::test_support::global_test_lock().lock();
/// ```
pub fn global_test_lock() -> GlobalTestLock {
    GlobalTestLock
}

#[cfg(test)]
mod api_contract_tests {
    use super::*;

    #[tokio::test]
    async fn lock_async_can_await_while_holding_without_sync_mutex() {
        let _guard = global_test_lock().lock_async().await;
        tokio::task::yield_now().await;
        assert!(ASYNC_LOCK_DEPTH.with(|d| d.get()) >= 1);
    }

    #[tokio::test]
    async fn lock_async_is_reentrant_on_the_same_task() {
        let _outer = global_test_lock().lock_async().await;
        let _inner = global_test_lock().lock_async().await;
        tokio::task::yield_now().await;
        assert_eq!(ASYNC_LOCK_DEPTH.with(|d| d.get()), 2);
    }

    #[test]
    fn sync_lock_still_reenters() {
        let _outer = global_test_lock().lock();
        let _inner = global_test_lock().lock();
        assert_eq!(LOCK_DEPTH.with(|d| d.get()), 2);
    }
}
