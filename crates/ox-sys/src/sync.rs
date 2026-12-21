//! Synchronization helpers for recovering from poisoned `std::sync` locks.

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Acquires `mutex`, recovering the inner value if a previous holder panicked.
pub fn lock_unpoisoned<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Acquires a shared read guard on `lock`, recovering the inner value if a previous writer
/// panicked.
pub fn read_unpoisoned<T: ?Sized>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

/// Acquires an exclusive write guard on `lock`, recovering the inner value if a previous writer
/// panicked.
pub fn write_unpoisoned<T: ?Sized>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Mutex, RwLock};

    use super::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};

    #[test]
    fn lock_unpoisoned_acquires_normal_and_poisoned_mutex() {
        let mutex = Mutex::new(10_u32);
        *lock_unpoisoned(&mutex) = 20;
        assert_eq!(*lock_unpoisoned(&mutex), 20);

        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = mutex.lock().expect("acquire before poison");
            *guard = 30;
            panic!("poison mutex");
        }));
        assert!(result.is_err());
        assert!(mutex.is_poisoned());

        assert_eq!(*lock_unpoisoned(&mutex), 30);
    }

    #[test]
    fn read_and_write_unpoisoned_acquire_normal_and_poisoned_rw_lock() {
        let lock = RwLock::new(1_u32);
        assert_eq!(*read_unpoisoned(&lock), 1);
        *write_unpoisoned(&lock) = 2;
        assert_eq!(*read_unpoisoned(&lock), 2);

        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = lock.write().expect("acquire write before poison");
            *guard = 3;
            panic!("poison rw lock");
        }));
        assert!(result.is_err());
        assert!(lock.is_poisoned());

        assert_eq!(*read_unpoisoned(&lock), 3);
        *write_unpoisoned(&lock) = 4;
        assert_eq!(*read_unpoisoned(&lock), 4);
    }
}
