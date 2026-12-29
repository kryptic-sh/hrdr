//! The signals that ask hrdr to stop, and ending the process the way one of
//! them would have.

use std::io;
use std::time::Duration;

/// How long `restore` gets: a terminal that has stopped reading must not keep
/// the process.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(2);

/// A request to stop from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutdown {
    /// SIGINT; Ctrl+C on Windows.
    Interrupt,
    /// SIGTERM; never sent on Windows.
    Terminate,
    /// SIGHUP; the console closing on Windows.
    Hangup,
}

impl Shutdown {
    /// What a person calls it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Interrupt if cfg!(unix) => "SIGINT",
            Self::Interrupt => "Ctrl+C",
            Self::Terminate => "SIGTERM",
            Self::Hangup if cfg!(unix) => "SIGHUP",
            Self::Hangup => "console close",
        }
    }

    #[cfg(unix)]
    fn number(self) -> libc::c_int {
        match self {
            Self::Interrupt => libc::SIGINT,
            Self::Terminate => libc::SIGTERM,
            Self::Hangup => libc::SIGHUP,
        }
    }

    /// Whether this process was started with the signal ignored, as a shell
    /// does to SIGINT behind `&` and `nohup` to SIGHUP. Read before a listener
    /// replaces the disposition.
    fn is_ignored(self) -> bool {
        #[cfg(unix)]
        {
            // SAFETY: an all-zero `sigaction` is a valid value of the struct.
            let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: a null new action only reads the current one into the
            // valid `current`.
            let read = unsafe { libc::sigaction(self.number(), std::ptr::null(), &mut current) };
            read == 0 && current.sa_sigaction == libc::SIG_IGN
        }
        #[cfg(not(unix))]
        false
    }

    /// Let the signal end the process by itself again. Does nothing on Windows.
    fn restore_default(self) {
        #[cfg(unix)]
        // SAFETY: `SIG_DFL` is a valid disposition for each of these signals.
        unsafe {
            libc::signal(self.number(), libc::SIG_DFL);
        }
    }

    /// End the process as the signal would have, so a parent reads the same
    /// status. Nothing is dropped.
    fn end_process(self) -> ! {
        #[cfg(unix)]
        {
            self.restore_default();
            // SAFETY: raises a signal whose disposition is the default.
            unsafe {
                libc::raise(self.number());
            }
            // Reached only with the signal blocked: the shell's convention.
            std::process::exit(128 + self.number());
        }
        #[cfg(not(unix))]
        {
            // `STATUS_CONTROL_C_EXIT`, what the default console handler exits
            // with.
            std::process::exit(0xC000_013A_u32 as i32);
        }
    }
}

/// Listeners for some of the [`Shutdown`] requests. A platform without one of
/// them never reports it.
pub struct ShutdownSignals {
    #[cfg(unix)]
    listeners: Vec<(Shutdown, tokio::signal::unix::Signal)>,
    #[cfg(windows)]
    interrupt: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    hangup: Option<tokio::signal::windows::CtrlClose>,
}

impl ShutdownSignals {
    /// Listen for `wanted` from now on. Needs a tokio runtime.
    ///
    /// # Errors
    ///
    /// When the platform refuses a handler, and as
    /// [`Unsupported`](io::ErrorKind::Unsupported) on one that is neither Unix
    /// nor Windows.
    pub fn listen(wanted: &[Shutdown]) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{
                SignalKind,
                signal,
            };
            let listeners = wanted
                .iter()
                .map(|&which| Ok((which, signal(SignalKind::from_raw(which.number()))?)))
                .collect::<io::Result<_>>()?;
            Ok(Self { listeners })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{
                ctrl_c,
                ctrl_close,
            };
            Ok(Self {
                interrupt: wanted
                    .contains(&Shutdown::Interrupt)
                    .then(ctrl_c)
                    .transpose()?,
                hangup: wanted
                    .contains(&Shutdown::Hangup)
                    .then(ctrl_close)
                    .transpose()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = wanted;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// The next request.
    pub async fn recv(&mut self) -> Shutdown {
        #[cfg(unix)]
        {
            std::future::poll_fn(|cx| {
                for (which, listener) in &mut self.listeners {
                    if listener.poll_recv(cx).is_ready() {
                        return std::task::Poll::Ready(*which);
                    }
                }
                std::task::Poll::Pending
            })
            .await
        }
        #[cfg(windows)]
        {
            tokio::select! {
                Some(()) = async { self.interrupt.as_mut()?.recv().await } => Shutdown::Interrupt,
                Some(()) = async { self.hangup.as_mut()?.recv().await } => Shutdown::Hangup,
                else => std::future::pending().await,
            }
        }
        #[cfg(not(any(unix, windows)))]
        std::future::pending().await
    }
}

/// On the first of `wanted` that this process does not ignore: kill every
/// process group ([`crate::end_all_process_groups`]), run `restore`, and end the
/// process as that signal would have, whether or not `restore` has returned
/// after `RESTORE_TIMEOUT`. On Unix a second signal ends it at once from the
/// moment the groups are killed.
///
/// The listening is done on a thread of its own, so it needs no runtime and no
/// free worker of one.
///
/// # Errors
///
/// As [`ShutdownSignals::listen`], or when the thread or its runtime cannot be
/// started. The signals are then left at their default.
pub fn end_groups_on_shutdown(
    wanted: &[Shutdown],
    restore: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    start_listener(wanted, ShutdownSignals::listen, restore)
}

/// [`end_groups_on_shutdown`], listening with `listen`.
fn start_listener(
    wanted: &[Shutdown],
    listen: fn(&[Shutdown]) -> io::Result<ShutdownSignals>,
    restore: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let wanted: Vec<Shutdown> = wanted
        .iter()
        .copied()
        .filter(|which| !which.is_ignored())
        .collect();
    let (listening, listened) = std::sync::mpsc::channel();
    // The runtime lives on the thread: the caller may be inside one, where
    // another cannot be dropped.
    std::thread::Builder::new()
        .name("shutdown".to_string())
        .spawn(move || {
            let started = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .and_then(|runtime| {
                    let entered = runtime.enter();
                    let signals = listen(&wanted)?;
                    drop(entered);
                    Ok((runtime, signals))
                });
            let (runtime, mut signals) = match started {
                Ok(started) => started,
                Err(error) => {
                    // Tokio's handlers stay installed though nothing listens,
                    // so a signal would do nothing: put each back.
                    for which in wanted {
                        which.restore_default();
                    }
                    let _ = listening.send(Err(error));
                    return;
                }
            };
            // Listening before the caller goes on, so no signal is missed.
            let _ = listening.send(Ok(()));
            let received = runtime.block_on(signals.recv());
            crate::proc::end_process_groups(|| {
                for which in wanted {
                    which.restore_default();
                }
            });
            let (done, restored) = std::sync::mpsc::channel();
            let restorer = std::thread::Builder::new().spawn(move || {
                restore();
                // The receiver may have given up: the process is ending.
                let _ = done.send(());
            });
            if restorer.is_ok() {
                // Either way the process ends now.
                let _ = restored.recv_timeout(RESTORE_TIMEOUT);
            }
            received.end_process();
        })?;
    listened
        .recv()
        .map_err(|_| io::Error::other("the shutdown thread ended before it listened"))?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Whether `which` is at its default disposition.
    fn is_default(which: Shutdown) -> bool {
        // SAFETY: an all-zero `sigaction` is a valid value of the struct.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only reads the current one.
        let read = unsafe { libc::sigaction(which.number(), std::ptr::null(), &mut current) };
        read == 0 && current.sa_sigaction == libc::SIG_DFL
    }

    #[tokio::test]
    async fn a_failed_install_is_returned_inside_a_runtime_and_leaves_the_default() {
        fn listen_and_fail(wanted: &[Shutdown]) -> io::Result<ShutdownSignals> {
            ShutdownSignals::listen(wanted)?;
            Err(io::Error::other("injected"))
        }

        let error = start_listener(&[Shutdown::Terminate], listen_and_fail, || {})
            .expect_err("the install fails");

        assert_eq!(error.to_string(), "injected");
        assert!(is_default(Shutdown::Terminate), "a handler was left behind");
    }
}
