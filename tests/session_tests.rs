//! Integration tests for the streaming exec session, driven over an in-memory
//! duplex so no vsock/guest is required. These pin the behaviors that the old
//! one-shot `process_request` could not provide: streaming (not
//! buffered-after-exit), binary safety, no 64 KB truncation, and correct rc.

use std::sync::Arc;

use guesthopper::frame::{self, Frame};
use guesthopper::session::{run_session, serve_session};
use tokio::io::{split, duplex, AsyncRead, AsyncWriteExt};

/// Drive one session: send a REQUEST, then collect frames until EXIT/ERROR.
struct Collected {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    reason: Option<String>,
    error: Option<String>,
}

async fn run_exec(cmd: &str, deadline: Option<f64>) -> Collected {
    run_exec_dd(cmd, deadline, None).await
}

/// Like `run_exec`, but lets a test set the agent's default command deadline
/// (the generous cap applied when the request carries no explicit deadline).
async fn run_exec_dd(
    cmd: &str,
    deadline: Option<f64>,
    default_deadline: Option<std::time::Duration>,
) -> Collected {
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let shell = Arc::new("/bin/sh".to_string());
    let session = tokio::spawn(run_session(
        g_rd,
        g_wr,
        shell,
        std::time::Duration::from_secs(60),
        std::time::Duration::from_secs(60),
        default_deadline,
    ));

    let (mut h_rd, mut h_wr) = split(host);
    let mut req = serde_json::json!({ "verb": "exec", "cmd": cmd });
    if let Some(d) = deadline {
        req["deadline"] = serde_json::json!(d);
    }
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();

    let collected = collect(&mut h_rd).await;
    // Session should finish cleanly once EXIT is emitted / peer closes.
    let _ = session.await.unwrap();
    collected
}

async fn collect<R: AsyncRead + Unpin>(r: &mut R) -> Collected {
    let mut out = Collected {
        stdout: Vec::new(),
        stderr: Vec::new(),
        exit_code: None,
        reason: None,
        error: None,
    };
    while let Some(Frame { ftype, payload }) = frame::read_frame(r).await.unwrap() {
        match ftype {
            frame::FRAME_STDOUT => out.stdout.extend_from_slice(&payload),
            frame::FRAME_STDERR => out.stderr.extend_from_slice(&payload),
            frame::FRAME_EXIT => {
                let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                out.exit_code = Some(v["code"].as_i64().unwrap() as i32);
                out.reason = v["reason"].as_str().map(|s| s.to_string());
                break;
            }
            frame::FRAME_ERROR => {
                let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                out.error = Some(v["message"].as_str().unwrap_or("").to_string());
                break;
            }
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn interleaves_stdout_stderr_and_returns_rc() {
    let r = run_exec("echo a; echo b >&2; exit 3", None).await;
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "a");
    assert_eq!(String::from_utf8_lossy(&r.stderr).trim(), "b");
    assert!(r.error.is_none());
}

#[tokio::test]
async fn large_output_is_not_truncated() {
    // Far more than the old 64 KB single-read cap; proves streaming.
    let cmd = "i=0; while [ $i -lt 5000 ]; do echo line$i; i=$((i+1)); done";
    let r = run_exec(cmd, None).await;
    assert_eq!(r.exit_code, Some(0));
    let text = String::from_utf8_lossy(&r.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 5000);
    assert_eq!(lines[0], "line0");
    assert_eq!(lines[4999], "line4999");
}

#[tokio::test]
async fn binary_output_survives() {
    // printf octal escapes emit raw bytes including NUL; the old
    // from_utf8_lossy path would have mangled these.
    let r = run_exec(r"printf 'A\000B\377C'", None).await;
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(r.stdout, vec![b'A', 0x00, b'B', 0xFF, b'C']);
}

#[tokio::test]
async fn stdin_is_forwarded_to_child() {
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let shell = Arc::new("/bin/sh".to_string());
    let session = tokio::spawn(run_session(g_rd, g_wr, shell, std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let (mut h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "exec", "cmd": "cat" });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, b"hello stdin\n")
        .await
        .unwrap();
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN_EOF, b"")
        .await
        .unwrap();

    let r = collect(&mut h_rd).await;
    let _ = session.await.unwrap();
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(&r.stdout), "hello stdin\n");
}

#[tokio::test]
async fn deadline_kills_a_hung_command() {
    let r = run_exec("sleep 30", Some(0.3)).await;
    // Killed via SIGKILL on the deadline -> conventional 128+9 code and a
    // distinct "timeout" reason (not just a bare -1, so the client can tell a
    // timeout apart from a normal exit).
    assert_eq!(r.reason.as_deref(), Some("timeout"));
    assert_eq!(r.exit_code, Some(137));
}

#[tokio::test]
async fn exit_reason_is_exited_on_normal_exit() {
    let r = run_exec("exit 3", None).await;
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.reason.as_deref(), Some("exited"));
}

#[tokio::test]
async fn default_deadline_kills_a_runaway_command() {
    // No per-request deadline, but the agent's generous default still bounds a
    // wedged command. Reason must say "timeout", distinct from a clean exit.
    let r = run_exec_dd("sleep 30", None, Some(std::time::Duration::from_millis(300))).await;
    assert_eq!(r.reason.as_deref(), Some("timeout"));
    assert_eq!(r.exit_code, Some(137));
}

#[tokio::test]
async fn explicit_zero_deadline_opts_out_of_the_default() {
    // deadline 0 means "no cap" even when a default is set: a fast command runs
    // to a normal exit rather than being rejected or killed.
    let r = run_exec_dd("echo ok", Some(0.0), Some(std::time::Duration::from_secs(60))).await;
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(r.reason.as_deref(), Some("exited"));
    assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "ok");
}

#[tokio::test]
async fn invalid_deadline_is_rejected() {
    // A non-finite/negative client-supplied deadline must not panic
    // Duration::try_from_secs_f64 -- it is rejected with an ERROR before the
    // command runs.
    let r = run_exec("echo nope", Some(-1.0)).await;
    assert!(
        r.error.unwrap_or_default().contains("invalid deadline"),
        "expected an invalid-deadline error"
    );
    assert!(r.exit_code.is_none());
}

#[tokio::test]
async fn overflowing_deadline_is_rejected_not_panicked() {
    // A finite, positive, but absurdly large deadline overflows Duration. The
    // old `from_secs_f64` would *panic* the session task on this; the fallible
    // `try_from_secs_f64` rejects it cleanly with an ERROR instead.
    let r = run_exec("echo nope", Some(1e300)).await;
    assert!(
        r.error.unwrap_or_default().contains("invalid deadline"),
        "expected an invalid-deadline error for an overflowing value"
    );
    assert!(r.exit_code.is_none());
}

#[tokio::test]
async fn backgrounded_child_does_not_stall_exit() {
    // A backgrounded process (or an orphan left by a deadline-killed shell)
    // inherits the stdout/stderr pipe, so the pumps never see EOF. EXIT must
    // still arrive promptly via the bounded drain rather than blocking until
    // that grandchild dies. Without the bound this would take ~30s; the 5s cap
    // fails loudly if the drain regresses to unbounded.
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run_exec("sleep 30 & echo done", None),
    )
    .await
    .expect("exec stalled: EXIT blocked on a backgrounded child's pipe");
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "done");
}

#[tokio::test]
async fn writer_stall_tears_down_a_nonreading_client() {
    // A client that stays connected but never *reads* (here: we simply never
    // read the host side) while the command floods stdout must not pin the
    // session forever. The writer's own write_timeout has to fire, tear the
    // session down, and let run_session return -- otherwise the session task
    // never completes and its concurrency slot leaks (the DoS this guards).
    let (host, guest) = duplex(1 << 16);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(
        g_rd,
        g_wr,
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_secs(60), // idle: long, so it is NOT what fires
        std::time::Duration::from_millis(300), // write: short, the backstop under test
        None,
    ));

    // Keep the read half alive but never read it, so the guest->host buffer
    // fills and the guest's writes stall (rather than erroring on a closed peer).
    let (_h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "exec", "cmd": "yes" });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();

    // With the write-timeout backstop the session tears itself down well within
    // a few seconds; without it this hangs until the outer timeout trips.
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), session).await;
    assert!(done.is_ok(), "session did not tear down a non-reading client");
}

// Read STDOUT/STDERR frames until `needle` appears (or EXIT/ERROR/EOF/timeout).
// Interactive shells auto-exit unreliably when driven programmatically, so tests
// assert on emitted output and then disconnect to terminate the session.
async fn read_until<R: AsyncRead + Unpin>(r: &mut R, needle: &str) -> String {
    let mut acc: Vec<u8> = Vec::new();
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(10), frame::read_frame(r)).await {
            Ok(Ok(Some(f))) => {
                if f.ftype == frame::FRAME_STDOUT || f.ftype == frame::FRAME_STDERR {
                    acc.extend_from_slice(&f.payload);
                    if String::from_utf8_lossy(&acc).contains(needle) {
                        return String::from_utf8_lossy(&acc).into_owned();
                    }
                }
                if f.ftype == frame::FRAME_EXIT || f.ftype == frame::FRAME_ERROR {
                    return String::from_utf8_lossy(&acc).into_owned();
                }
            }
            _ => return String::from_utf8_lossy(&acc).into_owned(),
        }
    }
}

#[tokio::test]
async fn open_pty_runs_interactive_shell_with_a_tty() {
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(g_rd, g_wr, Arc::new("/bin/sh".to_string()), std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let (mut h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "open-pty", "rows": 30, "cols": 100 });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    // `stty size` reads the controlling tty -> proves a real pty at the
    // requested geometry; `echo` proves the shell is interactive.
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, b"stty size\n").await.unwrap();
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, b"echo marker-$((6*7))\n").await.unwrap();

    let text = read_until(&mut h_rd, "marker-42").await;
    assert!(text.contains("30 100"), "expected tty size 30x100 in: {text:?}");
    assert!(text.contains("marker-42"), "expected interactive shell output in: {text:?}");

    // Disconnect (shutdown the write half so the guest read half sees EOF) ->
    // the session must hang up the shell and terminate.
    h_wr.shutdown().await.unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(8), session).await;
    assert!(done.is_ok(), "session did not terminate after disconnect");
}

#[tokio::test]
async fn open_pty_honors_resize_frame() {
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(g_rd, g_wr, Arc::new("/bin/sh".to_string()), std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let (mut h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "open-pty", "rows": 24, "cols": 80 });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    let resize = serde_json::json!({ "rows": 40, "cols": 120 });
    frame::write_frame(&mut h_wr, frame::FRAME_RESIZE, &serde_json::to_vec(&resize).unwrap())
        .await
        .unwrap();
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, b"stty size\n").await.unwrap();

    let text = read_until(&mut h_rd, "40 120").await;
    assert!(text.contains("40 120"), "expected resized tty 40x120 in: {text:?}");
    h_wr.shutdown().await.unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(8), session).await;
    assert!(done.is_ok(), "session did not terminate after disconnect");
}

#[tokio::test]
async fn open_pty_hangs_up_shell_on_disconnect() {
    // A shell with no input should be torn down when the host disconnects, and
    // the session must terminate (not orphan the shell / hang on wait).
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(g_rd, g_wr, Arc::new("/bin/sh".to_string()), std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let (mut h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "open-pty" });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    // Let the shell come up, then hang up (shutdown -> guest sees EOF).
    let _ = read_until(&mut h_rd, "$ ").await;
    h_wr.shutdown().await.unwrap();

    // The session future must complete (EXIT emitted) within the timeout.
    let done = tokio::time::timeout(std::time::Duration::from_secs(8), session).await;
    assert!(done.is_ok(), "session did not terminate after host disconnect");
}

#[tokio::test]
async fn open_pty_tears_down_on_abrupt_disconnect_via_writer_failure() {
    // An abrupt client death (crash/SIGKILL) may not deliver a read EOF to the
    // guest, so input_task can stay blocked forever. The session must still tear
    // down: the writer's failed push to the dead peer trips `cancel`, which
    // hangs up the shell. Model exactly that with a reader that yields the
    // request+stdin once and then parks (never EOF) paired with a writer that
    // fails -- the only thing that can end the session here is the cancel path.
    let mut data = Vec::new();
    let req = serde_json::to_vec(&serde_json::json!({ "verb": "open-pty" })).unwrap();
    data.push(frame::FRAME_REQUEST);
    data.extend_from_slice(&(req.len() as u32).to_be_bytes());
    data.extend_from_slice(&req);
    let stdin = b"echo hi\n";
    data.push(frame::FRAME_STDIN);
    data.extend_from_slice(&(stdin.len() as u32).to_be_bytes());
    data.extend_from_slice(stdin);

    let reader = OnceThenPending { data, pos: 0 };
    let writer = FailingWriter;
    let session = tokio::spawn(run_session(reader, writer, Arc::new("/bin/sh".to_string()), std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let done = tokio::time::timeout(std::time::Duration::from_secs(8), session).await;
    assert!(
        done.is_ok(),
        "session did not tear down via cancel when the peer's write side died"
    );
}

#[tokio::test]
async fn session_times_out_when_client_goes_silent() {
    // The keepalive backstop: no frame (not even a PING) within idle_timeout
    // means the client is gone, even when the transport surfaces neither a read
    // EOF nor a write error. Reader delivers the open-pty request then parks
    // forever; the writer is a sink that always succeeds (so the write-failure
    // cancel path can't fire) -- only the idle timeout can end this session.
    let mut data = Vec::new();
    let req = serde_json::to_vec(&serde_json::json!({ "verb": "open-pty" })).unwrap();
    data.push(frame::FRAME_REQUEST);
    data.extend_from_slice(&(req.len() as u32).to_be_bytes());
    data.extend_from_slice(&req);

    let reader = OnceThenPending { data, pos: 0 };
    let session = tokio::spawn(run_session(
        reader,
        tokio::io::sink(),
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_millis(300),
        std::time::Duration::from_secs(60),
        None,
    ));

    let done = tokio::time::timeout(std::time::Duration::from_secs(8), session).await;
    assert!(done.is_ok(), "session did not time out a silent (no-ping) client");
}

#[tokio::test]
async fn silent_client_that_sends_no_request_is_dropped() {
    // A client that connects and then never sends a REQUEST (or dribbles a
    // partial header and stalls) must not park the session forever -- the
    // initial read is bounded by idle_timeout, so the session gives up.
    let reader = OnceThenPending { data: Vec::new(), pos: 0 };
    let session = tokio::spawn(run_session(
        reader,
        tokio::io::sink(),
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_millis(300),
        std::time::Duration::from_secs(60),
        None,
    ));
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), session).await;
    assert!(done.is_ok(), "session did not give up on a silent (no-request) client");
}

/// Serve `reader` and `writer` with the agent's default timeouts. Returns how long
/// it took, on the tests' paused clock.
async fn time_to_serve<R, W>(reader: R, writer: W) -> std::time::Duration
where
    R: AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let start = tokio::time::Instant::now();
    let _ = serve_session(
        reader,
        writer,
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(60),
        None,
    )
    .await;
    start.elapsed()
}

#[tokio::test(start_paused = true)]
async fn client_without_a_request_does_not_hold_its_session() {
    // It stays connected, so nothing but the request's own limit ends this.
    let (_host, guest) = duplex(1024);
    let (rd, wr) = split(guest);
    let took = time_to_serve(rd, wr).await;
    assert!(took <= std::time::Duration::from_secs(11), "held for {took:?}");
}

#[tokio::test(start_paused = true)]
async fn client_gone_before_the_accept_does_not_hold_its_session() {
    // What Linux 4.10 makes of it: reads fail, and it never becomes writable.
    let took = time_to_serve(NotConnected, NotConnected).await;
    assert!(took <= std::time::Duration::from_secs(1), "held for {took:?}");
}

#[tokio::test(start_paused = true)]
async fn late_request_is_still_served() {
    let (mut host, guest) = duplex(1024);
    let (rd, wr) = split(guest);
    let session = tokio::spawn(time_to_serve(rd, wr));
    tokio::time::sleep(std::time::Duration::from_secs(9)).await;
    // An unknown verb is answered without starting a process.
    frame::write_frame(&mut host, frame::FRAME_REQUEST, br#"{"verb":"nope"}"#).await.unwrap();
    let r = collect(&mut host).await;
    assert!(r.error.unwrap().contains("unsupported verb"));
    drop(host);
    session.await.unwrap();
}

/// A vsock on Linux 4.10 whose peer closed before it was accepted.
struct NotConnected;

impl AsyncRead for NotConnected {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::NotConnected.into()))
    }
}

impl tokio::io::AsyncWrite for NotConnected {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

/// AsyncRead that returns its buffer once, then parks forever (never EOF) --
/// models a vsock whose read side never signals an abrupt peer death.
struct OnceThenPending {
    data: Vec<u8>,
    pos: usize,
}

impl AsyncRead for OnceThenPending {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.data.len() {
            let n = (self.data.len() - self.pos).min(buf.remaining());
            let start = self.pos;
            buf.put_slice(&self.data[start..start + n]);
            self.pos += n;
            std::task::Poll::Ready(Ok(()))
        } else {
            std::task::Poll::Pending // never EOF: the read side gives no disconnect signal
        }
    }
}

/// AsyncWrite whose writes always fail -- models the dead peer's write side.
struct FailingWriter;

impl tokio::io::AsyncWrite for FailingWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "peer gone",
        )))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn exec_silent_command_is_reaped_on_client_disconnect() {
    // A silent long-running command with deadline 0 (uncapped) must still be torn
    // down when the client's connection drops. The client half-closes its write
    // side so the guest reader sees EOF; because the command produces no output
    // the writer never notices the dead peer and (deadline 0) there is no
    // deadline, so only the EOF-driven cancel can reap it. Without that a silent
    // command orphans and its session permit leaks forever.
    let (host, guest) = duplex(1 << 16);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(
        g_rd,
        g_wr,
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_secs(60), // idle: long, NOT what fires
        std::time::Duration::from_secs(60), // write: long, NOT what fires
        None,
    ));
    // Keep the host read half alive (named binding, not dropped) so a closed
    // read half can't be what reaps the session -- only the EOF cancel can.
    let (_h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "exec", "cmd": "sleep 100", "deadline": 0 });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    // Client disconnects: half-close the write side -> guest reader sees EOF.
    h_wr.shutdown().await.unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(6), session).await;
    assert!(
        done.is_ok(),
        "silent command was not reaped when the client disconnected"
    );
}

#[tokio::test]
async fn exec_stdin_flood_to_nondraining_child_tears_down() {
    // The inbound-to-child twin of the writer-stall DoS. A command that never
    // reads its stdin (`sleep`) is started with deadline 0 (uncapped, so the
    // command deadline cannot be what ends it); the client then floods more than
    // one pipe buffer of stdin and goes quiet. The write into the child's stdin
    // pipe would otherwise park stdin_task forever -- idle_timeout only wrapped
    // the read, the writer sits idle (child is silent) so write_timeout never
    // arms, and deadline 0 means no deadline. The idle-bounded child-stdin write
    // must fire and tear the session down so its permit is released.
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(
        g_rd,
        g_wr,
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_millis(300), // idle: the backstop under test
        std::time::Duration::from_secs(60),    // write: long, NOT what fires
        None,
    ));

    let (_h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "exec", "cmd": "sleep 100", "deadline": 0 });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    // More than one pipe buffer (~64 KiB) to a child that never drains it.
    let big = vec![0u8; 512 * 1024];
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, &big).await.unwrap();
    // Never read, never send again: only the idle-bounded child-stdin write can
    // end this session.
    let done = tokio::time::timeout(std::time::Duration::from_secs(6), session).await;
    assert!(
        done.is_ok(),
        "session did not tear down when the child stopped draining stdin"
    );
}

#[tokio::test]
async fn open_pty_stdin_flood_to_nonreading_shell_tears_down() {
    // The pty counterpart, and worse: open_pty has NO deadline timer, so a client
    // that floods the pty master while the shell isn't reading (here: a large
    // no-newline blob that fills the canonical tty input buffer) would park
    // input_task in write_all_fd forever with no self-heal at all. The
    // idle-bounded master write must fire and hang up the shell.
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let session = tokio::spawn(run_session(
        g_rd,
        g_wr,
        Arc::new("/bin/sh".to_string()),
        std::time::Duration::from_millis(300), // idle: the backstop under test
        std::time::Duration::from_secs(60),
        None,
    ));

    let (_h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "open-pty" });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    // No newline: in canonical mode the shell's read() never returns, so the tty
    // input buffer fills and further master writes block.
    let big = vec![b'x'; 512 * 1024];
    frame::write_frame(&mut h_wr, frame::FRAME_STDIN, &big).await.unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(6), session).await;
    assert!(
        done.is_ok(),
        "pty session did not tear down when the shell stopped reading its tty"
    );
}

#[tokio::test]
async fn unsupported_verb_reports_error() {
    let (host, guest) = duplex(1 << 20);
    let (g_rd, g_wr) = split(guest);
    let shell = Arc::new("/bin/sh".to_string());
    let session = tokio::spawn(run_session(g_rd, g_wr, shell, std::time::Duration::from_secs(60), std::time::Duration::from_secs(60), None));

    let (mut h_rd, mut h_wr) = split(host);
    let req = serde_json::json!({ "verb": "teleport" });
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();

    let r = collect(&mut h_rd).await;
    let _ = session.await.unwrap();
    assert!(r.error.unwrap().contains("unsupported verb"));
}

/// Send `req` over a small transport, and wait long enough for the command to
/// have finished and every buffer to be full before reading anything.
async fn run_with_paused_client(req: serde_json::Value, stdin: &[u8]) -> Collected {
    let (host, guest) = duplex(16 * 1024);
    let (g_rd, g_wr) = split(guest);
    let minute = std::time::Duration::from_secs(60);
    let session =
        tokio::spawn(run_session(g_rd, g_wr, Arc::new("/bin/sh".to_string()), minute, minute, None));
    let (mut h_rd, mut h_wr) = split(host);
    frame::write_frame(&mut h_wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
        .await
        .unwrap();
    if !stdin.is_empty() {
        frame::write_frame(&mut h_wr, frame::FRAME_STDIN, stdin).await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let r = tokio::time::timeout(std::time::Duration::from_secs(20), collect(&mut h_rd))
        .await
        .expect("no EXIT frame");
    let _ = session.await.unwrap();
    r
}

#[tokio::test]
async fn paused_client_gets_the_end_of_the_output() {
    // The output is a little more than the send queue and the transport hold, so
    // the command can exit while its last part is still in the pipe. That part
    // used to be dropped after 250 ms, with a clean exit status.
    let size = 64 * 32 * 1024 + 60_000;
    let cmd = format!("head -c {size} /dev/zero; echo end; echo end >&2; exit 3");
    let r = run_with_paused_client(serde_json::json!({ "verb": "exec", "cmd": cmd }), b"").await;
    assert_eq!(r.exit_code, Some(3));
    assert_eq!(r.reason.as_deref(), Some("exited"));
    assert_eq!(r.stdout.len(), size + 4);
    assert!(r.stdout.ends_with(b"end\n"));
    assert_eq!(r.stderr, b"end\n");
}

#[tokio::test]
async fn paused_client_gets_the_end_of_a_terminal_session() {
    // As above. How much fits before the shell can exit depends on how the pty
    // splits its output, so try a range of sizes, all at once.
    let mut sessions = tokio::task::JoinSet::new();
    for size in (100_000..340_000).step_by(4_000) {
        sessions.spawn(async move {
            let input = format!(
                "stty -echo -onlcr; head -c {size} /dev/zero | tr '\\0' x; echo en''d; exit 3\n"
            );
            let req = serde_json::json!({ "verb": "open-pty" });
            (size, run_with_paused_client(req, input.as_bytes()).await)
        });
    }
    while let Some(r) = sessions.join_next().await {
        let (size, r) = r.unwrap();
        assert_eq!(r.exit_code, Some(3));
        let count = r.stdout.iter().filter(|b| **b == b'x').count();
        assert!(count >= size, "only {count} of {size} bytes arrived");
        assert!(String::from_utf8_lossy(&r.stdout).contains("xend"), "the last line is missing");
    }
}

#[tokio::test]
async fn background_writer_does_not_stall_exit() {
    // Unlike a silent background process, this one always has output ready, so
    // waiting for the pipe never takes any time.
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run_exec("yes & echo $! >&2; exit 3", None),
    )
    .await
    .expect("exec stalled: EXIT blocked on a backgrounded writer");
    assert_eq!(r.exit_code, Some(3));
    let pid: i32 = String::from_utf8_lossy(&r.stderr).trim().parse().unwrap();
    let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
}

/// A session driven step by step, with short time limits.
struct Live {
    session: tokio::task::JoinHandle<anyhow::Result<()>>,
    rd: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    wr: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

const IDLE: std::time::Duration = std::time::Duration::from_millis(300);

impl Live {
    async fn start(req: serde_json::Value) -> Self {
        let (host, guest) = duplex(1 << 20);
        let (g_rd, g_wr) = split(guest);
        let minute = std::time::Duration::from_secs(60);
        let session =
            tokio::spawn(run_session(g_rd, g_wr, Arc::new("/bin/sh".to_string()), IDLE, minute, None));
        let (rd, wr) = split(host);
        let mut live = Self { session, rd, wr };
        live.send(frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap()).await;
        live
    }

    async fn send(&mut self, ftype: u8, payload: &[u8]) {
        frame::write_frame(&mut self.wr, ftype, payload).await.unwrap();
    }

    /// Keep pinging, as a live client does, until the session's EXIT.
    async fn finish(mut self) -> Collected {
        let wr = &mut self.wr;
        let ping = async {
            loop {
                let _ = frame::write_frame(wr, frame::FRAME_PING, b"").await;
                tokio::time::sleep(IDLE / 5).await;
            }
        };
        let r = tokio::select! {
            r = tokio::time::timeout(std::time::Duration::from_secs(15), collect(&mut self.rd)) => r,
            _ = ping => unreachable!(),
        };
        r.expect("the session is still running")
    }
}

#[tokio::test]
async fn command_that_reads_its_input_late_is_not_killed() {
    // More input than the pipe holds, and a command that does not read for
    // several idle timeouts. The client is alive and says so.
    let mut live = Live::start(serde_json::json!({ "verb": "exec", "cmd": "sleep 1.5; wc -c" })).await;
    for _ in 0..4 {
        live.send(frame::FRAME_STDIN, &[b'x'; 32 * 1024]).await;
    }
    live.send(frame::FRAME_STDIN_EOF, b"").await;
    let r = live.finish().await;
    assert_eq!(r.reason.as_deref(), Some("exited"));
    assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "131072");
}

#[tokio::test]
async fn more_input_than_the_queue_holds_arrives_whole() {
    let mut live = Live::start(serde_json::json!({ "verb": "exec", "cmd": "sleep 1; md5sum" })).await;
    let mut all = Vec::new();
    for i in 0..60u8 {
        let piece = vec![i; 32 * 1024];
        live.send(frame::FRAME_STDIN, &piece).await;
        all.extend_from_slice(&piece);
    }
    live.send(frame::FRAME_STDIN_EOF, b"").await;
    let r = live.finish().await;
    let got = String::from_utf8_lossy(&r.stdout).into_owned();
    let mut want = tokio::process::Command::new("md5sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    want.stdin.take().unwrap().write_all(&all).await.unwrap();
    let want = want.wait_with_output().await.unwrap();
    assert_eq!(got, String::from_utf8_lossy(&want.stdout));
}

#[tokio::test]
async fn dead_client_is_noticed_after_the_command_closed_its_stdin() {
    // The command's silence, no deadline, and a closed stdin: only watching the
    // connection can end this session.
    let req = serde_json::json!({ "verb": "exec", "cmd": "exec <&-; sleep 100", "deadline": 0 });
    let mut live = Live::start(req).await;
    tokio::time::sleep(IDLE / 2).await;
    live.send(frame::FRAME_STDIN, b"x").await;
    tokio::time::sleep(IDLE / 2).await;
    live.send(frame::FRAME_STDIN, b"x").await;
    let Live { session, rd: _rd, mut wr } = live;
    wr.shutdown().await.unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(6), session).await;
    assert!(done.is_ok(), "the session outlived its client");
}

#[tokio::test]
async fn full_input_queue_does_not_keep_a_session_for_ever() {
    // With the queue full nothing is read, so a dead client cannot be noticed.
    // The session must still end, after 20 idle timeouts. The transport has room
    // for the rest, and is not closed.
    for verb in ["exec", "open-pty"] {
        let req = serde_json::json!({ "verb": verb, "cmd": "sleep 100", "deadline": 0 });
        let mut live = Live::start(req).await;
        if verb == "open-pty" {
            live.send(frame::FRAME_STDIN, b"stty raw; exec sleep 100\n").await;
            tokio::time::sleep(IDLE / 2).await;
        }
        for _ in 0..16 {
            live.send(frame::FRAME_STDIN, &[b'x'; 32 * 1024]).await;
        }
        let start = std::time::Instant::now();
        let Live { session, rd: _rd, wr: _wr } = live;
        let done = tokio::time::timeout(IDLE * 30, session).await;
        assert!(done.is_ok(), "{verb}: the session is still there");
        assert!(start.elapsed() > IDLE * 10, "{verb}: a live client would have been cut off");
    }
}

#[tokio::test]
async fn end_of_input_ends_a_terminal_session() {
    // `cat` uses up one end of file. The last line has no newline in two cases,
    // once with a shell that leaves line editing to the terminal, and once with
    // one that does it itself.
    for (input, wanted) in [
        ("echo m-$((6*7))\n", "m-42"),
        ("cat; echo m-$((6*7)); exit 5\n", "m-42"),
        ("sleep 1.2; echo m-$((6*7))", "m-42"),
        ("exec bash --norc\necho m-$((6*7))", "m-42"),
        ("", ""),
    ] {
        let mut live = Live::start(serde_json::json!({ "verb": "open-pty" })).await;
        live.send(frame::FRAME_STDIN, input.as_bytes()).await;
        live.send(frame::FRAME_STDIN_EOF, b"").await;
        let r = live.finish().await;
        let text = String::from_utf8_lossy(&r.stdout).into_owned();
        assert_eq!(r.reason.as_deref(), Some("exited"), "{input:?}: {text:?}");
        assert_eq!(r.exit_code, Some(if input.contains("exit 5") { 5 } else { 0 }), "{input:?}");
        assert!(text.contains(wanted), "{input:?}: {text:?}");
    }
}

#[tokio::test]
async fn finished_session_leaves_closing_to_the_client() {
    // Closing first would make the vsock device drop what it still holds for a
    // slow client. A client that never closes must not keep the slot, though.
    for client_closes in [true, false] {
        let (host, guest) = duplex(1 << 16);
        let (g_rd, g_wr) = split(guest);
        let (idle, write) = (std::time::Duration::from_secs(60), IDLE);
        let shell = Arc::new("/bin/sh".to_string());
        let session = tokio::spawn(serve_session(g_rd, g_wr, shell, idle, write, None));
        let (mut rd, mut wr) = split(host);
        let req = serde_json::json!({ "verb": "exec", "cmd": "echo hi" });
        frame::write_frame(&mut wr, frame::FRAME_REQUEST, &serde_json::to_vec(&req).unwrap())
            .await
            .unwrap();
        assert_eq!(collect(&mut rd).await.exit_code, Some(0));
        tokio::time::sleep(IDLE / 3).await;
        assert!(!session.is_finished(), "closed before the client did");
        let start = std::time::Instant::now();
        if client_closes {
            wr.shutdown().await.unwrap();
        }
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), session).await;
        assert!(done.is_ok(), "the session outlived a client that never closes");
        assert_eq!(client_closes, start.elapsed() < IDLE / 3);
    }
}
