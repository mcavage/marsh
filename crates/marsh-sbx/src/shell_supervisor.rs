//! One retained, generation-checked supervisor transport per shell VM.
//!
//! The daemon keeps a single `sbx exec -i -u root VM marsh --internal-supervisor`
//! per warm shell VM. Every shell session and its credential relay is a child
//! of that root supervisor, addressed by a transport-local attempt number.
//! Stdin, output, resize, signals, exit status and verified cleanup all travel
//! as attempt-keyed bounded frames, so a warm shell starts no stock process.
//!
//! Rules (shared with the kit worker transport, see `docs/model/Worker.tla`):
//! - An attempt belongs to exactly one transport generation and is never
//!   replayed. Transport loss makes every unreleased attempt uncertain.
//! - Output and input are credit-windowed per attempt and stream, so one slow
//!   consumer never blocks the transport reader or a sibling session.
//! - Cleanup is reported in-band by the supervisor after it killed and reaped
//!   the session's cgroup (`populated 0`), never inferred from a local reap.

use marsh_contracts::{JobSignal, TerminalSize};
use marsh_runtime::{AttachedProcess, Attachment, AttachmentControl};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, Read, Write},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Bytes per output/input chunk.
pub const CHUNK: usize = 32 * 1024;
/// Chunks in flight per attempt stream before the producer waits for credit.
pub const WINDOW: usize = 16;
const MAX_HEADER: usize = 256 * 1024;
pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// How the supervisor starts one attempt.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StartKind {
    /// A contained shell: new session, optional PTY, `--internal-record-session`
    /// enrollment. `Started` waits for root-owned containment publication.
    Shell {
        record: Vec<u8>,
        uid: u32,
        terminal: Option<(u16, u16)>,
    },
    /// A plain child running as `uid:gid` in its own process group.
    Child { uid: u32, gid: u32 },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartSpec {
    pub kind: StartKind,
    pub program: Vec<u8>,
    pub arguments: Vec<Vec<u8>>,
    pub environment: Vec<(Vec<u8>, Vec<u8>)>,
    pub working_directory: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlOp {
    Signal(String),
    Resize {
        rows: u16,
        columns: u16,
    },
    /// Kill the attempt's whole process tree and verify it is gone.
    Cleanup,
}

/// A VM-level mount change the root supervisor performs in the VM's shared
/// mount namespace. Paths are raw bytes, like [`StartSpec`].
///
/// `flat` is the sbx mount of one shell grant (`/run/marsh/grants/shell/<64
/// lowercase hex>`); `natural` is the absolute path the grant must appear at.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum MountOp {
    /// Bind `flat` at `natural`, idempotently, creating missing directories.
    /// A stale bind of another still-mounted flat mount at `natural` is
    /// replaced.
    Bind {
        flat: Vec<u8>,
        natural: Vec<u8>,
        read_only: bool,
    },
    /// Detach every bind of `flat`, found by mount identity wherever it now
    /// is; `natural` is only validated and named in messages. None bound is
    /// success.
    Unbind { flat: Vec<u8>, natural: Vec<u8> },
}

/// What a [`MountOp`] did, by effect on the VM's mount table.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum MountOutcome {
    /// The requested state holds: bound (or already bound), or not bound.
    Done,
    /// Refused, and the supervisor proved the grant is not bound at its natural
    /// path: a bind of the grant that could not be made read-only as asked
    /// (new, or left read-write by an interrupted run) was detached again. (It
    /// may also have removed a stale bind that nothing tracks.)
    Refused(String),
    /// A mount may have changed and the supervisor could not undo or verify it.
    Uncertain(String),
}

/// Host to supervisor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Down {
    Hello {
        generation: u64,
    },
    Ping {
        generation: u64,
        nonce: u64,
    },
    Start {
        attempt: u64,
        spec: StartSpec,
    },
    /// Payload carries the bytes.
    Input {
        attempt: u64,
    },
    InputEof {
        attempt: u64,
    },
    OutputCredit {
        attempt: u64,
        stream: u8,
    },
    Control {
        attempt: u64,
        seq: u64,
        op: ControlOp,
    },
    /// The host retains nothing more for this attempt.
    Release {
        attempt: u64,
    },
    /// A VM-level mount change, not tied to any attempt. Answered by
    /// [`Up::MountDone`] with the same `seq`.
    Mount {
        seq: u64,
        op: MountOp,
    },
}

/// Supervisor to host.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Up {
    Ready {
        generation: u64,
    },
    Pong {
        generation: u64,
        nonce: u64,
    },
    Started {
        attempt: u64,
    },
    StartFailed {
        attempt: u64,
        message: String,
    },
    /// Payload carries the bytes.
    Output {
        attempt: u64,
        stream: u8,
    },
    OutputEof {
        attempt: u64,
        stream: u8,
    },
    InputCredit {
        attempt: u64,
    },
    InputClosed {
        attempt: u64,
    },
    Exited {
        attempt: u64,
        code: i32,
    },
    /// A contained shell's leader exited; the supervisor already killed and
    /// verified its whole cgroup (`error` is `None`) or could not.
    Cleaned {
        attempt: u64,
        error: Option<String>,
    },
    Done {
        attempt: u64,
        seq: u64,
        error: Option<String>,
    },
    /// The answer to [`Down::Mount`].
    MountDone {
        seq: u64,
        outcome: MountOutcome,
    },
}

/// Builds one frame: big-endian header length, JSON header, payload length,
/// payload. Nothing is written; an error here means no byte was sent.
fn encode_frame<T: Serialize>(header: &T, payload: &[u8]) -> io::Result<Vec<u8>> {
    let header = serde_json::to_vec(header).map_err(io::Error::other)?;
    if header.len() > MAX_HEADER || payload.len() > CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "oversized supervisor frame",
        ));
    }
    let mut frame = Vec::with_capacity(8 + header.len() + payload.len());
    frame.extend_from_slice(
        &u32::try_from(header.len())
            .map_err(io::Error::other)?
            .to_be_bytes(),
    );
    frame.extend_from_slice(&header);
    frame.extend_from_slice(
        &u32::try_from(payload.len())
            .map_err(io::Error::other)?
            .to_be_bytes(),
    );
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Writes one frame: big-endian header length, JSON header, payload length, payload.
///
/// # Errors
/// Returns I/O errors or an oversized frame.
pub fn write_frame<T: Serialize>(
    writer: &mut impl Write,
    header: &T,
    payload: &[u8],
) -> io::Result<()> {
    writer.write_all(&encode_frame(header, payload)?)?;
    writer.flush()
}

/// Reads one frame written by [`write_frame`].
///
/// # Errors
/// Returns I/O errors, EOF, or an invalid/oversized frame.
pub fn read_frame<T: for<'de> Deserialize<'de>>(
    reader: &mut impl Read,
) -> io::Result<(T, Vec<u8>)> {
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length)?;
    let header_length = u32::from_be_bytes(length) as usize;
    if header_length == 0 || header_length > MAX_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid supervisor frame header",
        ));
    }
    let mut header = vec![0_u8; header_length];
    reader.read_exact(&mut header)?;
    reader.read_exact(&mut length)?;
    let payload_length = u32::from_be_bytes(length) as usize;
    if payload_length > CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized supervisor payload",
        ));
    }
    let mut payload = vec![0_u8; payload_length];
    reader.read_exact(&mut payload)?;
    let header = serde_json::from_slice(&header).map_err(io::Error::other)?;
    Ok((header, payload))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lost() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "shell supervisor transport lost; session cleanup uncertain",
    )
}

/// A frame that could not be sent.
struct SendFailure {
    error: io::Error,
    /// No byte of the frame reached the transport.
    unwritten: bool,
}

#[derive(Default)]
struct AttemptState {
    output: [VecDeque<Vec<u8>>; 2],
    output_eof: [bool; 2],
    input_credit: usize,
    input_closed: bool,
    started: Option<Result<(), String>>,
    exit: Option<i32>,
    cleaned: Option<Result<(), String>>,
    done: BTreeMap<u64, Option<String>>,
    /// Control requests waiting for their `Done`: only theirs are kept.
    awaiting: BTreeSet<u64>,
    lost: bool,
    cancelled: bool,
}

struct AttemptShared {
    state: Mutex<AttemptState>,
    changed: Condvar,
}

impl AttemptShared {
    fn update(&self, change: impl FnOnce(&mut AttemptState)) {
        change(&mut lock(&self.state));
        self.changed.notify_all();
    }
}

/// Host side of one supervisor transport generation.
pub struct Supervisor {
    generation: u64,
    writer: Mutex<Box<dyn Write + Send>>,
    attempts: Mutex<BTreeMap<u64, Arc<AttemptShared>>>,
    next_attempt: AtomicU64,
    next_seq: AtomicU64,
    next_nonce: AtomicU64,
    pongs: Mutex<BTreeMap<u64, mpsc::SyncSender<u64>>>,
    /// Mount requests waiting for their `MountDone`, by `seq`.
    mounts: Mutex<BTreeMap<u64, mpsc::SyncSender<MountOutcome>>>,
    alive: AtomicBool,
    last_frame: Mutex<Instant>,
    process: Mutex<Option<Box<dyn AttachedProcess>>>,
}

impl Supervisor {
    /// Takes ownership of the spawned `sbx exec ... --internal-supervisor` and
    /// completes the generation handshake.
    ///
    /// # Errors
    /// Returns an error when the supervisor does not acknowledge this generation.
    pub fn start(
        attachment: Attachment,
        generation: u64,
        timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        let Attachment {
            stdin,
            mut stdout,
            mut stderr,
            process,
            control: _,
        } = attachment;
        let supervisor = Arc::new(Self {
            generation,
            writer: Mutex::new(stdin),
            attempts: Mutex::new(BTreeMap::new()),
            next_attempt: AtomicU64::new(1),
            next_seq: AtomicU64::new(1),
            next_nonce: AtomicU64::new(1),
            pongs: Mutex::new(BTreeMap::new()),
            mounts: Mutex::new(BTreeMap::new()),
            alive: AtomicBool::new(true),
            last_frame: Mutex::new(Instant::now()),
            process: Mutex::new(Some(process)),
        });
        thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
        let (ready_send, ready) = mpsc::sync_channel(1);
        let reader = Arc::clone(&supervisor);
        thread::spawn(move || {
            // However the reader ends (a panic too), the transport is lost.
            struct Lose(Arc<Supervisor>);
            impl Drop for Lose {
                fn drop(&mut self) {
                    self.0.lose();
                }
            }
            let reader = Lose(reader);
            let first = read_frame::<Up>(&mut stdout);
            let ok = matches!(&first, Ok((Up::Ready { generation }, _)) if *generation == reader.0.generation);
            let _ = ready_send.send(ok);
            if ok {
                reader.0.read_loop(&mut stdout);
            }
        });
        if let Err(error) = supervisor.send(&Down::Hello { generation }, &[]) {
            supervisor.shutdown();
            return Err(error);
        }
        if ready.recv_timeout(timeout) != Ok(true) {
            supervisor.shutdown();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "shell supervisor did not acknowledge its generation",
            ));
        }
        Ok(supervisor)
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True while the transport reader and the local stock process are live.
    pub fn alive(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let exited = lock(&self.process)
            .as_mut()
            .is_none_or(|process| !matches!(process.try_wait_unreaped(), Ok(None)));
        if exited {
            self.lose();
        }
        !exited
    }

    /// Attempts started on this transport and not yet released by the host.
    pub fn active_attempts(&self) -> usize {
        lock(&self.attempts).len()
    }

    /// Liveness check before reuse: a frame from this generation within
    /// `recent` is proof enough; otherwise a ping round trip.
    ///
    /// # Errors
    /// Returns an error if the transport is lost or answers another generation.
    pub fn check_live(&self, recent: Duration, timeout: Duration) -> io::Result<()> {
        if !self.alive() {
            return Err(lost());
        }
        if lock(&self.last_frame).elapsed() < recent {
            return Ok(());
        }
        self.ping(timeout)
    }

    /// Round-trip liveness and generation check.
    ///
    /// # Errors
    /// Returns an error if the transport is lost or answers another generation.
    pub fn ping(&self, timeout: Duration) -> io::Result<()> {
        let nonce = self.next_nonce.fetch_add(1, Ordering::Relaxed);
        let (send, receive) = mpsc::sync_channel(1);
        lock(&self.pongs).insert(nonce, send);
        let result = self
            .send(
                &Down::Ping {
                    generation: self.generation,
                    nonce,
                },
                &[],
            )
            .and_then(|()| receive.recv_timeout(timeout).map_err(|_| lost()));
        lock(&self.pongs).remove(&nonce);
        match result {
            Ok(generation) if generation == self.generation => Ok(()),
            Ok(_) => {
                self.lose();
                Err(io::Error::other("shell supervisor generation mismatch"))
            }
            Err(error) => {
                self.lose();
                Err(error)
            }
        }
    }

    /// Asks the supervisor to change the VM's mount table and waits for the
    /// outcome. Not tied to any attempt: it needs only a live transport.
    ///
    /// # Errors
    /// [`io::ErrorKind::NotConnected`] means the request was certainly never
    /// written (the transport was already lost, or the frame could not be
    /// built): nothing changed. Any other error means it may have been
    /// written, or answered unseen, so the supervisor may still apply it and
    /// the caller must treat the effect as uncertain.
    pub fn mount(&self, op: MountOp, timeout: Duration) -> io::Result<MountOutcome> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let (send, receive) = mpsc::sync_channel(1);
        lock(&self.mounts).insert(seq, send);
        let result = self
            .try_send(&Down::Mount { seq, op }, &[])
            .map_err(|failure| {
                if failure.unwritten {
                    io::Error::new(io::ErrorKind::NotConnected, failure.error.to_string())
                } else {
                    failure.error
                }
            })
            .and_then(|()| {
                receive.recv_timeout(timeout).map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => io::Error::new(
                        io::ErrorKind::TimedOut,
                        "shell supervisor mount was not acknowledged",
                    ),
                    mpsc::RecvTimeoutError::Disconnected => lost(),
                })
            });
        lock(&self.mounts).remove(&seq);
        result
    }

    /// Stops the transport. Unreleased attempts become uncertain.
    pub fn shutdown(&self) -> Option<Box<dyn AttachedProcess>> {
        self.lose();
        lock(&self.process).take()
    }

    fn lose(&self) {
        self.alive.store(false, Ordering::Release);
        for attempt in lock(&self.attempts).values() {
            attempt.update(|state| state.lost = true);
        }
        lock(&self.pongs).clear();
        lock(&self.mounts).clear();
    }

    fn send(&self, header: &Down, payload: &[u8]) -> io::Result<()> {
        self.try_send(header, payload)
            .map_err(|failure| failure.error)
    }

    /// [`Self::send`] that says whether the failure happened before any byte
    /// reached the transport.
    fn try_send(&self, header: &Down, payload: &[u8]) -> Result<(), SendFailure> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(SendFailure {
                error: lost(),
                unwritten: true,
            });
        }
        let frame = encode_frame(header, payload).map_err(|error| SendFailure {
            error,
            unwritten: true,
        })?;
        let result = {
            let mut writer = lock(&self.writer);
            writer.write_all(&frame).and_then(|()| writer.flush())
        };
        result.map_err(|error| {
            self.lose();
            // Part of the frame may have gone out.
            SendFailure {
                error,
                unwritten: false,
            }
        })
    }

    fn read_loop(&self, stdout: &mut dyn Read) {
        let mut reader = io::BufReader::with_capacity(2 * CHUNK, stdout);
        while let Ok((frame, payload)) = read_frame::<Up>(&mut reader) {
            #[cfg(test)]
            assert!(
                !tests::PANIC_IN_READER.load(Ordering::Acquire),
                "a reader panic (tests)"
            );
            *lock(&self.last_frame) = Instant::now();
            if let Up::Pong { generation, nonce } = frame {
                if let Some(send) = lock(&self.pongs).remove(&nonce) {
                    let _ = send.try_send(generation);
                }
                continue;
            }
            if let Up::MountDone { seq, outcome } = frame {
                if let Some(send) = lock(&self.mounts).remove(&seq) {
                    let _ = send.try_send(outcome);
                }
                continue;
            }
            let attempt = match &frame {
                Up::Started { attempt }
                | Up::StartFailed { attempt, .. }
                | Up::Output { attempt, .. }
                | Up::OutputEof { attempt, .. }
                | Up::InputCredit { attempt }
                | Up::InputClosed { attempt }
                | Up::Exited { attempt, .. }
                | Up::Cleaned { attempt, .. }
                | Up::Done { attempt, .. } => *attempt,
                Up::Ready { .. } | Up::Pong { .. } | Up::MountDone { .. } => return,
            };
            if let Up::Output { stream, .. } | Up::OutputEof { stream, .. } = &frame
                && !matches!(*stream, STDOUT | STDERR)
            {
                // Not a stream of this protocol: the transport is broken.
                return;
            }
            let Some(shared) = lock(&self.attempts).get(&attempt).cloned() else {
                continue;
            };
            let mut violated = false;
            shared.update(|state| match frame {
                Up::Started { .. } => state.started = Some(Ok(())),
                Up::StartFailed { message, .. } => state.started = Some(Err(message)),
                Up::Output { stream, .. } => {
                    let queue = &mut state.output[usize::from(stream) - 1];
                    // Output beyond the credit the host gave is never
                    // buffered: the supervisor broke the protocol.
                    if queue.len() >= WINDOW {
                        violated = true;
                    } else {
                        queue.push_back(payload);
                    }
                }
                Up::OutputEof { stream, .. } => state.output_eof[usize::from(stream) - 1] = true,
                Up::InputCredit { .. } => state.input_credit = (state.input_credit + 1).min(WINDOW),
                Up::InputClosed { .. } => state.input_closed = true,
                Up::Exited { code, .. } => state.exit = Some(code),
                Up::Cleaned { error, .. } => state.cleaned = Some(error.map_or(Ok(()), Err)),
                Up::Done { seq, error, .. } => {
                    if state.awaiting.contains(&seq) {
                        state.done.insert(seq, error);
                    }
                }
                Up::Ready { .. } | Up::Pong { .. } | Up::MountDone { .. } => {}
            });
            if violated {
                return;
            }
        }
    }

    /// Starts one attempt and waits for the supervisor's `Started`.
    ///
    /// # Errors
    /// Returns the supervisor's start failure, a timeout, or transport loss.
    /// On error the attempt has already been released (and cleaned) in-band.
    pub fn spawn(self: &Arc<Self>, spec: StartSpec) -> io::Result<Attachment> {
        let terminal = matches!(
            spec.kind,
            StartKind::Shell {
                terminal: Some(_),
                ..
            }
        );
        let attempt = self.next_attempt.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(AttemptShared {
            state: Mutex::new(AttemptState {
                input_credit: WINDOW,
                ..AttemptState::default()
            }),
            changed: Condvar::new(),
        });
        if !self.alive.load(Ordering::Acquire) {
            return Err(lost());
        }
        lock(&self.attempts).insert(attempt, Arc::clone(&shared));
        let contained = matches!(spec.kind, StartKind::Shell { .. });
        let handle = Arc::new(Handle {
            supervisor: Arc::clone(self),
            attempt,
            contained,
            shared,
        });
        handle
            .supervisor
            .send(&Down::Start { attempt, spec }, &[])?;
        let deadline = Instant::now() + START_TIMEOUT;
        // A plain child is usable at once: frames are ordered, so input sent
        // now follows its start, and a start failure surfaces on its streams.
        if contained {
            handle.await_started(deadline)?;
        }
        Ok(Attachment {
            stdin: Box::new(Input {
                handle: Arc::clone(&handle),
                terminal,
            }),
            stdout: Box::new(Output {
                handle: Arc::clone(&handle),
                stream: STDOUT,
                current: Vec::new(),
                offset: 0,
            }),
            stderr: Box::new(Output {
                handle: Arc::clone(&handle),
                stream: STDERR,
                current: Vec::new(),
                offset: 0,
            }),
            process: Box::new(Process {
                handle: Arc::clone(&handle),
            }),
            control: Arc::new(Control { handle }),
        })
    }
}

/// Shared by every part of one attempt's [`Attachment`]. The last drop
/// releases the attempt in-band.
struct Handle {
    supervisor: Arc<Supervisor>,
    attempt: u64,
    contained: bool,
    shared: Arc<AttemptShared>,
}

impl Handle {
    fn await_started(&self, deadline: Instant) -> io::Result<()> {
        let mut state = lock(&self.shared.state);
        loop {
            match &state.started {
                Some(Ok(())) => return Ok(()),
                Some(Err(message)) => {
                    return Err(io::Error::other(format!(
                        "shell supervisor start failed: {message}"
                    )));
                }
                None if state.lost => return Err(lost()),
                None => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shell supervisor start was not acknowledged",
                ));
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn control(&self, op: ControlOp, timeout: Duration) -> io::Result<()> {
        let seq = self.supervisor.next_seq.fetch_add(1, Ordering::Relaxed);
        lock(&self.shared.state).awaiting.insert(seq);
        let result = self.control_reply(seq, op, timeout);
        let mut state = lock(&self.shared.state);
        state.awaiting.remove(&seq);
        state.done.remove(&seq);
        result
    }

    fn control_reply(&self, seq: u64, op: ControlOp, timeout: Duration) -> io::Result<()> {
        self.supervisor.send(
            &Down::Control {
                attempt: self.attempt,
                seq,
                op,
            },
            &[],
        )?;
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.shared.state);
        loop {
            if let Some(result) = state.done.remove(&seq) {
                return result.map_or(Ok(()), |message| Err(io::Error::other(message)));
            }
            if state.lost {
                return Err(lost());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shell supervisor control was not acknowledged",
                ));
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.supervisor.send(
            &Down::Release {
                attempt: self.attempt,
            },
            &[],
        );
        lock(&self.supervisor.attempts).remove(&self.attempt);
    }
}

struct Input {
    handle: Arc<Handle>,
    terminal: bool,
}

impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let chunk = &bytes[..bytes.len().min(CHUNK)];
        {
            let mut state = lock(&self.handle.shared.state);
            loop {
                if state.lost {
                    return Err(lost());
                }
                if state.input_closed || state.cancelled || matches!(state.started, Some(Err(_))) {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                if state.input_credit > 0 {
                    state.input_credit -= 1;
                    break;
                }
                state = self
                    .handle
                    .shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        self.handle.supervisor.send(
            &Down::Input {
                attempt: self.handle.attempt,
            },
            chunk,
        )?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // A PTY has no stdin EOF; ^D is a byte the client sends.
        if !self.terminal {
            let _ = self.handle.supervisor.send(
                &Down::InputEof {
                    attempt: self.handle.attempt,
                },
                &[],
            );
        }
    }
}

struct Output {
    handle: Arc<Handle>,
    stream: u8,
    current: Vec<u8>,
    offset: usize,
}

impl Read for Output {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.current.len() {
            let index = usize::from(self.stream) - 1;
            let mut state = lock(&self.handle.shared.state);
            loop {
                if state.cancelled {
                    return Ok(0);
                }
                if let Some(chunk) = state.output[index].pop_front() {
                    drop(state);
                    self.current = chunk;
                    self.offset = 0;
                    // Credit returns once the consumer took the chunk.
                    let _ = self.handle.supervisor.send(
                        &Down::OutputCredit {
                            attempt: self.handle.attempt,
                            stream: self.stream,
                        },
                        &[],
                    );
                    break;
                }
                if state.output_eof[index] {
                    return Ok(0);
                }
                if let Some(Err(message)) = &state.started {
                    return Err(io::Error::other(format!(
                        "supervisor start failed: {message}"
                    )));
                }
                if state.lost {
                    return Err(lost());
                }
                state = self
                    .handle
                    .shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        let count = buffer.len().min(self.current.len() - self.offset);
        buffer[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

struct Process {
    handle: Arc<Handle>,
}

impl AttachedProcess for Process {
    fn wait(&mut self) -> io::Result<i32> {
        let mut state = lock(&self.handle.shared.state);
        loop {
            if let Some(code) = state.exit {
                return Ok(code);
            }
            if state.lost || matches!(state.started, Some(Err(_))) {
                return Err(lost());
            }
            state = self
                .handle
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<i32>> {
        let state = lock(&self.handle.shared.state);
        match state.exit {
            Some(code) => Ok(Some(code)),
            None if state.lost => Err(lost()),
            None if matches!(state.started, Some(Err(_))) => {
                Err(io::Error::other("supervisor start failed"))
            }
            None => Ok(None),
        }
    }

    fn terminate(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        self.handle
            .control(ControlOp::Signal("KILL".into()), CONTROL_TIMEOUT)
    }

    fn supports_io_cancellation(&self) -> bool {
        true
    }

    fn cancel_io(&self) -> io::Result<()> {
        self.handle.shared.update(|state| state.cancelled = true);
        Ok(())
    }
}

struct Control {
    handle: Arc<Handle>,
}

impl AttachmentControl for Control {
    fn signal(&self, signal: JobSignal) -> io::Result<()> {
        let name = match signal {
            JobSignal::Interrupt => "INT",
            JobSignal::Terminate => "TERM",
            JobSignal::Kill => "KILL",
            JobSignal::Hangup => "HUP",
        };
        self.handle
            .control(ControlOp::Signal(name.into()), CONTROL_TIMEOUT)
    }

    fn resize(&self, size: TerminalSize) -> io::Result<()> {
        self.handle.control(
            ControlOp::Resize {
                rows: size.rows,
                columns: size.columns,
            },
            CONTROL_TIMEOUT,
        )
    }

    fn cleanup_session(&self) -> io::Result<()> {
        // After the leader exits the supervisor cleans the cgroup on its own
        // and reports `Cleaned` (no extra round trip). Before that, ask.
        let deadline = Instant::now() + CLEANUP_TIMEOUT;
        let mut state = lock(&self.handle.shared.state);
        if !self.handle.contained || (state.exit.is_none() && state.cleaned.is_none()) {
            drop(state);
            return self.handle.control(ControlOp::Cleanup, CLEANUP_TIMEOUT);
        }
        loop {
            if let Some(result) = &state.cleaned {
                return result.clone().map_err(io::Error::other);
            }
            if state.lost {
                return Err(lost());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shell supervisor cleanup was not reported",
                ));
            }
            state = self
                .handle
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    //! B-04: the host buffers only what it gave the guest credit for.
    use super::*;
    use std::os::unix::net::UnixStream;

    struct Idle;

    impl AttachedProcess for Idle {
        fn wait(&mut self) -> io::Result<i32> {
            Ok(0)
        }
        fn try_wait(&mut self) -> io::Result<Option<i32>> {
            Ok(None)
        }
        fn terminate(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A handshaken supervisor transport whose guest end the test drives.
    fn connected() -> (Arc<Supervisor>, UnixStream) {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut reader = guest.try_clone().unwrap();
        let answer = thread::spawn(move || {
            let (Down::Hello { generation }, _) = read_frame(&mut reader).unwrap() else {
                panic!("no hello")
            };
            write_frame(&mut guest, &Up::Ready { generation }, &[]).unwrap();
            guest
        });
        let supervisor = Supervisor::start(
            Attachment {
                stdin: Box::new(host.try_clone().unwrap()),
                stdout: Box::new(host),
                stderr: Box::new(io::empty()),
                process: Box::new(Idle),
                control: marsh_runtime::no_attachment_control(),
            },
            7,
            Duration::from_secs(30),
        )
        .unwrap();
        (supervisor, answer.join().unwrap())
    }

    /// A supervisor transport whose guest end the test drives, with one
    /// child attempt started.
    fn started() -> (Arc<Supervisor>, UnixStream, Attachment, u64) {
        let (supervisor, mut guest) = connected();
        let child = supervisor
            .spawn(StartSpec {
                kind: StartKind::Child { uid: 1, gid: 1 },
                program: b"true".to_vec(),
                arguments: Vec::new(),
                environment: Vec::new(),
                working_directory: b"/".to_vec(),
            })
            .unwrap();
        let (Down::Start { attempt, .. }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no start")
        };
        write_frame(&mut guest, &Up::Started { attempt }, &[]).unwrap();
        (supervisor, guest, child, attempt)
    }

    fn lost_within(supervisor: &Supervisor) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while supervisor.alive.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the transport was never lost");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn output_past_its_credit_loses_the_transport_instead_of_queueing() {
        let (supervisor, mut guest, child, attempt) = started();
        let chunk = vec![b'x'; CHUNK];
        // The whole window is buffered while nobody reads it.
        for _ in 0..WINDOW {
            let frame = Up::Output {
                attempt,
                stream: STDOUT,
            };
            write_frame(&mut guest, &frame, &chunk).unwrap();
        }
        let ping = Arc::clone(&supervisor);
        thread::spawn(move || ping.ping(Duration::from_secs(30)));
        let (Down::Ping { generation, nonce }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no ping")
        };
        write_frame(&mut guest, &Up::Pong { generation, nonce }, &[]).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(supervisor.alive(), "a full window is within the protocol");
        // One chunk more than the credit is a broken guest.
        let frame = Up::Output {
            attempt,
            stream: STDOUT,
        };
        let _ = write_frame(&mut guest, &frame, &chunk);
        lost_within(&supervisor);
        drop(child);
    }

    #[test]
    fn a_stream_outside_the_protocol_loses_the_transport_without_a_panic() {
        // Each test is its own process: count every panic in it.
        static PANICS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        std::panic::set_hook(Box::new(|_| {
            PANICS.fetch_add(1, Ordering::SeqCst);
        }));
        let (supervisor, mut guest, child, attempt) = started();
        write_frame(&mut guest, &Up::Output { attempt, stream: 0 }, b"x").unwrap();
        lost_within(&supervisor);
        drop(child);
        let (supervisor, mut guest, child, attempt) = started();
        write_frame(&mut guest, &Up::OutputEof { attempt, stream: 3 }, &[]).unwrap();
        lost_within(&supervisor);
        drop(child);
        let _ = std::panic::take_hook();
        assert_eq!(PANICS.load(Ordering::SeqCst), 0, "the reader panicked");
    }

    /// Set to make the reader panic at its next frame.
    pub(super) static PANIC_IN_READER: AtomicBool = AtomicBool::new(false);

    /// B-04: however the reader ends, a panic included, the transport is
    /// lost, so the attempts waiting on it wake up.
    #[test]
    fn a_reader_that_panics_still_loses_the_transport() {
        std::panic::set_hook(Box::new(|_| {}));
        let (supervisor, mut guest, child, attempt) = started();
        PANIC_IN_READER.store(true, Ordering::Release);
        write_frame(
            &mut guest,
            &Up::OutputEof {
                attempt,
                stream: STDOUT,
            },
            &[],
        )
        .unwrap();
        lost_within(&supervisor);
        let _ = std::panic::take_hook();
        drop(child);
    }

    #[test]
    fn unrequested_done_frames_are_not_kept() {
        let (supervisor, mut guest, child, attempt) = started();
        for seq in 1_000..2_000 {
            let frame = Up::Done {
                attempt,
                seq,
                error: None,
            };
            write_frame(&mut guest, &frame, &[]).unwrap();
        }
        let ping = Arc::clone(&supervisor);
        thread::spawn(move || ping.ping(Duration::from_secs(30)));
        let (Down::Ping { generation, nonce }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no ping")
        };
        write_frame(&mut guest, &Up::Pong { generation, nonce }, &[]).unwrap();
        thread::sleep(Duration::from_millis(50));
        let attempts = lock(&supervisor.attempts);
        let kept = lock(&attempts[&attempt].state).done.len();
        assert_eq!(kept, 0);
        drop(attempts);
        drop(child);
    }

    fn bind_op() -> MountOp {
        MountOp::Bind {
            flat: b"/run/marsh/grants/shell/flat".to_vec(),
            natural: b"/Users/alice/proj".to_vec(),
            read_only: true,
        }
    }

    #[test]
    fn a_mount_request_is_answered_by_its_own_seq() {
        let (supervisor, mut guest) = connected();
        let asking = Arc::clone(&supervisor);
        let asked = thread::spawn(move || asking.mount(bind_op(), Duration::from_secs(30)));
        let (Down::Mount { seq, op }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no mount request")
        };
        assert_eq!(op, bind_op());
        // A reply nobody asked for is dropped; only the request's own seq wakes it.
        let stray = Up::MountDone {
            seq: seq + 1_000,
            outcome: MountOutcome::Done,
        };
        write_frame(&mut guest, &stray, &[]).unwrap();
        let reply = Up::MountDone {
            seq,
            outcome: MountOutcome::Refused("not a mount root".into()),
        };
        write_frame(&mut guest, &reply, &[]).unwrap();
        assert_eq!(
            asked.join().unwrap().unwrap(),
            MountOutcome::Refused("not a mount root".into())
        );
        assert!(lock(&supervisor.mounts).is_empty(), "the waiter is removed");
        assert!(supervisor.alive(), "a mount reply is within the protocol");
    }

    #[test]
    fn a_lost_transport_fails_a_pending_mount() {
        let (supervisor, mut guest) = connected();
        let asking = Arc::clone(&supervisor);
        let asked = thread::spawn(move || asking.mount(bind_op(), Duration::from_secs(30)));
        let (Down::Mount { .. }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no mount request")
        };
        drop(guest);
        assert!(
            asked.join().unwrap().is_err(),
            "an unanswered mount on a lost transport is an error, never a guess"
        );
        lost_within(&supervisor);
        assert_eq!(
            supervisor
                .mount(bind_op(), Duration::from_secs(30))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected,
            "no mount goes out on a lost transport, and that is certain"
        );
        assert!(lock(&supervisor.mounts).is_empty());
    }

    #[test]
    fn a_request_that_cannot_be_framed_is_certainly_never_written() {
        let (supervisor, mut guest) = connected();
        let oversized = MountOp::Unbind {
            flat: vec![b'f'; MAX_HEADER],
            natural: b"/p".to_vec(),
        };
        let error = supervisor
            .mount(oversized, Duration::from_secs(30))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        assert!(supervisor.alive(), "the transport is untouched");
        // The next request is the first frame the guest sees.
        let asking = Arc::clone(&supervisor);
        let asked = thread::spawn(move || asking.mount(bind_op(), Duration::from_secs(30)));
        let (Down::Mount { seq, .. }, _) = read_frame(&mut guest).unwrap() else {
            panic!("no mount request")
        };
        let reply = Up::MountDone {
            seq,
            outcome: MountOutcome::Done,
        };
        write_frame(&mut guest, &reply, &[]).unwrap();
        assert_eq!(asked.join().unwrap().unwrap(), MountOutcome::Done);
    }

    #[test]
    fn an_unanswered_mount_times_out_as_an_error() {
        let (supervisor, _guest) = connected();
        let error = supervisor
            .mount(bind_op(), Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(lock(&supervisor.mounts).is_empty());
    }
}
