use super::file_lock;
use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

pub(crate) struct LockGuard(File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = file_lock::unlock(&self.0);
    }
}

/// Try immediately, then every 25 ms while busy. Only contention can return `Ok(None)`.
pub(crate) fn acquire(file: File) -> io::Result<Option<LockGuard>> {
    let started = Instant::now();
    loop {
        if file_lock::try_lock_once_nonblocking(&file)? {
            return Ok(Some(LockGuard(file)));
        }
        if started.elapsed() >= Duration::from_secs(5) {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropping_guard_unlocks_even_while_descriptor_clone_is_open() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("ta-lock-wait-{}", std::process::id()));
        let file = File::create_new(&path)?;
        let other = File::open(&path)?;
        std::fs::remove_file(path)?;
        let _clone = file.try_clone()?;

        let guard = acquire(file)?.expect("fresh file must be unlocked");
        assert!(!file_lock::try_lock_once_nonblocking(&other)?);
        drop(guard);
        assert!(file_lock::try_lock_once_nonblocking(&other)?);
        Ok(())
    }
}
