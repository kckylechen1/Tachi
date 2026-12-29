//! Bounded, blocking read-only checkouts for a file-backed store.
use crate::{KernelPolicy, MemoryError, MemoryStore};
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};

#[derive(Clone)]
pub struct ReadOnlyStorePool {
    inner: Arc<ReadOnlyPoolInner>,
}

struct ReadOnlyPoolInner {
    slots: Vec<Mutex<MemoryStore>>,
    generation: Mutex<u64>,
    release_cv: Condvar,
}

pub struct ReadOnlyStoreCheckout<'a> {
    inner: &'a ReadOnlyPoolInner,
    guard: Option<MutexGuard<'a, MemoryStore>>,
}

impl ReadOnlyStorePool {
    pub fn open(
        db_path: &str,
        size: usize,
        db_label: &str,
        policy: &KernelPolicy,
    ) -> Result<Self, MemoryError> {
        Self::open_slots(db_path, size, db_label, policy, None)
    }

    pub fn from_writer(
        writer: &MemoryStore,
        db_path: &str,
        size: usize,
    ) -> Result<Self, MemoryError> {
        Self::open_slots(
            db_path,
            size,
            writer.db_label(),
            writer.kernel_policy(),
            Some(writer),
        )
    }

    fn open_slots(
        db_path: &str,
        size: usize,
        db_label: &str,
        policy: &KernelPolicy,
        writer: Option<&MemoryStore>,
    ) -> Result<Self, MemoryError> {
        let size = size.clamp(1, 8);
        let mut readers = Vec::with_capacity(size);
        for _ in 0..size {
            let reader = MemoryStore::open_read_only_with_label(db_path, db_label)?
                .with_kernel_policy(policy.clone());
            if writer
                .or_else(|| readers.first())
                .is_some_and(|db| !db.shares_physical_database(&reader))
            {
                return Err(MemoryError::InvalidArg(
                    "read pool database identity mismatch".into(),
                ));
            }
            readers.push(reader);
        }
        Ok(Self {
            inner: Arc::new(ReadOnlyPoolInner {
                slots: readers.into_iter().map(Mutex::new).collect(),
                generation: Mutex::new(0),
                release_cv: Condvar::new(),
            }),
        })
    }

    /// Blocks when all readers are busy. Release the checkout before awaiting.
    pub fn checkout(&self) -> Result<ReadOnlyStoreCheckout<'_>, MemoryError> {
        let inner = &self.inner;
        // Hold the generation lock from the scan until wait_while atomically
        // releases it, so a slot release cannot be missed.
        let mut generation = inner.generation.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let mut poisoned = 0;
            for slot in &inner.slots {
                match slot.try_lock() {
                    Ok(guard) => {
                        return Ok(ReadOnlyStoreCheckout {
                            inner,
                            guard: Some(guard),
                        })
                    }
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Poisoned(_)) => {
                        poisoned += 1;
                        continue;
                    }
                }
            }
            if poisoned == inner.slots.len() {
                return Err(MemoryError::Internal("all read pool slots poisoned".into()));
            }
            let observed = *generation;
            generation = inner
                .release_cv
                .wait_while(generation, |g| *g == observed)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Deref for ReadOnlyStoreCheckout<'_> {
    type Target = MemoryStore;

    fn deref(&self) -> &Self::Target {
        self.guard.as_deref().expect("checkout is live until drop")
    }
}

impl Drop for ReadOnlyStoreCheckout<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut generation = self
            .inner
            .generation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        drop(generation);
        self.inner.release_cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_skips_poisoned_slots_until_none_remain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool.db");
        let path = path.to_str().unwrap();
        let writer = MemoryStore::open_with_label(path, "proj").unwrap();
        let pool = ReadOnlyStorePool::from_writer(&writer, path, 2).unwrap();
        let poison = || {
            let pool = pool.clone();
            assert!(std::thread::spawn(move || {
                let _reader = pool.checkout().unwrap();
                panic!("poison one reader");
            })
            .join()
            .is_err());
        };
        poison();
        assert!(pool.inner.slots[0].is_poisoned());
        pool.checkout().unwrap().probe_readable().unwrap();
        poison();
        assert!(
            matches!(pool.checkout(), Err(MemoryError::Internal(message)) if message == "all read pool slots poisoned")
        );
    }
}
