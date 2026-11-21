//! Stopping cleanly on SIGTERM, SIGINT and SIGHUP (systemd's stop, a
//! launcher's death signal, Ctrl+C, a closed terminal). Without this the
//! process dies at once: updates batched for saving are lost and the socket
//! file stays behind.
//!
//! The usual way for a program with threads: block the signals before any
//! thread starts (threads inherit the mask, so none of them is interrupted),
//! then wait for them on one thread with `sigwait`, which turns a signal into
//! an ordinary return value. No handler runs in signal context, so nothing
//! has to be async-signal-safe.

/// Blocks the stop signals in this thread and every thread started after it.
/// Call it before starting any thread; the returned [`StopSignals`] waits
/// for one of them.
pub fn block() -> StopSignals {
    let signals = stop_set();
    // SAFETY: changes only this thread's signal mask, from an initialised set.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signals.0, std::ptr::null_mut()) };
    signals
}

/// Lets a program started from a process that called [`block`] receive the
/// stop signals again. The blocked set is inherited through `fork` and
/// `exec`, so without this an application opened from the terminal UI would
/// ignore SIGTERM (its window manager's or its session's close).
pub fn unblocked_in_child(command: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    let StopSignals(set) = stop_set();
    // SAFETY: runs in the child between fork and exec, where only
    // async-signal-safe calls are allowed; pthread_sigmask is one, and `set`
    // was built before the fork.
    unsafe {
        command.pre_exec(move || {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            Ok(())
        })
    }
}
fn stop_set() -> StopSignals {
    // SAFETY: as in `block`.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        StopSignals(set)
    }
}

/// The blocked stop signals, waited for with [`StopSignals::wait`].
#[derive(Clone, Copy)]
pub struct StopSignals(libc::sigset_t);
// SAFETY: a sigset_t is plain data (a bit set) with no pointers.
unsafe impl Send for StopSignals {}
impl StopSignals {
    /// Waits until one of the signals arrives and returns its number.
    pub fn wait(&self) -> i32 {
        let mut signal = 0;
        // SAFETY: `self.0` is an initialised set; `signal` is writable.
        unsafe { libc::sigwait(&self.0, &mut signal) };
        signal
    }
    /// Runs `stop` on a thread of its own when a signal arrives.
    pub fn on_signal(self, stop: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .name("ams-signals".into())
            .spawn(move || {
                self.wait();
                stop();
            })
            .expect("start the signal thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blocked SIGTERM is collected by `wait` instead of ending the
    /// process. The test harness's other threads do not block it, so the
    /// signal is sent to this thread alone (`pthread_kill`) and waited for
    /// here: `sigwait` takes signals pending for its own thread.
    #[test]
    fn a_blocked_signal_is_waited_for_not_fatal() {
        let signals = block();
        // SAFETY: sends SIGTERM to this thread, which blocks it.
        unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTERM) };
        assert_eq!(signals.wait(), libc::SIGTERM);
    }

    /// A program started from a blocking process gets the signals back.
    #[test]
    fn children_receive_the_stop_signals_again() {
        let _signals = block();
        let blocked_in = |command: &mut std::process::Command| -> String {
            let out = command.output().unwrap();
            let status = String::from_utf8_lossy(&out.stdout).into_owned();
            status
                .lines()
                .find(|l| l.starts_with("SigBlk:"))
                .unwrap()
                .to_owned()
        };
        let mut plain = std::process::Command::new("cat");
        plain.arg("/proc/self/status");
        let mut fixed = std::process::Command::new("cat");
        fixed.arg("/proc/self/status");
        unblocked_in_child(&mut fixed);
        let mask = |line: String| {
            u64::from_str_radix(line.split_whitespace().nth(1).unwrap(), 16).unwrap()
        };
        let term = 1u64 << (libc::SIGTERM - 1);
        assert_ne!(mask(blocked_in(&mut plain)) & term, 0, "inherited block");
        assert_eq!(
            mask(blocked_in(&mut fixed)) & term,
            0,
            "unblocked in the child"
        );
    }
}
