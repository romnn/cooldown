//! The `cooldown` binary entry point: install error reporting, parse, run on a tokio runtime, and
//! exit with the policy taxonomy's code.

use cooldown::cli::{Cli, run};
use cooldown_core::interrupt;

/// The conventional status of a process stopped by `SIGINT` (128 + 2).
const INTERRUPTED_EXIT: u8 = 130;

/// How long a child process may take to exit after the termination request before it is killed.
const CHILD_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The stack of the thread a run works on.
///
/// The operating system's default for the main thread is as small as 1 MiB on Windows, while the
/// deepest path, an `upgrade` trial's reconcile pass, takes about 300 KiB in a debug build, and the
/// stack-budget tests hold a debug run under 512 KiB (2 MiB on Windows). The run gets a thread of
/// its own whose stack is reserved, and committed only as it is used, with ample headroom over
/// those budgets, so no platform default decides whether it overflows.
const WORK_STACK: usize = 16 * 1024 * 1024;

/// The stack of each runtime worker, where the lanes of a run do their work.
///
/// It is twice the largest budget the stack-budget tests hold a run under, because tokio's default
/// is exactly that budget; it stays well below [`WORK_STACK`] because every worker reserves it.
const WORKER_STACK: usize = 4 * 1024 * 1024;

fn main() -> std::process::ExitCode {
    let _ = color_eyre::install();
    let thread = std::thread::Builder::new()
        .name("cooldown".to_string())
        .stack_size(WORK_STACK)
        .spawn(work);
    match thread {
        Ok(thread) => match thread.join() {
            Ok(exit) => exit,
            // The panic hook already reported it; the process ends as the panic would have.
            Err(panic) => std::panic::resume_unwind(panic),
        },
        // Where the process may not reserve that much, such as under a tight address-space limit,
        // the run works on the main thread's own stack instead.
        Err(_) => work(),
    }
}

/// Parses the command line, runs the command on a tokio runtime, and returns the process's exit
/// code.
fn work() -> std::process::ExitCode {
    let (cli, overrides) = Cli::parse_with_overrides();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed to start runtime: {e}");
            return std::process::ExitCode::from(4);
        }
    };

    // The handlers are installed before the command starts.
    if !spawn_interrupt_listener() {
        eprintln!(
            "cooldown: warning: cannot handle termination signals; an interrupted run may leave \
             its in-progress changes behind"
        );
    }
    let exit = runtime.block_on(run(cli, overrides));
    if interrupt::requested() {
        return std::process::ExitCode::from(INTERRUPTED_EXIT);
    }
    // Exit codes are the fixed 0..=4 taxonomy, so the conversion never saturates.
    std::process::ExitCode::from(u8::try_from(exit.code()).unwrap_or(1))
}

/// Starts [`listen_for_interrupts`] on a thread and a runtime of its own, and returns whether the
/// handlers are installed.
///
/// The run's workers compute for seconds at a time without yielding, and a listener on their
/// runtime would wait for one of them twice: to read the signal from the driver, and to be polled.
/// This one needs none of them, so it records a signal however many workers the run has and
/// whatever they are doing.
fn spawn_interrupt_listener() -> bool {
    let (report, installed) = std::sync::mpsc::channel();
    // The thread installs the handlers itself: they stay installed for good, so without a thread
    // to listen they would swallow every signal.
    let listener = move || -> std::io::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let signals = Signals::install()?;
            let _ = report.send(());
            listen_for_interrupts(signals).await;
            Ok(())
        })
    };
    let thread = std::thread::Builder::new().name("signals".to_string());
    // A thread that does not start, or fails before it reports, drops its end of the channel.
    thread.spawn(listener).is_ok() && installed.recv().is_ok()
}

/// Turns the first termination signal into a cooperative [`interrupt::request`] and a second one
/// into an immediate exit.
///
/// Dying on the first signal would skip the rollback of whatever trial is mutating the project in
/// place, so the run is instead left to unwind through its error paths.
/// A child that ignores the termination request is killed after [`CHILD_GRACE`], since the unwind
/// waits for it.
/// The second signal is the escape hatch for a run that is slow to get there.
async fn listen_for_interrupts(mut signals: Signals) {
    while signals.recv().await {
        if interrupt::request() {
            eprintln!(
                "cooldown: interrupted; stopping child processes and rolling back in-progress \
                 changes (signal again to quit immediately)"
            );
            tokio::spawn(async {
                tokio::time::sleep(CHILD_GRACE).await;
                interrupt::kill_remaining();
            });
        } else {
            eprintln!("cooldown: quitting without finishing the rollback");
            std::process::exit(i32::from(INTERRUPTED_EXIT));
        }
    }
}

/// The termination signals cooldown handles: `SIGINT`, `SIGTERM`, and `SIGHUP`.
#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    /// Installs the handlers, which the platform may refuse.
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Waits for the next signal; `false` once no more can arrive.
    async fn recv(&mut self) -> bool {
        tokio::select! {
            received = self.interrupt.recv() => received.is_some(),
            received = self.terminate.recv() => received.is_some(),
            received = self.hangup.recv() => received.is_some(),
        }
    }
}

/// The console interrupt, the one termination signal Windows delivers to a console process.
#[cfg(windows)]
struct Signals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl Signals {
    /// Installs the handler, which the platform may refuse.
    fn install() -> std::io::Result<Self> {
        Ok(Signals {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    /// Waits for the next console interrupt; `false` once no more can arrive.
    async fn recv(&mut self) -> bool {
        self.ctrl_c.recv().await.is_some()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use color_eyre::eyre;
    use cooldown_core::interrupt;
    use std::time::{Duration, Instant};

    /// Occupies its thread, as a lane does between two commands, until the interruption is
    /// recorded or `patience` runs out, and returns whether it was recorded.
    fn compute_until_interrupted(patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        while !interrupt::requested() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        interrupt::requested()
    }

    /// A signal is recorded while every worker of the run's runtime computes without yielding.
    #[test]
    fn a_signal_is_recorded_while_every_worker_computes() -> eyre::Result<()> {
        // One worker is every worker, so the task below leaves this runtime no thread to handle
        // a signal on.
        let run = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        assert!(super::spawn_interrupt_listener());

        // The task holds the worker from before it sends the signal until it has seen the
        // interruption, so nothing on this runtime can have recorded it.
        // The patience only bounds a failing run: load can delay the listener's thread, but
        // never makes the worker yield.
        let recorded = run.block_on(run.spawn(async {
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::INT)?;
            eyre::Ok(compute_until_interrupted(Duration::from_secs(30)))
        }))??;

        assert!(recorded, "the signal is recorded while the worker computes");
        Ok(())
    }
}
