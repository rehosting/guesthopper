#!/usr/bin/env python3
"""Host-side SSH front door for the guest command channel.

The second front door (after telnet_gateway.py): runs OUTSIDE the guest (in the
penguin container) and bridges an SSH client to a vsock ``open-pty`` session on
the guest. Same idea as the telnet gateway -- a real interactive pty (job
control, echo, window resize, TUI apps) -- but terminated with SSH instead of
telnet, so the SSH client's pty request/window-change map onto our RESIZE frame.

The guest never runs sshd and holds no key material: SSH is terminated entirely
here, on the host side, and only the clean vsock frame protocol crosses into the
guest. The wire contract (frame types, handshake) is shared with guest_cmd.py.

File transfer works the same way: ``scp`` and ``sftp`` against this door are
served here by asyncssh's SFTP server, backed by the guest agent's ``fs`` verb
(guest_fs.py) rather than the local filesystem. The guest runs no sftp-server
and needs no ``scp`` binary; both modern scp (SFTP subsystem) and legacy
``scp -O`` (an ``scp -t/-f`` exec, which asyncssh also speaks) are handled.

Auth is OPEN (any username, no password/key), mirroring the telnet door and the
serial/telnet console it replaces: access is gated by being able to reach the
listener. penguin_run binds it on the container's network (0.0.0.0) but publishes
nothing to the host unless the run adds -p, so it answers on the container IP
like a real device. There is deliberately no key-auth path yet; if a keyed
lockdown is ever wanted, add an --authorized-keys arg and have begin_auth return
True with a validate_public_key implementation.

asyncssh provides the SSH protocol. It is imported lazily/guarded so this module
(and its frame codec, which is unit-tested) still imports on a host without
asyncssh; the SSH server itself needs it at run time.
"""

import argparse
import asyncio
import functools
import errno
import json
import os
import stat
import sys

from guest_cmd import (
    FRAME_ERROR,
    FRAME_EXIT,
    FRAME_PING,
    FRAME_RESIZE,
    FRAME_REQUEST,
    FRAME_STDERR,
    FRAME_STDIN,
    FRAME_STDIN_EOF,
    FRAME_STDOUT,
    MAX_FRAME_LEN,
    PING_INTERVAL_S,
    GuestCommandError,
    _parse_json,
    find_vsocket,
)
from guest_fs import FS_READ_LIMIT, GuestFs, GuestFsError

# SSH->guest inbound backpressure: when the queue of not-yet-forwarded client
# events reaches the high-water mark (the guest/vsock side has stalled and isn't
# draining) we pause reading the SSH channel, and resume once it drains below the
# low-water mark. This bounds gateway memory instead of buffering a flooding
# client without limit.
INBOUND_HIGH_WATER = 1024
INBOUND_LOW_WATER = 256

# SFTP protocol version offered to clients. v3 is what OpenSSH speaks (and all
# scp needs); the GuestSFTPServer below implements the v3 operation set.
SFTP_VERSION = 3

# Most reply data the gateway will hold for one SSH connection before it stops
# fetching more from the guest (see GuestSFTPServer._await_client). One
# maximum-size read's worth: a client keeping up never notices, and one that is
# not can cost at most about twice this.
REPLY_BACKLOG_MAX = FS_READ_LIMIT

# How long a file-transfer client may take nothing of what it has been sent
# before its transfer is dropped (its channel only, not the SSH connection). A client that is connected but frozen would
# otherwise pin its guest session for good: the gateway's keepalive PINGs keep
# that session alive on its behalf. Progress resets the clock, so a slow client
# is not affected, only a stopped one. 0 disables.
CLIENT_STALL_TIMEOUT_S = 120

# How often a read parked on backpressure rechecks the outbound backlog.
CLIENT_POLL_S = 0.05

try:
    import asyncssh
    from asyncssh.stream import SSHServerStreamSession
except ImportError:  # pragma: no cover - exercised only where asyncssh is absent
    asyncssh = None


# --- Frame codec over asyncio streams (mirrors guest_cmd.py's sync codec) ----

def encode_frame(ftype, payload=b""):
    """Serialize one frame: [type:u8][len:u32-be][payload]. Same wire format as
    guest_cmd.write_frame -- kept in lockstep so both clients interoperate."""
    if isinstance(payload, str):
        payload = payload.encode("utf-8")
    if len(payload) > MAX_FRAME_LEN:
        raise GuestCommandError(f"frame payload {len(payload)} exceeds {MAX_FRAME_LEN}")
    return bytes([ftype]) + len(payload).to_bytes(4, "big") + payload


async def write_frame(writer, ftype, payload=b""):
    writer.write(encode_frame(ftype, payload))
    await writer.drain()


async def read_frame(reader):
    """Read one frame from an asyncio StreamReader, or None at a clean EOF."""
    try:
        hdr = await reader.readexactly(5)
    except asyncio.IncompleteReadError:
        return None
    ftype = hdr[0]
    length = int.from_bytes(hdr[1:5], "big")
    if length > MAX_FRAME_LEN:
        raise GuestCommandError(f"frame payload {length} exceeds maximum {MAX_FRAME_LEN}")
    if length == 0:
        return ftype, b""
    try:
        payload = await reader.readexactly(length)
    except asyncio.IncompleteReadError as e:
        raise GuestCommandError("connection closed mid-frame") from e
    return ftype, payload


def open_pty_request(rows, cols):
    return json.dumps({"verb": "open-pty", "rows": rows, "cols": cols}).encode("utf-8")


def exec_request(command):
    return json.dumps({"verb": "exec", "cmd": command}).encode("utf-8")


def resize_payload(rows, cols):
    return json.dumps({"rows": rows, "cols": cols}).encode("utf-8")


def is_scp_command(command):
    """True if an SSH exec request is the remote half of a legacy ``scp -O``
    (``scp -t <dst>`` / ``scp -f <src>``), which the gateway serves itself."""
    return isinstance(command, str) and command.startswith("scp ")


# --- SSH glue (needs asyncssh; validation-pending -- no asyncssh/guest here) --
#
# Defined only when asyncssh is importable so this module loads for unit tests
# of the codec above on hosts without asyncssh.

if asyncssh is not None:

    class VsockShellSession(asyncssh.SSHServerSession):
        """One SSH session <-> one guest vsock pty (or exec) session.

        asyncssh drives the SSH side (pty request, data, window-change, EOF); we
        open the vsock session and shuttle bytes/frames between them. A periodic
        PING keeps the guest agent's idle timeout from tripping while the user
        sits at the prompt.
        """

        def __init__(self, uds_path, vsock_port, stall_timeout=CLIENT_STALL_TIMEOUT_S):
            self._uds_path = uds_path
            self._vsock_port = vsock_port
            self._stall_timeout = stall_timeout
            self._chan = None
            self._want_pty = False
            self._command = None            # set if the client requested `ssh host CMD`
            self._term_size = (80, 24)       # (cols, rows)
            self._reader = None
            self._writer = None
            # SSH-side events can arrive before the vsock is connected; queue them.
            self._inbound = asyncio.Queue()
            self._tasks = []
            self._reading_paused = False
            # Set == the SSH client is keeping up with guest output. asyncssh
            # clears it via pause_writing() when its outbound buffer to the client
            # fills, so _pump_outbound stops reading guest frames rather than
            # buffering without bound when the client stops reading.
            self._write_resumed = asyncio.Event()
            self._write_resumed.set()
            # Set once the client asks for file transfer (the sftp subsystem or
            # a legacy scp exec): asyncssh's own stream session then runs its
            # SFTP/scp server on this channel and every callback below is handed
            # to it instead of the pty/exec bridge.
            self._xfer = None
            # File-transfer counterpart of _write_resumed: clear while asyncssh's
            # outbound buffer to the client is full. The SFTP server waits on it
            # before fetching file data (see GuestSFTPServer.read).
            self._xfer_write_ok = asyncio.Event()
            self._xfer_write_ok.set()
            self._xfer_ended = False

        def _start_file_transfer(self):
            self._xfer = SSHServerStreamSession(
                None,
                lambda chan: GuestSFTPServer(
                    chan, self._uds_path, self._vsock_port, self._xfer_write_ok,
                    self._stall_timeout, self._drop_stalled_transfer),
                sftp_version=SFTP_VERSION,
                allow_scp=True,
            )
            self._xfer.connection_made(self._chan)

        def _end_file_transfer(self, exc):
            """Tell the SFTP/scp server its client is gone, once. Releases a
            read parked on backpressure and ends the server's request loop, so
            it gets on to its teardown (which closes the guest session)."""
            if self._xfer_ended:
                return
            self._xfer_ended = True
            self._xfer_write_ok.set()
            self._xfer.connection_lost(exc)

        def _drop_stalled_transfer(self):
            """Give up on a file-transfer client that has stopped taking data.

            Only this channel: an SSH connection can carry several (a shell and
            an scp multiplexed over one ControlMaster connection), and one
            wedged copy must not take the user's shell down with it.

            Closing the channel is not enough on its own. asyncssh finishes
            closing a channel only when the peer answers, and a frozen peer
            never will -- so the guest session would stay held. The transfer is
            therefore ended here, from our side, without waiting for that.
            abort() also discards the reply data still queued for the channel.
            """
            if self._chan is not None:
                self._chan.abort()
            self._end_file_transfer(None)

        # -- asyncssh callbacks --
        def connection_made(self, chan):
            self._chan = chan

        def subsystem_requested(self, subsystem):
            if subsystem != "sftp":
                return False
            self._start_file_transfer()
            return True

        def pty_requested(self, term_type, term_size, term_modes):
            self._want_pty = True
            cols, rows = term_size[0], term_size[1]
            self._term_size = (cols or 80, rows or 24)
            return True

        def shell_requested(self):
            return True

        def exec_requested(self, command):
            # With encoding=None (a binary channel) asyncssh delivers the exec
            # command as bytes; decode it for the JSON exec request. Lossy so a
            # non-UTF-8 command can't crash the session with a TypeError in
            # json.dumps.
            if isinstance(command, (bytes, bytearray)):
                command = bytes(command).decode("utf-8", "replace")
            if is_scp_command(command) and not self._want_pty:
                # Legacy `scp -O`: serve the scp protocol here rather than
                # running `scp` in the guest (which rarely has one).
                self._start_file_transfer()
                return True
            self._command = command
            return True

        def terminal_size_changed(self, width, height, pixwidth, pixheight):
            if self._xfer is not None:
                return
            self._enqueue(("resize", (height, width)))

        def data_received(self, data, datatype):
            if self._xfer is not None:
                self._xfer.data_received(data, datatype)
                return
            self._enqueue(("data", data))

        def eof_received(self):
            if self._xfer is not None:
                return self._xfer.eof_received()
            self._enqueue(("eof", None))
            return True  # keep the channel open to keep reading guest output

        def _enqueue(self, item):
            """Queue an SSH-side event, applying backpressure if we're behind."""
            self._inbound.put_nowait(item)
            if (not self._reading_paused
                    and self._chan is not None
                    and self._inbound.qsize() >= INBOUND_HIGH_WATER):
                try:
                    self._chan.pause_reading()
                    self._reading_paused = True
                except Exception:  # noqa: BLE001
                    pass

        def pause_writing(self):
            if self._xfer is not None:
                self._xfer_write_ok.clear()
                self._xfer.pause_writing()
                return
            # asyncssh's outbound buffer to the SSH client is full: stop pulling
            # guest output until it drains (resume_writing), so a client that
            # stops reading can't make us buffer guest output without bound.
            self._write_resumed.clear()

        def resume_writing(self):
            if self._xfer is not None:
                self._xfer_write_ok.set()
                self._xfer.resume_writing()
                return
            self._write_resumed.set()

        def session_started(self):
            if self._xfer is not None:
                self._xfer.session_started()
                return
            self._tasks.append(asyncio.ensure_future(self._run()))

        def connection_lost(self, exc):
            if self._xfer is not None:
                self._end_file_transfer(exc)
                return
            for t in self._tasks:
                t.cancel()
            # Closing the vsock writer makes the guest see read-EOF and hang up
            # the pty shell -- an SSH disconnect thus tears down the guest shell.
            if self._writer is not None:
                try:
                    self._writer.close()
                except Exception:  # noqa: BLE001
                    pass

        # -- bridge --
        async def _run(self):
            try:
                self._reader, self._writer = await asyncio.open_unix_connection(self._uds_path)
            except OSError as e:
                self._chan.write(f"ssh_gateway: cannot reach guest vsock: {e}\r\n".encode())
                self._chan.exit(1)
                return

            # vhost hybrid handshake, then request a pty shell (or exec).
            self._writer.write(f"CONNECT {self._vsock_port}\n".encode())
            await self._writer.drain()
            line = (await self._reader.readline()).strip()
            if line != f"OK {self._vsock_port}".encode():
                self._chan.write(b"ssh_gateway: vsock handshake failed\r\n")
                self._chan.exit(1)
                return

            if self._command is not None and not self._want_pty:
                await write_frame(self._writer, FRAME_REQUEST, exec_request(self._command))
            else:
                cols, rows = self._term_size
                await write_frame(self._writer, FRAME_REQUEST, open_pty_request(rows, cols))

            self._tasks.append(asyncio.ensure_future(self._pump_inbound()))
            self._tasks.append(asyncio.ensure_future(self._keepalive()))
            try:
                await self._pump_outbound()
            finally:
                # The guest session ended: stop the sibling pumps and close the
                # vsock now, rather than leaking them (a keepalive PINGing a dead
                # guest, an open vsock socket) until the SSH channel closes.
                current = asyncio.current_task()
                for t in self._tasks:
                    if t is not current:
                        t.cancel()
                if self._writer is not None:
                    try:
                        self._writer.close()
                    except Exception:  # noqa: BLE001
                        pass

        async def _pump_inbound(self):
            """SSH -> guest: stdin, window resize, EOF."""
            while True:
                kind, val = await self._inbound.get()
                if (self._reading_paused
                        and self._inbound.qsize() <= INBOUND_LOW_WATER):
                    try:
                        self._chan.resume_reading()
                        self._reading_paused = False
                    except Exception:  # noqa: BLE001
                        pass
                try:
                    if kind == "data":
                        await write_frame(self._writer, FRAME_STDIN, val)
                    elif kind == "resize":
                        rows, cols = val
                        await write_frame(self._writer, FRAME_RESIZE, resize_payload(rows, cols))
                    elif kind == "eof":
                        await write_frame(self._writer, FRAME_STDIN_EOF)
                except (OSError, ConnectionError):
                    break

        async def _keepalive(self):
            """Send a PING every PING_INTERVAL_S so the guest agent's idle timeout
            never trips while the session is live but quiet."""
            while True:
                await asyncio.sleep(PING_INTERVAL_S)
                try:
                    await write_frame(self._writer, FRAME_PING)
                except (OSError, ConnectionError):
                    break

        async def _pump_outbound(self):
            """guest -> SSH: stream stdout/stderr, propagate EXIT/ERROR."""
            try:
                while True:
                    # If the SSH client has stopped reading (asyncssh's write
                    # buffer is full), wait rather than pulling more guest output
                    # into an unbounded buffer.
                    if not self._write_resumed.is_set():
                        await self._write_resumed.wait()
                    frame = await read_frame(self._reader)
                    if frame is None:
                        break
                    ftype, payload = frame
                    if ftype == FRAME_STDOUT:
                        self._chan.write(payload)
                    elif ftype == FRAME_STDERR:
                        # A pty has a single tty stream, so fold stderr into it;
                        # for an exec (non-pty) session keep it on the SSH stderr
                        # stream so `ssh host cmd 2>err` separates correctly.
                        if self._want_pty:
                            self._chan.write(payload)
                        else:
                            self._chan.write_stderr(payload)
                    elif ftype == FRAME_EXIT:
                        # _parse_json (not raw json.loads) so a malformed EXIT
                        # from a buggy guest raises GuestCommandError -- caught
                        # below -- instead of an unhandled ValueError/AttributeError
                        # that would kill this task and leak the siblings.
                        code = _parse_json(payload or b"{}").get("code", 0)
                        self._chan.exit(code if isinstance(code, int) else 0)
                        return
                    elif ftype == FRAME_ERROR:
                        msg = _parse_json(payload or b"{}").get("message", "")
                        self._chan.write(f"\r\nssh_gateway: guest agent error: {msg}\r\n".encode())
                        self._chan.exit(1)
                        return
                    # Unknown frame types ignored for forward compatibility.
            except (GuestCommandError, OSError, ConnectionError) as e:
                try:
                    self._chan.write(f"\r\nssh_gateway: {e}\r\n".encode())
                except Exception:  # noqa: BLE001
                    pass
            # The session broke off before the guest reported a status, so the
            # command may be half done. ssh itself uses 255 for a lost connection.
            self._chan.exit(255)

    def _guest_op(fn):
        """Turn a guest file-operation failure into the SFTP status the client
        should see. Without this asyncssh would report every one as a bare
        connection-level failure."""

        @functools.wraps(fn)
        async def wrapper(*args, **kwargs):
            try:
                return await fn(*args, **kwargs)
            except GuestCommandError as e:
                raise _sftp_error(e) from None

        return wrapper

    def _sftp_error(exc):
        kind = exc.kind if isinstance(exc, GuestFsError) else "fail"
        cls = {
            "noent": asyncssh.SFTPNoSuchFile,
            "perm": asyncssh.SFTPPermissionDenied,
            "unsupported": asyncssh.SFTPOpUnsupported,
        }.get(kind, asyncssh.SFTPFailure)
        return cls(str(exc))

    def _filetype(mode):
        for test, ftype in (
            (stat.S_ISREG, asyncssh.FILEXFER_TYPE_REGULAR),
            (stat.S_ISDIR, asyncssh.FILEXFER_TYPE_DIRECTORY),
            (stat.S_ISLNK, asyncssh.FILEXFER_TYPE_SYMLINK),
            (stat.S_ISSOCK, asyncssh.FILEXFER_TYPE_SOCKET),
            (stat.S_ISCHR, asyncssh.FILEXFER_TYPE_CHAR_DEVICE),
            (stat.S_ISBLK, asyncssh.FILEXFER_TYPE_BLOCK_DEVICE),
            (stat.S_ISFIFO, asyncssh.FILEXFER_TYPE_FIFO),
        ):
            if test(mode):
                return ftype
        return asyncssh.FILEXFER_TYPE_UNKNOWN

    def _u32(value):
        """Clamp a guest value into an SFTP v3 uint32 field.

        The protocol has no room for a time before 1970 or after 2106, and
        asyncssh raises while encoding one -- which fails not just that file's
        stat but the listing of the whole directory it sits in.
        """
        return None if value is None else min(max(int(value), 0), 0xFFFFFFFF)

    def _to_sftp_attrs(attrs):
        """Guest stat dict (files.rs `attrs`) -> asyncssh SFTPAttrs."""
        if not attrs:
            return asyncssh.SFTPAttrs()
        mode = attrs.get("mode", 0)
        return asyncssh.SFTPAttrs(
            type=_filetype(mode),
            size=attrs.get("size"),
            uid=_u32(attrs.get("uid")),
            gid=_u32(attrs.get("gid")),
            permissions=mode,
            atime=_u32(attrs.get("atime")),
            mtime=_u32(attrs.get("mtime")),
            nlink=attrs.get("nlink"),
        )

    def _to_vfs_attrs(v):
        """Guest statvfs dict (files.rs `statvfs_json`) -> asyncssh SFTPVFSAttrs."""
        return asyncssh.SFTPVFSAttrs(
            v["bsize"], v["frsize"], v["blocks"], v["bfree"], v["bavail"],
            v["files"], v["ffree"], v["favail"], v.get("fsid", 0), v["flag"], v["namemax"])

    def _setstat_fields(attrs):
        """The subset of an SFTPAttrs the guest can apply (absent ones None)."""
        return dict(size=attrs.size, uid=attrs.uid, gid=attrs.gid,
                    mode=attrs.permissions, atime=attrs.atime, mtime=attrs.mtime)

    # Past the end of any range an SFTP client can name (offset + length, both
    # uint64), so the one reported run of data always covers the whole request.
    _NO_HOLE = 1 << 65

    class _GuestFile:
        """An open guest file, identified by the agent's handle for it."""

        def __init__(self, handle):
            self.handle = handle

        def seek(self, offset, whence=os.SEEK_SET):
            """Answer asyncssh's sparse-file probe, which bypasses the server.

            asyncssh's own SFTP client asks an asyncssh server which ranges of
            a file hold data (``ranges@asyncssh.com``) before every download,
            and the server answers by calling ``seek(SEEK_DATA / SEEK_HOLE)``
            on the open file object directly instead of through an SFTPServer
            method. Report the file as one run of data with no holes: the
            client then reads the whole range, exactly as it does against a
            server without the extension. (Real holes are simply read as the
            zeroes they are.)
            """
            if whence == os.SEEK_DATA:
                return offset
            if whence == os.SEEK_HOLE:
                return _NO_HOLE
            raise OSError(errno.EINVAL, "guest files are addressed by offset")

    class GuestSFTPServer(asyncssh.SFTPServer):
        """asyncssh SFTP server whose filesystem is the *guest's*, reached over
        one vsock ``fs`` session (opened on first use, closed in exit())."""

        def __init__(self, chan, uds_path, vsock_port, write_ok=None,
                     stall_timeout=CLIENT_STALL_TIMEOUT_S, drop_client=None):
            super().__init__(chan)
            self._uds_path = uds_path
            self._vsock_port = vsock_port
            self._stall_timeout = stall_timeout
            # Called to give up on a stalled client (the owning session's
            # _drop_stalled_transfer); by default just abort the channel.
            self._drop_client = drop_client or chan.abort
            # Set while the SSH client is keeping up with what we send it (the
            # owning session clears it on pause_writing). None: never wait.
            self._write_ok = write_ok
            self._fs = None
            self._fs_lock = asyncio.Lock()

        async def _guest(self):
            async with self._fs_lock:
                if self._fs is None:
                    self._fs = await GuestFs.connect(self._uds_path, self._vsock_port)
                return self._fs

        # `ls -l` owner/group columns: the ids are the guest's, so resolving
        # them against this (host/container) passwd database would be wrong.
        def format_user(self, uid):
            return "" if uid is None else str(uid)

        def format_group(self, gid):
            return "" if gid is None else str(gid)

        def _reply_backlog(self):
            """Reply data this process is still holding for the client, as
            ``(channel, transport)`` byte counts.

            ``channel`` is asyncssh's per-channel buffer: data beyond the
            client's SSH window. ``transport`` is the connection's socket write
            buffer: data within the window that the kernel has not accepted
            yet. The second is shared by every channel on the connection.

            Not counted: packets asyncssh defers while a key re-exchange is in
            progress. A rekey lasts milliseconds, so that is a read or two.
            """
            chan = self.channel
            # asyncssh exposes no handle on its transport, and ignores the
            # transport's own pause_writing, so look at the buffer directly.
            # test_scp_e2e's large-window test fails if this ever stops working.
            transport = getattr(chan.get_connection(), "_transport", None)
            return (chan.get_write_buffer_size(),
                    transport.get_write_buffer_size() if transport is not None else 0)

        async def _await_client(self):
            """Hold a read until the client has taken what it was already sent.

            asyncssh's SFTP server queues each reply without waiting for the
            client to take it, and a read turns a few-byte request into
            megabytes of reply: a client that pipelines reads and then stops
            reading would have this process hold all of it. Requests are served
            one at a time, so waiting here also stops further ones being read.

            Two things have to be watched. asyncssh's own flow control
            (pause_writing, mirrored in _write_ok) covers data beyond the
            client's SSH window -- but the client chooses that window, and a
            huge one sends everything straight to the socket buffer, which
            asyncssh does not police. So the amount actually held is checked
            too. The socket buffer belongs to the whole connection, so another
            channel's output can make a read wait here; that is intended, since
            the memory being bounded is the connection's.

            A client that takes nothing for _stall_timeout is dropped, so that
            its guest session is released rather than held for as long as it
            cares to stay connected. "Takes something" means either buffer was
            smaller than at the previous look -- not a new all-time low, which
            other traffic on the connection could keep out of reach.
            """
            loop = asyncio.get_running_loop()
            previous = deadline = None
            while True:
                # Also how a wait ends when the connection is lost. Don't fetch
                # data for a client that is gone -- nor for each request it left
                # queued behind this one, which would keep the guest session
                # busy (and its slot held) long after the disconnect.
                if self.channel.is_closing():
                    raise asyncssh.SFTPConnectionLost("client disconnected")
                held = self._reply_backlog()
                paused = self._write_ok is not None and not self._write_ok.is_set()
                if not paused and sum(held) <= REPLY_BACKLOG_MAX:
                    return
                now = loop.time()
                if previous is None or held[0] < previous[0] or held[1] < previous[1]:
                    deadline = now + self._stall_timeout  # progress: restart the clock
                elif self._stall_timeout and now >= deadline:
                    print(f"ssh_gateway: file-transfer client took no data for "
                          f"{self._stall_timeout}s; dropping the transfer", file=sys.stderr)
                    self._drop_client()
                    raise asyncssh.SFTPConnectionLost("client stopped reading")
                previous = held
                await asyncio.sleep(CLIENT_POLL_S)

        @_guest_op
        async def open(self, path, pflags, attrs):
            fs = await self._guest()
            handle = await fs.open(
                path,
                read=bool(pflags & asyncssh.FXF_READ),
                write=bool(pflags & asyncssh.FXF_WRITE),
                append=bool(pflags & asyncssh.FXF_APPEND),
                create=bool(pflags & asyncssh.FXF_CREAT),
                trunc=bool(pflags & asyncssh.FXF_TRUNC),
                excl=bool(pflags & asyncssh.FXF_EXCL),
                mode=attrs.permissions,
            )
            return _GuestFile(handle)

        async def close(self, file_obj):
            try:
                await (await self._guest()).close_handle(file_obj.handle)
            except GuestFsError as e:
                raise _sftp_error(e) from None
            except GuestCommandError:
                # The guest session is already gone, and its handles with it:
                # nothing left to close. Must not raise -- asyncssh closes any
                # open files during teardown, before it calls exit(), and an
                # error here would skip that and the channel close.
                pass

        @_guest_op
        async def read(self, file_obj, offset, size):
            # The client picks `size` (any u32) and asyncssh passes it through
            # unchecked; the data is buffered whole, so cap it. SFTP readers
            # treat a short read as "ask again", and well-behaved ones never
            # exceed the limit we advertise anyway.
            size = min(size, FS_READ_LIMIT)
            await self._await_client()
            return await (await self._guest()).read(file_obj.handle, offset, size)

        @_guest_op
        async def write(self, file_obj, offset, data):
            await (await self._guest()).write(file_obj.handle, offset, data)
            return len(data)

        @_guest_op
        async def stat(self, path):
            return _to_sftp_attrs(await (await self._guest()).stat(path))

        @_guest_op
        async def lstat(self, path):
            return _to_sftp_attrs(await (await self._guest()).stat(path, follow=False))

        @_guest_op
        async def fstat(self, file_obj):
            return _to_sftp_attrs(await (await self._guest()).fstat(file_obj.handle))

        @_guest_op
        async def setstat(self, path, attrs):
            await (await self._guest()).setstat(path, **_setstat_fields(attrs))

        @_guest_op
        async def lsetstat(self, path, attrs):
            await (await self._guest()).setstat(path, follow=False, **_setstat_fields(attrs))

        @_guest_op
        async def fsetstat(self, file_obj, attrs):
            await (await self._guest()).setstat(handle=file_obj.handle, **_setstat_fields(attrs))

        async def scandir(self, path):
            try:
                fs = await self._guest()
                for name in (b".", b".."):
                    attrs = await fs.stat(path + b"/" + name, follow=False)
                    yield asyncssh.SFTPName(name, attrs=_to_sftp_attrs(attrs))
                async for name, attrs in fs.scandir(path):
                    # A directory entry is a single component. Anything else
                    # could only come from a misbehaving guest agent, and a
                    # client that trusted it (`../x`) would write outside the
                    # directory it is downloading into.
                    if not name or b"/" in name or name in (b".", b".."):
                        continue
                    yield asyncssh.SFTPName(name, attrs=_to_sftp_attrs(attrs))
            except GuestCommandError as e:
                raise _sftp_error(e) from None

        @_guest_op
        async def remove(self, path):
            await (await self._guest()).remove(path)

        @_guest_op
        async def mkdir(self, path, attrs):
            await (await self._guest()).mkdir(path, mode=attrs.permissions)

        @_guest_op
        async def rmdir(self, path):
            await (await self._guest()).rmdir(path)

        @_guest_op
        async def realpath(self, path):
            return await (await self._guest()).realpath(path or b".")

        @_guest_op
        async def rename(self, oldpath, newpath):
            await (await self._guest()).rename(oldpath, newpath)

        @_guest_op
        async def posix_rename(self, oldpath, newpath):
            await (await self._guest()).rename(oldpath, newpath, replace=True)

        @_guest_op
        async def readlink(self, path):
            return await (await self._guest()).readlink(path)

        @_guest_op
        async def symlink(self, oldpath, newpath):
            await (await self._guest()).symlink(oldpath, newpath)

        @_guest_op
        async def link(self, oldpath, newpath):
            await (await self._guest()).link(oldpath, newpath)

        @_guest_op
        async def statvfs(self, path):
            return _to_vfs_attrs(await (await self._guest()).statvfs(path))

        @_guest_op
        async def fstatvfs(self, file_obj):
            # By handle: the path it was opened with may since have been
            # renamed, removed, or replaced by something on another filesystem.
            return _to_vfs_attrs(await (await self._guest()).fstatvfs(file_obj.handle))

        @_guest_op
        async def fsync(self, file_obj):
            await (await self._guest()).fsync(file_obj.handle)

        async def exit(self):
            # End of the SFTP/scp session: drop the vsock fs session so the
            # guest closes its handles and frees the session slot.
            async with self._fs_lock:
                fs, self._fs = self._fs, None
            if fs is not None:
                await fs.close()
            # asyncssh's SFTP server just closes the channel when the client is
            # done, with no exit status -- which OpenSSH's scp (it runs `ssh -s
            # sftp` underneath and checks how it exited) reports as a failed
            # copy even though every byte arrived. Report a clean exit, as
            # sshd does for sftp-server. (The legacy scp path sets its own.)
            if self.channel.get_subsystem() == "sftp":
                self.channel.exit(0)

    class _GatewayServer(asyncssh.SSHServer):
        def __init__(self, uds_path, vsock_port, stall_timeout=CLIENT_STALL_TIMEOUT_S):
            self._uds_path = uds_path
            self._vsock_port = vsock_port
            self._stall_timeout = stall_timeout

        def begin_auth(self, username):
            # Returning False means "no authentication required" for this user --
            # mirrors the telnet door's open, reachability-gated access model.
            return False

        def session_requested(self):
            return VsockShellSession(self._uds_path, self._vsock_port, self._stall_timeout)

    async def _serve(listen_host, listen_port, uds_path, vsock_port, host_keys,
                     stall_timeout=CLIENT_STALL_TIMEOUT_S):
        await asyncssh.create_server(
            lambda: _GatewayServer(uds_path, vsock_port, stall_timeout),
            listen_host,
            listen_port,
            server_host_keys=host_keys,
            # Binary channels: the pty stream carries arbitrary bytes, not text.
            encoding=None,
        )
        print(
            f"ssh_gateway: listening on {listen_host}:{listen_port} -> "
            f"vsock {uds_path} port {vsock_port}",
            file=sys.stderr,
        )
        await asyncio.Event().wait()  # serve forever

    def _load_host_keys(path):
        if path:
            return [asyncssh.read_private_key(path)]
        # Ephemeral per-process host key. Clients reaching a fresh run get a
        # host-key-changed prompt; fine for a dev console reached via docker exec
        # (use StrictHostKeyChecking=no / UserKnownHostsFile=/dev/null).
        return [asyncssh.generate_private_key("ssh-ed25519")]


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Bridge an SSH client (shell, exec, scp, sftp) to the guest "
        "command channel."
    )
    parser.add_argument("--listen-host", default="127.0.0.1",
                        help="Address to serve SSH on (default 127.0.0.1).")
    parser.add_argument("--listen-port", type=int, default=2222,
                        help="TCP port to serve SSH on (default 2222).")
    parser.add_argument("--socket", default=None,
                        help="Unix socket made by vhost-device-vsock. Defaults to "
                        "searching /tmp for 'vsocket'.")
    parser.add_argument("--port", type=int, default=12341234,
                        help="Vsock port to connect to (default 12341234).")
    parser.add_argument("--host-key", default=None,
                        help="Path to an SSH host private key. Default: ephemeral.")
    parser.add_argument("--client-stall-timeout", type=float, default=CLIENT_STALL_TIMEOUT_S,
                        help="Drop a file transfer whose client takes none of the "
                        "data sent to it for this many seconds, releasing its guest "
                        f"session (default {CLIENT_STALL_TIMEOUT_S}; 0 disables).")
    args = parser.parse_args(argv)

    if asyncssh is None:
        print("ssh_gateway: asyncssh is not installed", file=sys.stderr)
        return 1

    try:
        uds_path = args.socket if args.socket is not None else find_vsocket()
    except GuestCommandError as e:
        print(f"ssh_gateway: {e}", file=sys.stderr)
        return 1

    host_keys = _load_host_keys(args.host_key)
    try:
        asyncio.run(_serve(args.listen_host, args.listen_port, uds_path, args.port, host_keys,
                           max(args.client_stall_timeout, 0)))
    except KeyboardInterrupt:
        return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
