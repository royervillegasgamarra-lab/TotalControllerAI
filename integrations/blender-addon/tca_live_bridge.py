bl_info = {
    "name": "TotalControllerAI Live Bridge",
    "author": "TotalControllerAI",
    "version": (4, 0, 0),
    "blender": (4, 0, 0),
    "location": "Runs in the background",
    "description": "Lets the TotalControllerAI engine work in this Blender session: local only, with a private token, a copy of unsaved work, undo and cancellation.",
    "category": "3D View",
}

import ctypes
import glob
import hashlib
import hmac
import json
import os
import queue
import secrets
import socket
import struct
import threading
import time
import types

import bpy

# Not 9876: other Blender bridges, the official one among them, use that.
TCA_PORT = int(os.environ.get("TCA_BLENDER_PORT", "9877"))
_SERVER_SOCK = None
_SERVER_THREAD = None
_RUNNING = False

# Private per-user folder: the access token and the scene backups live here.
TCA_HOME = os.environ.get("TCA_BLENDER_HOME") or os.path.join(os.path.expanduser("~"), ".totalcontrollerai")
TCA_HOME = os.path.normpath(TCA_HOME)
TOKEN_FILE = os.path.join(TCA_HOME, f"blender-live-{TCA_PORT}.token")
BACKUP_DIR = os.path.join(TCA_HOME, "blender-backups")
MAX_BACKUPS = 10
MAX_MESSAGE_BYTES = 32 * 1024 * 1024
MAX_WAIT_S = 10.0
KEPT_JOBS = 20
PROTOCOL = 4
_TOKEN = None


def _backup_scene():
    """Saves a copy of the open scene when it holds work that exists nowhere on disk.

    Raises when the copy cannot be written, so nothing touches the scene without a way back.
    """
    if bpy.data.filepath and not bpy.data.is_dirty:
        return None
    os.makedirs(BACKUP_DIR, exist_ok=True)
    name = os.path.splitext(os.path.basename(bpy.data.filepath))[0] or "unsaved"
    stamp = time.strftime("%Y%m%d-%H%M%S") + f"-{time.time_ns() % 1_000_000_000:09d}"
    path = os.path.join(BACKUP_DIR, f"{stamp}-{name}.blend")
    bpy.ops.wm.save_as_mainfile(filepath=path, copy=True)
    if not os.path.isfile(path):
        raise RuntimeError("the scene has unsaved work and its backup could not be written")
    _prune_backups()
    return path


def _prune_backups():
    """Keeps the newest copies and, for a week, the first one of every hour and file: a run of
    many scripts must not push out the copy of what the user had before them."""
    found = sorted(glob.glob(os.path.join(glob.escape(BACKUP_DIR), "*.blend")))
    week_ago = time.time() - 7 * 86400
    hours = set()
    for path in found[:-MAX_BACKUPS]:
        name = os.path.basename(path)
        # "YYYYmmdd-HHMMSS-nnnnnnnnn-<file>.blend"
        group = (name[:11], name[26:])
        try:
            if group not in hours and os.path.getmtime(path) > week_ago:
                hours.add(group)
            else:
                os.remove(path)
        except OSError:
            pass


class Stopped(BaseException):
    """Raised inside a script to stop it. Not an Exception, so that the script cannot swallow it
    by accident."""


def _runtime(sources):
    """Helpers and views that the engine sends, loaded once per version."""
    key = hashlib.sha256("\0".join(sources).encode()).hexdigest()
    kept = _runtime.kept
    if kept is None or kept[0] != key:
        dsl, view = types.ModuleType("tca_dsl"), types.ModuleType("tca_view")
        exec(compile(sources[0], "tca_dsl.py", "exec"), dsl.__dict__)
        exec(compile(sources[1], "tca_view.py", "exec"), view.__dict__)
        kept = _runtime.kept = (key, dsl, view)
    return kept[1], kept[2]


_runtime.kept = None


def _fingerprint():
    """Enough to know whether the scene is back as it was."""
    out = []
    for obj in bpy.context.scene.objects:
        size = len(obj.data.vertices) if obj.type == "MESH" else 0
        place = tuple(round(v, 5) for row in obj.matrix_world for v in row)
        step = max(1, size // 500)
        mark = sum(round(obj.data.vertices[i].co.length_squared, 5) for i in range(0, size, step)) if size else 0
        out.append((obj.name, obj.type, size, place, round(mark, 3), len(obj.modifiers)))
    return sorted(out)


def _window():
    windows = bpy.context.window_manager.windows
    return bpy.context.temp_override(window=windows[0]) if len(windows) else None


def _undo_push(label):
    """Marks a step for Ctrl+Z. False where Blender has no undo, as without a window."""
    over = _window()
    if over is None:
        return False
    with over:
        try:
            return "FINISHED" in bpy.ops.ed.undo_push(message=label)
        except RuntimeError:
            return False


class _Job:
    """One request, followed by its id. The network threads read it; only the main thread runs it."""

    def __init__(self, job_id, cfg):
        self.id, self.cfg = job_id, cfg
        self.state = "queued"
        self.label, self.count = "En espera", None
        self.result = {"ok": False, "live": True, "executed": False, "blenderVersion": bpy.app.version_string}
        self.changed = threading.Condition()
        self.cancelled = False
        self.in_step = False
        self.steps = None

    def tell(self, **values):
        with self.changed:
            for key, value in values.items():
                setattr(self, key, value)
            self.changed.notify_all()

    def view(self):
        out = {"ok": True, "jobId": self.id, "state": self.state, "label": self.label, "count": self.count}
        if self.state == "done":
            out["result"] = self.result
        return out

    def cancel(self):
        with self.changed:
            if self.state == "done":
                return
            self.cancelled = True
            if self.in_step:
                # Also inside a long loop of the script, at its next instruction.
                ctypes.pythonapi.PyThreadState_SetAsyncExc(
                    ctypes.c_ulong(threading.main_thread().ident), ctypes.py_object(Stopped)
                )

    def advance(self):
        """One step, in the main thread. True while there is more to do."""
        try:
            if self.cancelled:
                raise Stopped
            if self.steps is None:
                self.tell(state="running")
                self.steps = self._prepare()
            with self.changed:
                self.in_step = True
            try:
                label, count = next(self.steps)
            finally:
                with self.changed:
                    self.in_step = False
            self.tell(label=label, count=count)
            return True
        except StopIteration:
            pass
        except Stopped:
            self._failed("Stopped at the request of the client")
            self.result["cancelled"] = True
        except Exception as exc:
            kept = _runtime.kept
            self._failed(kept[2].describe_error(exc) if kept else f"{type(exc).__name__}: {exc}")
        if self.result["executed"]:
            _undo_push("TotalControllerAI")
        # The configuration carries the sources: no need to keep them.
        self.steps, self.cfg = None, {}
        self.tell(state="done")
        return False

    def _prepare(self):
        cfg, res = self.cfg, self.result
        self.before, self.undo, self.loaded = None, False, False
        dsl, view = _runtime(cfg["runtime"])
        base = cfg.get("baseBlend")
        if base or (cfg.get("script") or "").strip():
            self.previous = bpy.data.filepath
            res["sceneBackup"] = _backup_scene()
            self.before = _fingerprint()
            self.undo = _undo_push("Before TotalControllerAI")
        if base:
            yield "Abriendo el modelo", None
            self.loaded = True
            bpy.ops.wm.open_mainfile(filepath=base, load_ui=False)
        cfg["viewport"] = cfg.get("viewport", True)
        cfg["compareKey"] = bpy.data.filepath or "live"
        # Only the first time: afterwards the angle belongs to the user.
        cfg["firstLook"] = not _Job.framed
        _Job.framed = True
        yield from view.run_job(cfg, res, dsl.__dict__)

    framed = False

    def _failed(self, why):
        """A script that breaks half way must not leave half a change."""
        res = self.result
        res["ok"], res["error"] = False, why
        if not (res["executed"] or self.steps and self.loaded) or self.cfg.get("onError") == "keep":
            return
        try:
            if self.loaded:
                back = res.get("sceneBackup") or self.previous
                if back:
                    bpy.ops.wm.open_mainfile(filepath=back, load_ui=False)
                else:
                    bpy.ops.wm.read_homefile(load_ui=False)
            elif self.undo:
                # The change becomes a step of its own, and then it is undone.
                _undo_push("TotalControllerAI, unfinished")
                with _window():
                    bpy.ops.ed.undo()
            res["restored"] = _fingerprint() == self.before
        except RuntimeError as exc:
            res["restored"] = False
            res["restoreError"] = str(exc)


_QUEUE = queue.Queue()
_JOBS = {}
_JOBS_LOCK = threading.Lock()
_CURRENT = None


def _process_queue():
    """Runs one step each time, so that Blender can draw and attend to the user in between."""
    global _CURRENT
    if _CURRENT is None:
        try:
            _CURRENT = _QUEUE.get_nowait()
        except queue.Empty:
            return 0.04 if _RUNNING else None
    try:
        more = _CURRENT.advance()
    except Stopped:
        # It arrived just when the step was ending.
        more = True
    if not more:
        _CURRENT = None
    return 0.001 if _RUNNING else None


def _submit(msg):
    job_id = str(msg.get("jobId") or "")
    if not job_id:
        return {"ok": False, "error": "a job needs an id"}
    with _JOBS_LOCK:
        # The same id is the same job: a repeated message never runs the script twice.
        if job_id not in _JOBS:
            for old in [j for j in _JOBS.values() if j.state == "done"][: max(0, len(_JOBS) - KEPT_JOBS)]:
                del _JOBS[old.id]
            _JOBS[job_id] = _Job(job_id, msg["job"])
            _QUEUE.put(_JOBS[job_id])
        return _JOBS[job_id].view()


def _status(job, msg):
    """Answers when something changes with respect to what the client knows, or when time is up."""
    known = (msg.get("state"), msg.get("label"), msg.get("count"))
    until = time.monotonic() + min(max(float(msg.get("waitMs", 0)) / 1000.0, 0.0), MAX_WAIT_S)
    with job.changed:
        while (job.state, job.label, list(job.count) if job.count else None) == known:
            left = until - time.monotonic()
            if left <= 0:
                break
            job.changed.wait(left)
        return job.view()


def _answer(msg):
    if not hmac.compare_digest(str(msg.get("token", "")).encode(), (_TOKEN or secrets.token_hex(8)).encode()):
        return {"ok": False, "error": "invalid or missing access token"}
    op = msg.get("op")
    if op == "submit":
        return _submit(msg)
    job = _JOBS.get(str(msg.get("jobId") or ""))
    if job is None:
        return {"ok": False, "error": "unknown job"}
    if op == "cancel":
        job.cancel()
    elif op != "status":
        return {"ok": False, "error": f"unknown operation '{op}'"}
    return _status(job, msg)


def _recv_exact(conn, size):
    data = bytearray()
    while len(data) < size:
        chunk = conn.recv(min(1 << 20, size - len(data)))
        if not chunk:
            raise ConnectionError("the message was cut")
        data += chunk
    return bytes(data)


def _serve_connection(conn):
    """Messages carry their length in four bytes. The hello is the exception: a line without
    secrets, with which a client tells this addon from any other program on the port."""
    with conn:
        try:
            conn.settimeout(5.0)
            first = _recv_exact(conn, 1)
            if first == b"{":
                # All of it is read: closing with bytes pending can lose the reply.
                while not first.endswith(b"\n") and len(first) < 4096:
                    first += _recv_exact(conn, 1)
                conn.sendall((json.dumps({"ok": True, "tca": True, "protocol": PROTOCOL}) + "\n").encode())
                return
            size = struct.unpack(">I", first + _recv_exact(conn, 3))[0]
            if size > MAX_MESSAGE_BYTES:
                raise ValueError("message too large")
            reply = _answer(json.loads(_recv_exact(conn, size)))
        except Exception as exc:
            reply = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
        try:
            data = json.dumps(reply).encode()
            conn.sendall(struct.pack(">I", len(data)) + data)
        except OSError:
            pass


def _server_loop(srv):
    while _RUNNING:
        try:
            conn, _ = srv.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        # One thread each, so a long script never leaves the next client without an answer.
        threading.Thread(target=_serve_connection, args=(conn,), daemon=True).start()
    srv.close()


def _write_token():
    global _TOKEN
    os.makedirs(TCA_HOME, mode=0o700, exist_ok=True)
    _TOKEN = secrets.token_hex(32)
    tmp = f"{TOKEN_FILE}.{os.getpid()}.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="ascii") as f:
        f.write(_TOKEN)
    os.replace(tmp, TOKEN_FILE)


def register():
    global _RUNNING, _SERVER_SOCK, _SERVER_THREAD
    if _RUNNING:
        return
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    # On Windows SO_REUSEADDR lets two programs share a port, so requests could reach the wrong one.
    if hasattr(socket, "SO_EXCLUSIVEADDRUSE"):
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
    else:
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        srv.bind(("127.0.0.1", TCA_PORT))
        srv.listen(4)
        srv.settimeout(0.5)
        # Only after the port is ours: a second Blender must not replace the first one's token.
        _write_token()
    except OSError as exc:
        srv.close()
        print(f"[TotalControllerAI] Live bridge is off: port {TCA_PORT} is not available ({exc})")
        return
    _RUNNING = True
    _SERVER_SOCK = srv
    _SERVER_THREAD = threading.Thread(target=_server_loop, args=(srv,), daemon=True, name="tca-blender-live")
    _SERVER_THREAD.start()
    bpy.app.timers.register(_process_queue, first_interval=0.04, persistent=True)


def unregister():
    global _RUNNING
    was_running, _RUNNING = _RUNNING, False
    if not was_running:
        return
    # Token first: once the port is free another Blender may write its own.
    try:
        os.remove(TOKEN_FILE)
    except OSError:
        pass
    try:
        _SERVER_SOCK.close()
    except OSError:
        pass


if __name__ == "__main__":
    register()
