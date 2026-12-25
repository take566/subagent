pub mod error_handler;
pub mod logger;
pub mod retry;

pub use error_handler::ErrorHandler;
pub use logger::{LogLevel, Logger};
pub use retry::RetryManager;

/// `std::sync::Mutex` をロックする。パニックで poison されても状態は読み書きできるようにする。
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::lock;
    use std::sync::{Arc, Mutex};

    #[test]
    fn lock_ignores_poison() {
        let m = Arc::new(Mutex::new(1));
        let m2 = Arc::clone(&m);
        let r = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(r.is_err());
        assert!(m.is_poisoned());

        assert_eq!(*lock(&m), 1);
        *lock(&m) = 2;
        assert_eq!(*lock(&m), 2);
    }
}
