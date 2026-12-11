//! RDMnet (ANSI E1.33) device emulator with an sACN (ANSI E1.31) receiver.

pub mod acn;
pub mod broker;
pub mod device;
pub mod discovery;
pub mod llrp;
pub mod net;
pub mod node;
pub mod rdm;
pub mod sacn;
pub mod setup;
pub mod status;
pub mod web;

use std::sync::{Mutex, MutexGuard};

/// Lock a mutex, carrying on if another thread panicked while holding it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Timestamped log line (UTC).
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let s = t.as_secs() % 86_400;
        // Not println!, which panics if the output has been closed.
        let _ = std::io::Write::write_fmt(&mut std::io::stdout(), format_args!(
            "{:02}:{:02}:{:02}.{:03} {}\n",
            s / 3600, s / 60 % 60, s % 60, t.subsec_millis(),
            format_args!($($arg)*)
        ));
    }};
}
