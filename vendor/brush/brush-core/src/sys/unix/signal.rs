//! Signal processing utilities

use crate::{error, sys, traps};

pub(crate) use nix::sys::signal::Signal;

pub(crate) fn continue_process(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Continues every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn continue_process_group(pgid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Sends a signal to a specific process.
///
/// # Arguments
/// * `pid` - The process ID to send the signal to
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub fn kill_process(
    pid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    let real = real_signal(signal)?;
    if let Some(sig) = real
        && pid == std::process::id().cast_signed()
    {
        // Deliver self-signals to the calling thread (`raise` / `pthread_kill`)
        // so fatal or trapped signals take effect before `kill` returns,
        // matching single-threaded Bash on multi-threaded Tokio runtimes
        // (notably macOS, where `kill(getpid(), sig)` can deliver on another
        // thread after `kill` already returned).
        nix::sys::signal::raise(sig).map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
        return Ok(());
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), real)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;

    Ok(())
}

/// Sends a signal to every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub(crate) fn kill_process_group(
    pgid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), real_signal(signal)?)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;

    Ok(())
}

/// Returns whether a stopped process sent the given signal must be continued for it to act on
/// it, as bash continues a stopped job sent SIGTERM or SIGHUP: some systems leave those pending
/// until then.
pub(crate) const fn continue_stopped_on(signal: traps::TrapSignal) -> bool {
    matches!(
        signal,
        traps::TrapSignal::Signal(Signal::SIGTERM | Signal::SIGHUP)
    )
}

fn real_signal(signal: traps::TrapSignal) -> Result<Option<Signal>, error::Error> {
    match signal {
        traps::TrapSignal::Signal(signal) => Ok(Some(signal)),
        // Signal 0 (named EXIT) probes for existence and permission.
        traps::TrapSignal::Exit => Ok(None),
        traps::TrapSignal::Debug | traps::TrapSignal::Err | traps::TrapSignal::Return => {
            Err(error::ErrorKind::InvalidSignal(signal.to_string()).into())
        }
    }
}

/// Checks whether a specific process exists and can be signaled.
///
/// # Arguments
/// * `pid` - The process ID to signal-zero check.
pub fn check_signalable(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).map_err(signal_error)?;
    Ok(())
}

/// Checks whether a process group exists and can be signaled.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn check_process_group_signalable(
    pgid: sys::process::ProcessId,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None).map_err(signal_error)?;
    Ok(())
}

const fn signal_error(errno: nix::errno::Errno) -> error::ErrorKind {
    match errno {
        nix::errno::Errno::ESRCH => error::ErrorKind::NoSuchProcess,
        nix::errno::Errno::EPERM => error::ErrorKind::PermissionDenied,
        _ => error::ErrorKind::FailedToSendSignal,
    }
}

/// Whether `pid` leads a process group other than the shell's own.
pub(crate) fn leads_separate_process_group(pid: sys::process::ProcessId) -> bool {
    let pid = nix::unistd::Pid::from_raw(pid);
    nix::unistd::getpgid(Some(pid)) == Ok(pid) && nix::unistd::getpgrp() != pid
}

pub(crate) fn lead_new_process_group() -> Result<(), error::Error> {
    nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0))?;
    Ok(())
}

pub(crate) fn tstp_signal_listener() -> Result<tokio::signal::unix::Signal, error::Error> {
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
        nix::libc::SIGTSTP,
    ))?;
    Ok(signal)
}

pub(crate) fn chld_signal_listener() -> Result<tokio::signal::unix::Signal, error::Error> {
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    Ok(signal)
}

/// Waits for the process to receive SIGINT.
pub async fn await_ctrl_c() -> std::io::Result<()> {
    // Waiting for INT installs the runtime's handler; keep observing INT between
    // commands from now on.
    crate::signals::listen(libc::SIGINT);
    tokio::signal::ctrl_c().await
}

pub(crate) async fn await_term() -> Result<(), error::Error> {
    crate::signals::listen(libc::SIGTERM);
    let mut listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // This listener only sees signals from its creation on. One that arrived
    // earlier (while a command ran, or between the last command and this wait)
    // was only recorded by the persistent listener, and would otherwise wait
    // for the next command boundary. Checking after creating the listener
    // leaves no gap: an arrival is in one of the two.
    if crate::signals::take(libc::SIGTERM) {
        return Ok(());
    }
    let _ = listener.recv().await;
    Ok(())
}

/// As [`await_term`], for the one wait for TERM that runs while no command
/// does (the idle input read). The runtime may dispatch an arrival late,
/// after a command boundary already ran its trap from the handler's record;
/// that dispatch must not run the trap again. The handler records every
/// arrival before the runtime's dispatch, so only a recorded one is new.
pub(crate) async fn await_hangup() -> Result<(), error::Error> {
    crate::signals::listen(libc::SIGHUP);
    let mut listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    if crate::signals::take(libc::SIGHUP) {
        return Ok(());
    }
    let _ = listener.recv().await;
    let _ = crate::signals::take(libc::SIGHUP);
    Ok(())
}

pub(crate) async fn await_undelivered_term() -> Result<(), error::Error> {
    crate::signals::listen(libc::SIGTERM);
    let mut listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    if crate::signals::take(libc::SIGTERM) {
        return Ok(());
    }
    loop {
        let _ = listener.recv().await;
        if crate::signals::take(libc::SIGTERM) || !crate::signals::is_recorded(libc::SIGTERM) {
            return Ok(());
        }
    }
}

/// Whether `SIGINT` was blocked on the thread that started the shell. Programs
/// the shell runs start with the mask the shell started with, as in Bash.
static INTERRUPTS_BLOCKED_AT_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Records whether the calling thread, the one that is to run the shell,
/// blocks `SIGINT`. Call it before any thread is kept from taking `SIGINT`.
pub(crate) fn note_startup_mask() {
    // SAFETY: queries the calling thread's mask into a zeroed set.
    let blocked = unsafe {
        let mut current: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut current) == 0
            && libc::sigismember(&raw const current, libc::SIGINT) == 1
    };
    INTERRUPTS_BLOCKED_AT_START.store(blocked, std::sync::atomic::Ordering::Release);
}

/// Whether the shell started with `SIGINT` blocked (safe in a forked child).
pub(crate) fn interrupts_blocked_at_start() -> bool {
    INTERRUPTS_BLOCKED_AT_START.load(std::sync::atomic::Ordering::Acquire)
}

/// Keeps `SIGINT` off the calling thread, which is not the one that runs the
/// shell. See [`crate::traps::keep_interrupts_off_this_thread`].
pub(crate) fn keep_interrupts_off_this_thread() {
    // SAFETY: blocks one signal on the calling thread; the set is initialized
    // by sigemptyset before it is used.
    unsafe {
        let mut only: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut only);
        libc::sigaddset(&raw mut only, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const only, std::ptr::null_mut());
    }
}

/// `mask` as a program the shell starts gets it: with `SIGINT` as the shell
/// started (a thread that is not the shell's blocks it).
fn mask_for_child(mask: &libc::sigset_t) -> libc::sigset_t {
    let mut mask = *mask;
    if !interrupts_blocked_at_start() {
        // SAFETY: edits a set this function owns.
        unsafe { libc::sigdelset(&raw mut mask, libc::SIGINT) };
    }
    mask
}

/// In a child about to exec (or a forked shell) started from any thread:
/// gives `SIGINT` the mask state the shell started with. Only
/// async-signal-safe calls.
pub(crate) fn restore_interrupt_mask_for_child() {
    if interrupts_blocked_at_start() {
        return;
    }
    // SAFETY: unblocks one signal on the calling thread; the set is
    // initialized by sigemptyset before it is used.
    unsafe {
        let mut only: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut only);
        libc::sigaddset(&raw mut only, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const only, std::ptr::null_mut());
    }
}

/// The calling thread's signal mask, put back when dropped: an in-place exec
/// that fails returns with the mask its pre-exec steps set.
pub(crate) struct SavedMask(libc::sigset_t);

impl SavedMask {
    pub(crate) fn new() -> Self {
        // SAFETY: queries the calling thread's mask into a zeroed set.
        unsafe {
            let mut current: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut current);
            Self(current)
        }
    }
}

impl Drop for SavedMask {
    fn drop(&mut self) {
        // SAFETY: restores the mask saved by `new` in this same thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.0, std::ptr::null_mut())
        };
    }
}

/// Blocks every signal in the calling thread until dropped, around a `fork`.
///
/// A forked child starts with the shell's handlers, so a signal sent to it
/// before it restores default dispositions would run the shell's handler there
/// and be lost (`sleep 3 & kill $!` could leave `sleep` running). Blocked, the
/// signal stays pending until the child has restored them and its mask.
pub(crate) struct BlockedForFork {
    previous: libc::sigset_t,
}

impl BlockedForFork {
    pub(crate) fn new() -> Self {
        // SAFETY: sigfillset/pthread_sigmask only write the provided sets.
        unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&raw mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const all, &raw mut previous);
            Self { previous }
        }
    }

    /// The mask the child restores: the calling thread's before blocking,
    /// with `SIGINT` as the shell started (the fork may be on a thread that
    /// keeps it off).
    pub(crate) fn for_child(&self) -> libc::sigset_t {
        mask_for_child(&self.previous)
    }
}

impl Drop for BlockedForFork {
    fn drop(&mut self) {
        // SAFETY: restores the mask saved by `new` in this same thread.
        unsafe {
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const self.previous,
                std::ptr::null_mut(),
            )
        };
    }
}

/// In a forked child about to exec: gives every caught signal its default
/// action, then restores `mask` ([`BlockedForFork::for_child`]), so a signal
/// that arrived since the fork takes effect as it would on the executed
/// program. Only async-signal-safe calls.
pub(crate) fn restore_defaults_after_fork(mask: &libc::sigset_t) {
    // SAFETY: sigaction queries and installs SIG_DFL only; pthread_sigmask
    // installs the saved mask.
    unsafe {
        for signal in 1..65 {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &raw mut current) == 0
                && current.sa_sigaction != libc::SIG_DFL
                && current.sa_sigaction != libc::SIG_IGN
            {
                let mut default: libc::sigaction = std::mem::zeroed();
                // A signal with an empty trap stays ignored, as in Bash.
                default.sa_sigaction = if crate::signals::ignored_by_trap(signal) {
                    libc::SIG_IGN
                } else {
                    libc::SIG_DFL
                };
                libc::sigaction(signal, &raw const default, std::ptr::null_mut());
            }
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut());
    }
}

pub(crate) fn mask_sigttou() -> Result<(), error::Error> {
    let ignore = nix::sys::signal::SigAction::new(
        nix::sys::signal::SigHandler::SigIgn,
        nix::sys::signal::SaFlags::empty(),
        nix::sys::signal::SigSet::empty(),
    );

    // SAFETY:
    // Setting the signal action should be safe here. The unsafe concerns
    // for calling `sigaction` are primarily around ensuring that any provided
    // signal handler functions are only performing operations that are
    // safe to do in a signal handler context. Here we are not providing
    // a custom handler, just asking the OS to ignore the signal.
    unsafe { nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGTTOU, &ignore) }?;

    Ok(())
}

/// Returns whether the given child process has stopped, consuming its stop status, and leaving
/// other children's stops to whoever waits on them. On NetBSD and OpenBSD, where one child
/// can't be looked at (see `waitid_one`), any child's stop counts, as before.
///
/// # Arguments
///
/// * `pid` - The child's process ID.
pub(crate) fn poll_for_stopped_children(
    pid: sys::process::ProcessId,
) -> Result<bool, error::Error> {
    let mut found_stopped = false;

    loop {
        let wait_status = waitid_for(
            pid,
            nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG,
        );
        match wait_status {
            Ok(nix::sys::wait::WaitStatus::Stopped(_stopped_pid, _signal)) => {
                found_stopped = true;
            }
            Ok(_) => break,
            Err(nix::errno::Errno::ECHILD) => break,
            Err(e) => return Err(e.into()),
        }
    }

    Ok(found_stopped)
}

/// Returns whether the given child process has stopped since that was last
/// reported. Doesn't reap the child if it has exited.
///
/// # Arguments
///
/// * `pid` - The child's process ID.
pub(crate) fn poll_for_stopped_child(pid: sys::process::ProcessId) -> Result<bool, error::Error> {
    let flags = nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG;
    match waitid_one(pid, flags) {
        Ok(nix::sys::wait::WaitStatus::Stopped(..)) => Ok(true),
        Ok(_) | Err(nix::errno::Errno::ECHILD) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(any(target_os = "netbsd", target_os = "openbsd")))]
fn waitid_for(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_one(pid, flags)
}

// There's no looking at one child on NetBSD/OpenBSD (see `waitid_one`), so look at any
// child, as before.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_for(
    _pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_all(flags)
}

#[cfg(not(any(target_os = "macos", target_os = "netbsd", target_os = "openbsd")))]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitid(
        nix::sys::wait::Id::Pid(nix::unistd::Pid::from_raw(pid)),
        flags,
    )
}

// nix does not expose `waitid` on NetBSD/OpenBSD, and `waitpid` would reap a child
// that has exited, so don't look.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
#[allow(clippy::unnecessary_wraps, reason = "matches other platforms")]
const fn waitid_one(
    _pid: sys::process::ProcessId,
    _flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    Ok(nix::sys::wait::WaitStatus::StillAlive)
}

// nix does not expose `waitid` on NetBSD/OpenBSD; `waitpid` for any child is
// equivalent for the flags used here.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_all(
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitpid(None, Some(flags))
}

//
// N.B. These functions were mostly copied from nix::sys::wait (https://github.com/nix-rust/nix, MIT license)
// to enable use of the `waitid` call on macOS. Ideally nix would expose it on macOS and we would
// remove this code.
//

#[cfg(target_os = "macos")]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    #[expect(clippy::cast_sign_loss, reason = "process IDs are positive")]
    waitid_macos(nix::libc::P_PID, pid as nix::libc::id_t, flags)
}

#[cfg(target_os = "macos")]
fn waitid_macos(
    idtype: nix::libc::idtype_t,
    id: nix::libc::id_t,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    // The siginfo structure is valid when filled with zeroes. Memory is zeroed
    // rather than uninitialized, as not all platforms initialize the memory in
    // the StillAlive case.
    let mut siginfo: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    nix::errno::Errno::result(unsafe {
        nix::libc::waitid(idtype, id, &raw mut siginfo, flags.bits())
    })?;

    siginfo_to_wait_status(siginfo)
}

#[cfg(target_os = "macos")]
fn siginfo_to_wait_status(
    siginfo: nix::libc::siginfo_t,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_pid = unsafe { siginfo.si_pid() };
    if si_pid == 0 {
        return Ok(nix::sys::wait::WaitStatus::StillAlive);
    }

    let pid = nix::unistd::Pid::from_raw(si_pid);

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_status = unsafe { siginfo.si_status() };

    let status = match siginfo.si_code {
        nix::libc::CLD_EXITED => nix::sys::wait::WaitStatus::Exited(pid, si_status),
        nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED => nix::sys::wait::WaitStatus::Signaled(
            pid,
            nix::sys::signal::Signal::try_from(si_status)?,
            siginfo.si_code == nix::libc::CLD_DUMPED,
        ),
        nix::libc::CLD_STOPPED => {
            nix::sys::wait::WaitStatus::Stopped(pid, nix::sys::signal::Signal::try_from(si_status)?)
        }
        nix::libc::CLD_CONTINUED => nix::sys::wait::WaitStatus::Continued(pid),
        _ => return Err(nix::errno::Errno::EINVAL),
    };

    Ok(status)
}
