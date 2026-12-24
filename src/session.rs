//! One session over the command channel. Slice 1: a single session per vsock
//! connection (the transport already gives one independent stream per CONNECT,
//! so we do not multiplex logical channels in-band). The session reads a
//! `REQUEST` frame, runs it, and streams `STDOUT`/`STDERR` as they are produced
//! (not buffered-after-exit), forwarding host `STDIN`, and emits `EXIT` on
//! close. Later slices add `open-pty` / `run-script` verbs on the same frames;
//! the `fs` verb (file transfer for the SSH gateway's scp/sftp) lives in
//! `files.rs`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc::{self, Sender};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout, timeout_at, Duration, Instant};

use crate::frame;

const READ_CHUNK: usize = 32 * 1024;
const LONG_COMMAND_THRESHOLD: usize = 2048;
/// Bound on queued outbound frames per session. A fast command with a slow (or
/// backpressured-but-alive) client must not grow the queue without limit and
/// OOM a scarce-RAM guest, so the channel is bounded: producers block on a full
/// queue (backpressure) instead of allocating forever. ~2 MiB worst case
/// (CHANNEL_BOUND * READ_CHUNK).
const CHANNEL_BOUND: usize = 64;
static LONG_COMMAND_WARNED: AtomicBool = AtomicBool::new(false);

/// A control-plane request. `verb` selects behavior; slice 1 supports `exec`
/// with a shell-string `cmd`. `deadline` is seconds: absent -> the agent's
/// generous default cap; `0` -> uncapped (opt-out, e.g. long-running debug
/// tools); a positive value -> that many seconds. Converted with the fallible
/// `Duration::try_from_secs_f64` so a hostile/garbage value (NaN, infinity,
/// negative, or a finite-but-overflowing magnitude like `1e300`) is rejected
/// rather than panicking the session task.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub verb: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub deadline: Option<f64>,
    // open-pty: initial window size.
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct Resize {
    rows: u16,
    cols: u16,
}

/// One-shot, multi-waiter cancellation. `fire()` wakes every current and future
/// waiter; `wait()` resolves immediately once fired. Unlike a bare `Notify`
/// (whose single stored permit is consumed by one waiter), this lets the writer
/// task *and* the running verb both observe the same teardown signal -- which we
/// need, because tearing down a dead-peer session requires killing the child
/// *and* unblocking the writer.
#[derive(Default)]
pub struct Cancel {
    fired: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Cancel {
    pub(crate) fn fire(&self) {
        self.fired.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    pub(crate) async fn wait(&self) {
        loop {
            if self.fired.load(Ordering::SeqCst) {
                return;
            }
            let n = self.notify.notified();
            tokio::pin!(n);
            // Arm the notification, then re-check the flag: `notify_waiters`
            // only wakes already-armed waiters, so a `fire()` that races our
            // load would otherwise be lost.
            n.as_mut().enable();
            if self.fired.load(Ordering::SeqCst) {
                return;
            }
            n.await;
        }
    }
}

pub(crate) type Tx = Sender<(u8, Vec<u8>)>;

pub(crate) async fn send(tx: &Tx, ftype: u8, payload: Vec<u8>) {
    // A closed receiver just means the peer went away; drop the frame.
    let _ = tx.send((ftype, payload)).await;
}

/// Longest diagnostic text put in an ERROR frame or an `fs` error response.
/// Messages routinely quote client input -- a JSON parser error repeats the
/// offending value, which can be a whole inbound frame -- and a client that
/// never reads could otherwise pin that much per queued reply on a guest with
/// little RAM. No genuine diagnostic needs more than this.
pub(crate) const MAX_ERROR_LEN: usize = 512;

/// `msg` cut to at most [`MAX_ERROR_LEN`] bytes, on a character boundary.
pub(crate) fn clip_error(msg: &str) -> &str {
    if msg.len() <= MAX_ERROR_LEN {
        return msg;
    }
    let mut end = MAX_ERROR_LEN;
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    &msg[..end]
}

pub(crate) async fn send_error(tx: &Tx, msg: &str) {
    let msg = clip_error(msg);
    let payload = serde_json::to_vec(&serde_json::json!({ "message": msg }))
        .unwrap_or_else(|_| Vec::new());
    send(tx, frame::FRAME_ERROR, payload).await;
}

/// Derive the EXIT frame's `(code, reason)`. A teardown `override` ("timeout" /
/// "disconnected") wins over the signal we used to kill the child; otherwise the
/// reason is derived from how the child actually ended:
///   - "exited"   normal exit (code is the process's exit status)
///   - "signaled" killed by a signal we did not send (code = 128 + signal)
///   - "error"    we failed to reap the child
fn exit_fields(
    status: std::io::Result<std::process::ExitStatus>,
    reason_override: &'static str,
) -> (i32, &'static str) {
    match status {
        Ok(s) => {
            if let Some(code) = s.code() {
                (code, if reason_override.is_empty() { "exited" } else { reason_override })
            } else if let Some(sig) = s.signal() {
                // Killed by a signal. Report the conventional 128+signal code so
                // the number is still meaningful, and label *why* if we know.
                (128 + sig, if reason_override.is_empty() { "signaled" } else { reason_override })
            } else {
                (-1, if reason_override.is_empty() { "exited" } else { reason_override })
            }
        }
        Err(_) => (-1, "error"),
    }
}

/// Grace for reaping a child we have already signalled. A process wedged in
/// uninterruptible kernel sleep (state `D`) -- e.g. blocked in a half-implemented
/// emulated device driver, a real and recurring hazard in firmware rehosting --
/// cannot be reaped even by SIGKILL, so an unbounded `child.wait()` on it would
/// park the session task forever and never release its concurrency permit. Every
/// post-kill wait is bounded by this; if it elapses we detach and let the session
/// end so the slot is freed (the kernel owns the stuck task's eventual cleanup).
const REAP_GRACE: Duration = Duration::from_secs(5);

/// How long a new client may take to send its REQUEST. Clients send it as soon as
/// they are connected, so this is much shorter than the idle timeout: until then a
/// client holds one of the agent's few sessions for nothing.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT_STEPS: u32 = 10;

/// Bytes of input held for a command that is slow to read them. Enough to read on
/// past a normal client's input and still see its keepalives.
const INPUT_QUEUE: usize = 256 * 1024;

/// How many idle timeouts a command may leave a *full* input queue untouched.
///
/// Nothing is read from the client meanwhile, so its keepalives are not seen, and
/// a client that has died looks just the same. This is what keeps such a session
/// from staying for ever, so it must be finite; it is long because the command
/// may simply be busy with something else.
const INPUT_STALL_FACTOR: u32 = 20;

/// Host input on its way to the command.
enum Input {
    /// The permit is the data's room in the queue.
    Data(Vec<u8>, OwnedSemaphorePermit),
    End,
}

/// Input between the task that reads the client's frames and the one that writes
/// to the command, so that a command which does not read its input does not stop
/// the agent from seeing whether the client is still there.
struct InputQueue {
    tx: mpsc::UnboundedSender<Input>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Input>>,
    /// Free bytes. Closed when the command takes no more input.
    room: Arc<Semaphore>,
    /// When the command last took some input.
    last_progress: std::sync::Mutex<Instant>,
    stall_limit: Duration,
}

/// The queue has been full for too long.
struct Stalled;

impl InputQueue {
    fn new(idle_timeout: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: tokio::sync::Mutex::new(rx),
            room: Arc::new(Semaphore::new(INPUT_QUEUE)),
            last_progress: std::sync::Mutex::new(Instant::now()),
            stall_limit: idle_timeout.saturating_mul(INPUT_STALL_FACTOR),
        }
    }

    /// Queue `data`, waiting for room. Discards it once the queue is closed.
    async fn push(&self, data: Vec<u8>) -> Result<(), Stalled> {
        // A frame longer than the queue gets all of it.
        let room = Arc::clone(&self.room).acquire_many_owned(data.len().min(INPUT_QUEUE) as u32);
        tokio::pin!(room);
        let waiting_since = Instant::now();
        loop {
            let last = waiting_since.max(*self.last_progress.lock().unwrap());
            let deadline = last.checked_add(self.stall_limit);
            let expired = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                permit = &mut room => {
                    if let Ok(permit) = permit {
                        let _ = self.tx.send(Input::Data(data, permit));
                    }
                    return Ok(());
                }
                _ = expired => {
                    if last >= *self.last_progress.lock().unwrap() {
                        return Err(Stalled);
                    }
                }
            }
        }
    }

    fn end(&self) {
        let _ = self.tx.send(Input::End);
    }

    async fn next(&self) -> Option<Input> {
        self.rx.lock().await.recv().await
    }

    fn progress(&self) {
        *self.last_progress.lock().unwrap() = Instant::now();
    }

    /// The command takes no more input: discard what comes from now on.
    fn close(&self) {
        self.room.close();
    }
}

/// Read the client's frames until the client is gone, putting its input in
/// `input`. Frames of other types go to `other`.
///
/// A live client keeps this going with FRAME_PING when it is idle. No frame
/// within `idle_timeout` means that it is gone, a state the vsock transport may
/// not surface as EOF.
async fn read_input<R>(
    reader: &mut R,
    input: &InputQueue,
    idle_timeout: Duration,
    other: impl Fn(u8, &[u8]),
) where
    R: AsyncRead + Unpin,
{
    while let Ok(Ok(Some(f))) = timeout(idle_timeout, frame::read_frame(reader)).await {
        match f.ftype {
            frame::FRAME_STDIN => {
                if input.push(f.payload).await.is_err() {
                    log::warn!("dropping a session whose command does not read its input");
                    return;
                }
            }
            frame::FRAME_STDIN_EOF => input.end(),
            // PING and unknown frames only show that the client is alive.
            ftype => other(ftype, &f.payload),
        }
    }
}

/// Wait for an already-signalled child, but never longer than [`REAP_GRACE`].
/// Returns a synthetic `TimedOut` error (surfaced as EXIT reason "error") rather
/// than blocking the session forever on a `D`-state child.
async fn reap_bounded(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    match timeout(REAP_GRACE, child.wait()).await {
        Ok(s) => s,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "child did not exit after kill (stuck in uninterruptible sleep?)",
        )),
    }
}

/// SIGKILL the child's whole process group (negative pid). `exec` spawns the
/// child with `process_group(0)`, so this reaps `cmd &` grandchildren too, not
/// just the shell -- otherwise they are reparented to init and survive. A
/// fully-detached daemon that called `setsid()` itself escapes; the bounded
/// output drain in `exec` covers that residual case.
fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    }
}

/// [`run_session`], and then leave closing the connection to the client.
///
/// The vhost-user vsock device on the host may still hold the last part of the
/// output for a client that is slow to take it. When the guest closes first and
/// that part is not gone soon after, the device drops it. So wait until the
/// client, which has the EXIT frame to go by, closes its end. A client that does
/// not is dropped after `write_timeout`.
pub async fn serve_session<R, W>(
    reader: R,
    writer: W,
    shell: Arc<String>,
    idle_timeout: Duration,
    write_timeout: Duration,
    default_deadline: Option<Duration>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (result, connection) =
        session(reader, writer, shell, idle_timeout, write_timeout, default_deadline).await;
    if let Some((mut reader, _writer)) = connection {
        let mut discarded = [0u8; 256];
        let closed = async { while matches!(reader.read(&mut discarded).await, Ok(n) if n > 0) {} };
        let _ = timeout(write_timeout, closed).await;
    }
    result
}

/// Run one session to completion over the given reader/writer halves.
pub async fn run_session<R, W>(
    reader: R,
    writer: W,
    shell: Arc<String>,
    idle_timeout: Duration,
    write_timeout: Duration,
    default_deadline: Option<Duration>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    session(reader, writer, shell, idle_timeout, write_timeout, default_deadline).await.0
}

/// Run one session. Also returns the connection, if the client is still there.
async fn session<R, W>(
    mut reader: R,
    writer: W,
    shell: Arc<String>,
    idle_timeout: Duration,
    write_timeout: Duration,
    default_deadline: Option<Duration>,
) -> (anyhow::Result<()>, Option<(R, W)>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // A single writer task owns the write half; every producer sends frames
    // through the bounded channel. This serializes writes without a lock and
    // gives per-session backpressure.
    //
    // `cancel` is the peer-gone signal. Two things can make a session need to
    // tear down against a dead client:
    //   * the write to the peer errors (a genuine RST) -> the writer fires it;
    //   * the peer dies abruptly and the vsock surfaces neither a read EOF nor
    //     a write error, just backpressure -> the reader's idle timeout fires it;
    //   * the peer stays *alive but stops reading* (keeps its write half active
    //     with PINGs, so the idle timeout never trips) while our writes stall on
    //     a full send buffer -> the writer's own `write_timeout` fires it.
    // Without that last bound a single such client parks the writer inside
    // `write_frame` forever, and because the session task then never finishes it
    // never releases its concurrency permit -- `max_sessions` of them silently
    // wedge the whole agent. The writer selects on `cancel` around its recv and
    // bounds each write by `write_timeout`; on error *or* stall it fires
    // `cancel`, which breaks it out, closes the channel (unblocking any producer
    // parked on a full queue), and tears down the running verb's child.
    let (tx, mut rx) = mpsc::channel::<(u8, Vec<u8>)>(CHANNEL_BOUND);
    let cancel = Arc::new(Cancel::default());
    let cancel_w = Arc::clone(&cancel);
    let writer_task = tokio::spawn(async move {
        let mut w = writer;
        loop {
            tokio::select! {
                biased;
                _ = cancel_w.wait() => return None,
                maybe = rx.recv() => match maybe {
                    Some((ftype, payload)) => {
                        tokio::select! {
                            biased;
                            _ = cancel_w.wait() => return None,
                            r = timeout(write_timeout, frame::write_frame(&mut w, ftype, &payload)) => {
                                // Timed out (Err elapsed) == an alive-but-not-
                                // reading peer stalling us; inner Err == a write
                                // error (RST). Either way, tear the session down.
                                if r.is_err() || r.unwrap().is_err() {
                                    cancel_w.fire();
                                    return None;
                                }
                            }
                        }
                    }
                    None => return Some(w), // all senders dropped: session done
                }
            }
        }
    });

    let result = drive(&mut reader, &tx, shell, cancel, idle_timeout, default_deadline).await;
    if let Err(e) = &result {
        send_error(&tx, &format!("session error: {e}")).await;
    }
    drop(tx);
    // Bounded by construction: the writer exits when the channel closes (all
    // senders dropped) or when `cancel` fires, so this never parks forever.
    let writer = writer_task.await.unwrap_or(None);
    (result, writer.map(|w| (reader, w)))
}

async fn drive<R>(
    reader: &mut R,
    tx: &Tx,
    shell: Arc<String>,
    cancel: Arc<Cancel>,
    idle_timeout: Duration,
    default_deadline: Option<Duration>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    // Bound the initial REQUEST read. Without this a client that CONNECTs and then
    // sends nothing -- or dribbles a partial header and stalls -- parks the session
    // forever: a zero-cost slowloris.
    let limit = REQUEST_TIMEOUT.min(idle_timeout);
    let overdue = async {
        // In steps, so that time the guest spent stopped counts as one of them. The
        // request may have arrived meanwhile and not have been delivered yet.
        for _ in 0..REQUEST_TIMEOUT_STEPS {
            tokio::time::sleep(limit / REQUEST_TIMEOUT_STEPS).await;
        }
    };
    let first = tokio::select! {
        biased;
        r = frame::read_frame(reader) => r,
        _ = overdue => {
            // Also frees the session now, not when the client closes.
            cancel.fire();
            return Ok(());
        }
    };
    let first = match first {
        Ok(f) => f,
        Err(e) => {
            // A malformed frame is reported. After any other error there is nobody
            // to tell, and trying can take the whole write timeout: on Linux 4.10 a
            // vsock whose peer left before the accept never becomes writable.
            if e.kind() != std::io::ErrorKind::InvalidData {
                cancel.fire();
            }
            return Err(e.into());
        }
    };
    let req = match first {
        Some(f) if f.ftype == frame::FRAME_REQUEST => {
            match serde_json::from_slice::<Request>(&f.payload) {
                Ok(r) => r,
                Err(e) => {
                    send_error(tx, &format!("invalid REQUEST json: {e}")).await;
                    return Ok(());
                }
            }
        }
        Some(_) => {
            send_error(tx, "expected a REQUEST frame first").await;
            return Ok(());
        }
        None => return Ok(()), // peer closed before sending anything
    };

    match req.verb.as_str() {
        "exec" => exec(reader, tx, &shell, req, &cancel, idle_timeout, default_deadline).await,
        "open-pty" => open_pty(reader, tx, &shell, req, &cancel, idle_timeout).await,
        "fs" => crate::files::serve(reader, tx, &cancel, idle_timeout).await,
        other => {
            // Only a short prefix: the verb is client-controlled and can be a
            // whole inbound frame long (see the same guard in files.rs).
            let name: String = other.chars().take(32).collect();
            send_error(tx, &format!("unsupported verb: {name:?}")).await;
            Ok(())
        }
    }
}

async fn exec<R>(
    reader: &mut R,
    tx: &Tx,
    shell: &str,
    req: Request,
    cancel: &Cancel,
    idle_timeout: Duration,
    default_deadline: Option<Duration>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let cmd = req.cmd.unwrap_or_default();
    warn_long_command(&cmd);

    // Resolve the effective deadline. Absent -> the agent's generous default (a
    // safety net so a wedged command can't run forever); an explicit `0` -> no
    // cap (opt-out for gdbserver/strace and other session-length commands); a
    // positive value -> that many seconds.
    let effective_deadline: Option<Duration> = match req.deadline {
        None => default_deadline,
        // Compare in the body, not a match guard: a `Some(0.0)` literal pattern
        // trips the deny-by-default illegal_floating_point_literal_pattern lint.
        Some(s) => {
            if s == 0.0 {
                // 0 is the explicit opt-out (no cap).
                None
            } else {
                // Any other value must convert cleanly. `try_from_secs_f64`
                // rejects NaN, infinities, negatives, *and* finite-but-too-large
                // magnitudes that would overflow `Duration` (which the panicking
                // `from_secs_f64` does not), so a hostile `deadline: 1e300` is
                // refused, not a crash.
                match Duration::try_from_secs_f64(s) {
                    Ok(d) => Some(d),
                    Err(_) => {
                        send_error(
                            tx,
                            &format!("invalid deadline {s}: must be finite, >= 0, and in range"),
                        )
                        .await;
                        return Ok(());
                    }
                }
            }
        }
    };

    // Resolve the shell program (same logic as before): split the configured
    // shell string; if the program isn't a shell, run `sh` with it as argv[0].
    let parts = shlex::split(shell).unwrap_or_default();
    let (program, extra) = match parts.split_first() {
        Some((p, rest)) => (p.clone(), rest.to_vec()),
        None => ("/bin/sh".to_string(), Vec::new()),
    };
    let arg0 = if program.ends_with("sh") {
        program.clone()
    } else {
        "sh".to_string()
    };

    // `-c <cmd>` runs the command via argv, leaving the child's stdin free to
    // carry host STDIN frames (the old path fed the command through stdin, so
    // it could not also stream input). `process_group(0)` puts the child in its
    // own group so a deadline/disconnect kill can signal the whole tree.
    let mut child = Command::new(&program)
        .arg0(&arg0)
        .args(&extra)
        .arg("-c")
        .arg(&cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;

    let mut cstdout = child.stdout.take().expect("piped stdout");
    let mut cstderr = child.stderr.take().expect("piped stderr");
    let cstdin = child.stdin.take();

    // Fired when the child has exited, to tell the pumps to finish up.
    let exited = Arc::new(Cancel::default());
    let (tx_out, exited_out) = (tx.clone(), Arc::clone(&exited));
    let out_task = tokio::spawn(async move {
        pump(&mut cstdout, frame::FRAME_STDOUT, &tx_out, &exited_out).await;
    });
    let (tx_err, exited_err) = (tx.clone(), Arc::clone(&exited));
    let err_task = tokio::spawn(async move {
        pump(&mut cstderr, frame::FRAME_STDERR, &tx_err, &exited_err).await;
    });

    // Forward host STDIN frames to the child, and watch for the client's end.
    let stdin_task = {
        let mut cstdin = cstdin.expect("piped stdin");
        let input = InputQueue::new(idle_timeout);
        async move {
            let queue = &input;
            let write = async move {
                'input: while let Some(Input::Data(data, _room)) = queue.next().await {
                    let mut data = &data[..];
                    while !data.is_empty() {
                        match cstdin.write(data).await {
                            Ok(n) if n > 0 => data = &data[n..],
                            _ => break 'input, // the child closed its stdin
                        }
                        queue.progress();
                    }
                }
                queue.close();
                drop(cstdin); // the child sees the end of its stdin
                std::future::pending::<()>().await
            };
            tokio::select! {
                _ = read_input(reader, &input, idle_timeout, |_, _| ()) => {}
                _ = write => {}
            }
            // The protocol signals the end of *stdin* with an explicit
            // FRAME_STDIN_EOF, and never by closing the connection, so whatever
            // made the reading stop, the client is gone. Tear the command down
            // like the pty path hangs up its shell: a *silent* long-running
            // command with deadline 0 has nothing else that would ever reap it.
            cancel.fire();
        }
    };

    // Run stdin forwarding concurrently with waiting for the child, plus the
    // deadline timer and the cancel signal. Capture the pid before `wait` takes
    // its borrow so the kill branches can signal without a second borrow.
    let child_pid = child.id();
    let (raw, reason_override): (std::io::Result<std::process::ExitStatus>, &'static str) = {
        tokio::pin!(stdin_task);
        let wait = child.wait();
        tokio::pin!(wait);
        // A never-ready timer stands in for "no deadline", so the select arm is
        // always present and we don't branch the whole loop on Option.
        let deadline_timer = async {
            match effective_deadline {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(deadline_timer);
        let mut stdin_done = false;
        loop {
            tokio::select! {
                // Biased so a stdin-idle lapse that fires `cancel` and ends
                // stdin_task in the same poll kills the child rather than looping.
                biased;
                _ = cancel.wait() => {
                    // Peer gone (writer failed, or no frame within idle_timeout).
                    // Bound the reap: a killed-but-D-state child must not park the
                    // session (and leak its permit) forever.
                    kill_group(child_pid);
                    let s = match timeout(REAP_GRACE, &mut wait).await {
                        Ok(s) => s,
                        Err(_) => Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "child did not exit after kill",
                        )),
                    };
                    break (s, "disconnected");
                }
                _ = &mut deadline_timer => {
                    kill_group(child_pid);
                    let s = match timeout(REAP_GRACE, &mut wait).await {
                        Ok(s) => s,
                        Err(_) => Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "child did not exit after kill",
                        )),
                    };
                    break (s, "timeout");
                }
                status = &mut wait => {
                    break (status, "");
                }
                // Guarded so a completed stdin_task is never re-polled; cancel
                // and the deadline stay live for the rest of the child's life,
                // so a client that half-closes stdin and then dies is still
                // caught (previously exec stopped honoring cancel after EOF).
                _ = &mut stdin_task, if !stdin_done => {
                    stdin_done = true;
                }
            }
        }
    };

    // Send the rest of the output before signalling exit. This ends: the pumps
    // wait for more output only briefly from now on (see `pump`), and a client
    // that does not take what is queued trips the writer's `write_timeout`, which
    // closes the channel.
    exited.fire();
    let _ = out_task.await;
    let _ = err_task.await;

    let (code, reason) = exit_fields(raw, reason_override);
    let payload = serde_json::to_vec(&serde_json::json!({ "code": code, "reason": reason }))?;
    send(tx, frame::FRAME_EXIT, payload).await;
    Ok(())
}

/// Allocate a pty, run an interactive shell on the slave, and stream the master
/// both directions over frames. This is what the console becomes (slice 2): a
/// real tty (job control, `isatty()`, TUI apps), unlike `exec`'s pipes. STDIN
/// frames are written to the master, RESIZE frames set the window size, and pty
/// output is streamed as STDOUT. Login-shell/profile specifics are the caller's
/// concern (via the configured shell); this just gives an interactive tty.
async fn open_pty<R>(
    reader: &mut R,
    tx: &Tx,
    shell: &str,
    req: Request,
    cancel: &Cancel,
    idle_timeout: Duration,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    // openpty(3) opens /dev/ptmx and the slave -- a synchronous device open that
    // can stall on a slow single emulated vCPU or a half-implemented emulated pty
    // driver. Run it on a blocking thread so a stall there can't freeze every
    // other session on this current_thread runtime (same discipline as
    // warn_long_command's /dev/ttyS0 open).
    let (master, slave) = match tokio::task::spawn_blocking(|| {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        // SAFETY: valid out-pointers; null term/winsize means kernel defaults.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok((master, slave))
        }
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            // e.g. no /dev/ptmx / CONFIG_UNIX98_PTYS in the guest kernel.
            send_error(tx, &format!("openpty failed: {e}")).await;
            return Ok(());
        }
        Err(e) => {
            send_error(tx, &format!("openpty task failed: {e}")).await;
            return Ok(());
        }
    };
    set_winsize(master, req.rows.unwrap_or(24), req.cols.unwrap_or(80));

    // Keep the pty master out of the child. openpty(3) does not set O_CLOEXEC,
    // so without this the forked shell -- and everything it spawns -- inherits
    // the master fd: an fd leak, and worse, the shell could write() to its own
    // master and inject bytes into the STDOUT stream the host sees. Set it now,
    // before spawn, so the child never gets it. (The slave, dup'd below into the
    // child's stdio, deliberately does not get CLOEXEC.)
    if let Err(e) = set_cloexec(master) {
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        send_error(tx, &format!("failed to set pty master close-on-exec: {e}")).await;
        return Ok(());
    }

    let parts = shlex::split(shell).unwrap_or_default();
    let (program, extra) = match parts.split_first() {
        Some((p, rest)) => (p.clone(), rest.to_vec()),
        None => ("/bin/sh".to_string(), Vec::new()),
    };
    let arg0 = if program.ends_with("sh") { program.clone() } else { "sh".to_string() };

    // Give the child the slave as stdio via three dups (Command owns them).
    // Check each dup: under fd exhaustion `dup` returns -1, and wrapping -1 in
    // an OwnedFd/Stdio is a latent footgun -- fail the request cleanly instead
    // of relying on `spawn()` to reject the bogus fd.
    let (d0, d1, d2) = unsafe { (libc::dup(slave), libc::dup(slave), libc::dup(slave)) };
    if d0 < 0 || d1 < 0 || d2 < 0 {
        let e = std::io::Error::last_os_error();
        unsafe {
            for d in [d0, d1, d2] {
                if d >= 0 {
                    libc::close(d);
                }
            }
            libc::close(master);
            libc::close(slave);
        }
        send_error(tx, &format!("failed to dup pty slave: {e}")).await;
        return Ok(());
    }

    // Make the child the controlling terminal's session leader (setsid +
    // TIOCSCTTY) in a pre-exec hook.
    let mut cmd = Command::new(&program);
    cmd.arg0(&arg0).args(&extra);
    // SAFETY: d0/d1/d2 are live dups the OwnedFd takes ownership of; Command
    // closes them. The pre_exec closure runs in the forked child before exec.
    unsafe {
        cmd.stdin(Stdio::from(OwnedFd::from_raw_fd(d0)));
        cmd.stdout(Stdio::from(OwnedFd::from_raw_fd(d1)));
        cmd.stderr(Stdio::from(OwnedFd::from_raw_fd(d2)));
        let ctty = slave;
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(ctty, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            send_error(tx, &format!("failed to spawn pty shell: {e}")).await;
            return Ok(());
        }
    };
    // Release the parent's copies of the child's stdio -- the d0/d1/d2 dups of
    // the slave that `cmd` still owns. Until they are dropped the slave file
    // description stays referenced on our side, so closing our own `slave` fd
    // below would *not* make the master see HUP/EIO when the child exits, and
    // out_task would fall back entirely on its abort timer. Dropping `cmd` now
    // means that once the child's own 0/1/2 close on exit, the slave is fully
    // released and the master gets a real EOF edge.
    drop(cmd);
    // The parent doesn't use the slave; closing it means reads on the master
    // report EOF/EIO once the child's copies are gone.
    unsafe { libc::close(slave) };

    // These two failures happen *after* the shell is spawned and the slave
    // closed, so a bare `?` would leak the master fd and orphan the running
    // shell. Kill the child's group, reap it, and (for the non-blocking case,
    // where master is still a raw fd) close master before bailing.
    if let Err(e) = set_nonblocking(master) {
        kill_group(child.id());
        let _ = reap_bounded(&mut child).await;
        unsafe { libc::close(master) };
        send_error(tx, &format!("failed to set pty master non-blocking: {e}")).await;
        return Ok(());
    }
    // SAFETY: master is a live, now-owned fd. On AsyncFd::new failure the moved
    // OwnedFd is dropped, which closes master -- so we must not close it again.
    let am = match AsyncFd::new(unsafe { OwnedFd::from_raw_fd(master) }) {
        Ok(a) => Arc::new(a),
        Err(e) => {
            kill_group(child.id());
            let _ = reap_bounded(&mut child).await;
            send_error(tx, &format!("failed to register pty master with the runtime: {e}")).await;
            return Ok(());
        }
    };

    // Pty master -> STDOUT frames.
    let exited = Arc::new(Cancel::default());
    let (tx_out, exited_out) = (tx.clone(), Arc::clone(&exited));
    let am_read = Arc::clone(&am);
    let out_task = tokio::spawn(async move {
        pump_pty(&am_read, &tx_out, &exited_out).await;
    });

    // Host frames -> pty master (STDIN) / window size (RESIZE). This ends when
    // the client is gone, and the select below then hangs up the shell.
    let am_write = Arc::clone(&am);
    let input_task = async move {
        let input = InputQueue::new(idle_timeout);
        let write = async {
            let mut line_open = false;
            loop {
                match input.next().await {
                    Some(Input::Data(data, _room)) => {
                        if write_all_fd(&am_write, &data, || input.progress()).await.is_err() {
                            break;
                        }
                        if let Some(last) = data.last() {
                            line_open = !matches!(last, b'\n' | b'\r');
                        }
                    }
                    Some(Input::End) => {
                        end_pty_input(&am_write, line_open).await;
                        break;
                    }
                    None => break,
                }
            }
            input.close();
            std::future::pending::<()>().await
        };
        let resize = |ftype, payload: &[u8]| {
            if ftype == frame::FRAME_RESIZE {
                if let Ok(r) = serde_json::from_slice::<Resize>(payload) {
                    set_winsize(am_write.get_ref().as_raw_fd(), r.rows, r.cols);
                }
            }
        };
        tokio::select! {
            _ = read_input(reader, &input, idle_timeout, resize) => {}
            _ = write => {}
        }
    };

    tokio::pin!(input_task);
    // Either the shell exits on its own, or the host disconnects. On disconnect
    // we hang up the shell like a real terminal HUP rather than orphaning it.
    // Disconnect is detected two ways: a clean half-close makes input_task's
    // read return EOF; an abrupt client death (no read EOF delivered) instead
    // trips `cancel` (writer failure or idle timeout).
    let (status, reason_override): (std::io::Result<std::process::ExitStatus>, &'static str) =
        tokio::select! {
            _ = &mut input_task => (hangup(&mut child).await, "disconnected"),
            s = child.wait() => (s, ""),
            _ = cancel.wait() => (hangup(&mut child).await, "disconnected"),
        };

    // The child is gone. Send the rest of its output; see `exec` for why this
    // ends.
    exited.fire();
    let _ = out_task.await;
    let (code, reason) = exit_fields(status, reason_override);
    let payload = serde_json::to_vec(&serde_json::json!({ "code": code, "reason": reason }))?;
    send(tx, frame::FRAME_EXIT, payload).await;
    Ok(())
}

/// How often to repeat the end of input to a terminal.
const PTY_EOF_INTERVAL: Duration = Duration::from_secs(1);

/// Tell the programs on a terminal that there is no more input.
///
/// A terminal has no lasting end of input, only the end-of-file character
/// (Ctrl-D), which ends one read of one program, and only at the start of a line.
/// The character can also get lost when the shell changes the terminal's mode. So
/// repeat it until the shell has exited, which is when the caller drops this.
///
/// `line_open` says that the input stopped in the middle of a line. A cooked
/// terminal hands that over at the first character. A shell that edits its line
/// itself needs an Enter, or it would wait for ever; a pipe's last line is run
/// without one, too.
async fn end_pty_input(master: &AsyncFd<OwnedFd>, mut line_open: bool) {
    loop {
        // The shell needs time to start, or to read what came before.
        tokio::time::sleep(PTY_EOF_INTERVAL / 4).await;
        // SAFETY: `t` is a valid termios to fill in. Asking the master gives the
        // slave's settings.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(master.get_ref().as_raw_fd(), &mut t) } != 0 {
            return;
        }
        let mut keys = Vec::new();
        if t.c_lflag & libc::ICANON == 0 && line_open {
            keys.push(b'\r');
            line_open = false;
        }
        keys.push(t.c_cc[libc::VEOF]);
        if write_all_fd(master, &keys, || ()).await.is_err() {
            return;
        }
        tokio::time::sleep(PTY_EOF_INTERVAL * 3 / 4).await;
    }
}

/// Terminal hangup: SIGHUP the shell's process group, escalating to SIGKILL if
/// it lingers. The pty child called `setsid()`, so it leads its own group;
/// signalling the group (negative pid) hangs up background jobs too, not just
/// the foreground process.
async fn hangup(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    if let Some(pid) = child.id() {
        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGHUP) };
    }
    match timeout(Duration::from_secs(2), child.wait()).await {
        Ok(s) => s,
        Err(_) => {
            if let Some(pid) = child.id() {
                unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
            }
            // Bounded: a D-state child that ignores even SIGKILL must not park
            // the session (and leak its permit) here forever.
            reap_bounded(child).await
        }
    }
}

fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // Best-effort; a bad size just leaves the prior geometry.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
}

/// Write all of `data`, calling `progress` whenever some of it was taken.
async fn write_all_fd(
    am: &AsyncFd<OwnedFd>,
    data: &[u8],
    progress: impl Fn(),
) -> std::io::Result<()> {
    let mut off = 0;
    while off < data.len() {
        let mut guard = am.writable().await?;
        let res = guard.try_io(|inner| {
            let n = unsafe {
                libc::write(
                    inner.as_raw_fd(),
                    data[off..].as_ptr() as *const libc::c_void,
                    data.len() - off,
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match res {
            // A zero-byte write on a non-empty request would never advance the
            // offset -> a hot busy-loop that starves the single-threaded runtime
            // (every other task, including the socket writer). Treat it as an
            // error instead of spinning.
            Ok(Ok(0)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "wrote zero bytes to pty master",
                ))
            }
            Ok(Ok(n)) => {
                off += n;
                progress();
            }
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

/// How long to wait for more output once the command has exited.
const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Stream one of the child's output pipes until its end.
///
/// The end may never come: a background process (`cmd &`), or one that escaped
/// the group kill with its own `setsid`, inherits the pipe and can hold it open,
/// or keep writing, long after the command. So once `exited` fires, send what the
/// pipe holds at that point, which is all that the command itself wrote, and
/// whatever else comes within [`DRAIN_GRACE`]. Only waiting for the pipe is
/// limited. Waiting for the client is not: its output is complete or the session
/// fails, but it is never cut short with a clean exit status.
async fn pump<S>(src: &mut S, ftype: u8, tx: &Tx, exited: &Cancel)
where
    S: AsyncRead + AsRawFd + Unpin,
{
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let read = tokio::select! {
            biased;
            _ = exited.wait() => break,
            r = src.read(&mut buf) => r,
        };
        match read {
            Ok(n) if n > 0 => send(tx, ftype, buf[..n].to_vec()).await,
            _ => return,
        }
    }

    let mut held: libc::c_int = 0;
    // SAFETY: FIONREAD stores one int through a valid pointer.
    unsafe { libc::ioctl(src.as_raw_fd(), libc::FIONREAD as _, &mut held) };
    let mut held = held.max(0) as usize;
    let deadline = Instant::now() + DRAIN_GRACE;
    loop {
        let read = if held > 0 {
            src.read(&mut buf).await
        } else {
            match timeout_at(deadline, src.read(&mut buf)).await {
                Ok(r) if Instant::now() < deadline => r,
                _ => return,
            }
        };
        match read {
            Ok(n) if n > 0 => {
                held = held.saturating_sub(n);
                send(tx, ftype, buf[..n].to_vec()).await;
            }
            _ => return,
        }
    }
}

/// Most bytes a pty can hold between the slave and the master: the kernel stops
/// the writer at about half of this.
const PTY_HELD_MAX: usize = 128 * 1024;

/// Like [`pump`], for a pty master.
///
/// A pty does not say how much it holds (output passes through a kernel work
/// queue), so after the exit this reads until nothing has come for
/// [`DRAIN_GRACE`] in total, and at most [`PTY_HELD_MAX`]. It also does not
/// reliably report its end: a master may never become readable on a hangup.
async fn pump_pty(master: &AsyncFd<OwnedFd>, tx: &Tx, exited: &Cancel) {
    let mut buf = vec![0u8; READ_CHUNK];
    let (mut waited, mut sent) = (Duration::ZERO, 0);
    let mut draining = false;
    while sent < PTY_HELD_MAX && waited < DRAIN_GRACE {
        let read = if draining {
            let start = Instant::now();
            let r = timeout(DRAIN_GRACE - waited, read_fd(master, &mut buf)).await;
            waited += start.elapsed();
            match r {
                Ok(r) => r,
                Err(_elapsed) => return,
            }
        } else {
            tokio::select! {
                biased;
                _ = exited.wait() => {
                    draining = true;
                    continue;
                }
                r = read_fd(master, &mut buf) => r,
            }
        };
        match read {
            Ok(n) if n > 0 => {
                if draining {
                    sent += n;
                }
                send(tx, frame::FRAME_STDOUT, buf[..n].to_vec()).await;
            }
            // When the child exits and its slave fds close, Linux reports EIO on
            // the master -- treat as EOF.
            _ => return,
        }
    }
}

/// Read once from a non-blocking fd, when it has something.
async fn read_fd(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let mut guard = fd.readable().await?;
        let res = guard.try_io(|inner| {
            // SAFETY: `buf` is valid for `buf.len()` bytes.
            let n = unsafe {
                libc::read(inner.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        if let Ok(r) = res {
            return r;
        }
    }
}

/// Preserve the old guidance: a very large command is better staged via
/// static_files/init.d than shipped inline. Warn once, on the guest console.
fn warn_long_command(command: &str) {
    if command.len() < LONG_COMMAND_THRESHOLD {
        return;
    }
    if LONG_COMMAND_WARNED.swap(true, Ordering::SeqCst) {
        return;
    }
    let warning = concat!(
        "[IGLOO] warning: long guest command detected; consider putting large ",
        "commands in static_files, init.d, or the shared results directory instead.\n"
    );
    // Open/write /dev/ttyS0 on a blocking thread: synchronous file I/O on the
    // single-threaded runtime would stall every other task (including the
    // writer draining the client socket) for its duration.
    tokio::task::spawn_blocking(move || {
        match std::fs::OpenOptions::new().write(true).open("/dev/ttyS0") {
            Ok(mut tty) => {
                let _ = std::io::Write::write_all(&mut tty, warning.as_bytes());
            }
            Err(_) => {
                log::warn!("{}", warning.trim_end());
            }
        }
    });
}
