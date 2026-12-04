"""Hardened NDJSON v3 stdio Python worker bundled directly into the arah-agent Rust binary.

Runs inside ANY target Python 3.12+ virtual environment (core, ../arah/.venv,
../demotic/.venv, ../openrose/.venv, boltz/chai/protenix, or remote SSH/RunPod):
- Duplicates fd 1 into a private `_proto_fd` before user code executes so raw
  C/CUDA/PyTorch/print writes to fd 1/2 NEVER corrupt JSON protocol framing.
- Redirects OS fds 1 & 2 into pipes drained by background pump threads with unique
  drain fence markers so every byte of output arrives cleanly before the response frame.
- Masks SIGINT during frame writes on POSIX so interrupts never emit partial frames.
- Keeps persistent `__main__` variables, live PyTorch/Arah/Demotic objects, and
  verifier sealing tokens resident in OS worker memory across calls.
"""

from __future__ import annotations

import ast
from collections.abc import Mapping
import contextvars
import importlib
import io
import json
import math
import os
import signal
import sys
import threading
import traceback
from typing import Any
import uuid

PROTOCOL_VERSION = 3
_DRAIN_PREFIX = "\x1e__ARAH_DRAIN__:"
_DRAIN_SUFFIX = "__\x1e\n"
_CURRENT_CELL: contextvars.ContextVar[str] = contextvars.ContextVar("arah_cell_id", default="")


class _WorkerServer:
    def __init__(self) -> None:
        self._proto_fd = os.dup(1)
        self._send_lock = threading.Lock()
        self._stdout_chunks: list[str] = []
        self._stderr_chunks: list[str] = []
        self._capture_lock = threading.Lock()
        self._drain_events: dict[str, threading.Event] = {}
        self._namespace: dict[str, Any] = {
            "__name__": "__main__",
            "__tape__": {},
        }
        self._stop = False
        self._setup_stdio_isolation()

    def _setup_stdio_isolation(self) -> None:
        self._in_fd = os.dup(0)
        devnull = os.open(os.devnull, os.O_RDONLY)
        os.dup2(devnull, 0)
        os.close(devnull)
        self._in_stream = os.fdopen(self._in_fd, "r", encoding="utf-8", errors="replace")

        self._out_r, self._out_w = os.pipe()
        self._err_r, self._err_w = os.pipe()
        os.dup2(self._out_w, 1)
        os.dup2(self._err_w, 2)
        sys.stdout = io.TextIOWrapper(
            os.fdopen(os.dup(1), "wb", buffering=0),
            encoding="utf-8",
            errors="replace",
            line_buffering=True,
        )
        sys.stderr = io.TextIOWrapper(
            os.fdopen(os.dup(2), "wb", buffering=0),
            encoding="utf-8",
            errors="replace",
            line_buffering=True,
        )
        threading.Thread(target=self._pump_pipe, args=(self._out_r, "stdout"), daemon=True).start()
        threading.Thread(target=self._pump_pipe, args=(self._err_r, "stderr"), daemon=True).start()

    def _pump_pipe(self, read_fd: int, channel: str) -> None:
        buf = ""
        while True:
            try:
                chunk = os.read(read_fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk.decode("utf-8", errors="replace")
            while _DRAIN_PREFIX in buf:
                idx = buf.index(_DRAIN_PREFIX)
                end = buf.find(_DRAIN_SUFFIX, idx)
                if end < 0:
                    break
                before = buf[:idx]
                token = buf[idx + len(_DRAIN_PREFIX) : end]
                buf = buf[end + len(_DRAIN_SUFFIX) :]
                if before:
                    self._append_capture(channel, before)
                ev = self._drain_events.get(token)
                if ev is not None:
                    ev.set()
            if _DRAIN_PREFIX not in buf and buf:
                self._append_capture(channel, buf)
                buf = ""
        if buf:
            self._append_capture(channel, buf)

    def _append_capture(self, channel: str, text: str) -> None:
        with self._capture_lock:
            if channel == "stdout":
                self._stdout_chunks.append(text)
            else:
                self._stderr_chunks.append(text)

    def _flush_and_collect(self) -> tuple[str, str]:
        sys.stdout.flush()
        sys.stderr.flush()
        tok_out = f"out_{uuid.uuid4().hex}"
        tok_err = f"err_{uuid.uuid4().hex}"
        ev_out = threading.Event()
        ev_err = threading.Event()
        self._drain_events[tok_out] = ev_out
        self._drain_events[tok_err] = ev_err
        try:
            os.write(1, f"{_DRAIN_PREFIX}{tok_out}{_DRAIN_SUFFIX}".encode("utf-8"))
            os.write(2, f"{_DRAIN_PREFIX}{tok_err}{_DRAIN_SUFFIX}".encode("utf-8"))
            ev_out.wait(timeout=2.0)
            ev_err.wait(timeout=2.0)
        finally:
            self._drain_events.pop(tok_out, None)
            self._drain_events.pop(tok_err, None)
        with self._capture_lock:
            out_text = "".join(self._stdout_chunks)
            err_text = "".join(self._stderr_chunks)
            self._stdout_chunks.clear()
            self._stderr_chunks.clear()
        return out_text, err_text

    def _send(self, frame: dict[str, Any]) -> None:
        raw = (json.dumps(frame, default=str, ensure_ascii=False) + "\n").encode("utf-8")
        with self._send_lock:
            has_sigmask = hasattr(signal, "pthread_sigmask")
            if has_sigmask:
                signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
            try:
                view = memoryview(raw)
                written = 0
                while written < len(raw):
                    n = os.write(self._proto_fd, view[written:])
                    if n <= 0:
                        break
                    written += n
            finally:
                if has_sigmask:
                    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGINT})

    def _exec_code(self, code: str, cell_id: str) -> tuple[bool, Any, str | None]:
        tok = _CURRENT_CELL.set(cell_id)
        try:
            tree = ast.parse(code, filename=f"<cell-{cell_id}>", mode="exec")
            last_val: Any = None
            if tree.body and isinstance(tree.body[-1], ast.Expr):
                expr_node = tree.body.pop()
                assert isinstance(expr_node, ast.Expr)
                if tree.body:
                    exec(compile(tree, f"<cell-{cell_id}>", "exec"), self._namespace)
                eval_mod = ast.Expression(body=expr_node.value)
                ast.fix_missing_locations(eval_mod)
                last_val = eval(compile(eval_mod, f"<cell-{cell_id}>", "eval"), self._namespace)
            else:
                exec(compile(tree, f"<cell-{cell_id}>", "exec"), self._namespace)
            return True, last_val, None
        except BaseException:
            return False, None, traceback.format_exc()
        finally:
            _CURRENT_CELL.reset(tok)

    def _call_symbol(
        self, module_name: str, symbol: str, args: list[Any], kwargs: dict[str, Any]
    ) -> tuple[bool, Any, str | None]:
        try:
            mod = importlib.import_module(module_name)
            target: Any = mod
            for part in symbol.split("."):
                target = getattr(target, part)
            return True, target(*args, **kwargs), None
        except BaseException:
            return False, None, traceback.format_exc()

    def _safe_json_value(self, value: Any, _depth: int = 0) -> Any:
        if _depth > 64:
            return repr(value)[:4000]
        if value is None or type(value) in (bool, int, str):
            return value
        if type(value) is float:
            return value if math.isfinite(value) else None
        if isinstance(value, bool):
            return bool(value)
        if isinstance(value, int):
            return int(value)
        if isinstance(value, float):
            f = float(value)
            return f if math.isfinite(f) else None
        if isinstance(value, str):
            return str(value)
        if isinstance(value, Mapping):
            try:
                return {
                    str(k): self._safe_json_value(v, _depth + 1)
                    for k, v in value.items()
                }
            except Exception:
                return repr(value)[:4000]
        if isinstance(value, (list, tuple)):
            try:
                return [self._safe_json_value(v, _depth + 1) for v in value]
            except Exception:
                return repr(value)[:4000]
        if not isinstance(value, (bytes, bytearray, set, frozenset)):
            tolist_fn = getattr(value, "tolist", None)
            if callable(tolist_fn):
                size = getattr(value, "size", None)
                if not (isinstance(size, int) and size > 1_000_000):
                    try:
                        converted = tolist_fn()
                        if converted is not value:
                            return self._safe_json_value(converted, _depth + 1)
                    except Exception:
                        pass
            item_fn = getattr(value, "item", None)
            if callable(item_fn):
                try:
                    converted = item_fn()
                    if converted is not value:
                        return self._safe_json_value(converted, _depth + 1)
                except Exception:
                    pass
        try:
            json.dumps(value, allow_nan=False)
            return value
        except Exception:
            return repr(value)[:4000]

    def _handle(self, req: dict[str, Any]) -> dict[str, Any]:
        req_id = str(req.get("id", ""))
        op = str(req.get("op", ""))

        if op == "ping":
            return {
                "id": req_id,
                "ok": True,
                "protocol_version": PROTOCOL_VERSION,
                "pid": os.getpid(),
                "python": sys.executable,
            }
        if op == "shutdown":
            self._stop = True
            return {"id": req_id, "ok": True, "shutdown": True}
        if op == "inspect_vars":
            summary = {
                k: {"type": type(v).__name__, "preview": repr(v)[:160]}
                for k, v in sorted(self._namespace.items())
                if not k.startswith("__")
            }
            return {
                "id": req_id,
                "ok": True,
                "vars": summary,
                "tape_handles": sorted(self._namespace.get("__tape__", {}).keys()),
            }
        if op == "exec":
            ok, val, tb = self._exec_code(str(req.get("code", "")), req_id)
            out_s, err_s = self._flush_and_collect()
            return {
                "id": req_id,
                "ok": ok,
                "value": self._safe_json_value(val),
                "stdout": out_s,
                "stderr": err_s,
                "traceback": tb,
            }
        if op == "call":
            ok, val, tb = self._call_symbol(
                str(req.get("module", "")),
                str(req.get("symbol", "")),
                list(req.get("args", [])),
                dict(req.get("kwargs", {})),
            )
            out_s, err_s = self._flush_and_collect()
            return {
                "id": req_id,
                "ok": ok,
                "value": self._safe_json_value(val),
                "stdout": out_s,
                "stderr": err_s,
                "traceback": tb,
            }
        return {"id": req_id, "ok": False, "error": f"unknown op '{op}'"}

    def serve_forever(self) -> None:
        self._send(
            {
                "type": "ready",
                "protocol_version": PROTOCOL_VERSION,
                "pid": os.getpid(),
                "python": sys.executable,
            }
        )
        for line in self._in_stream:
            stripped = line.strip()
            if not stripped:
                continue
            try:
                req = json.loads(stripped)
            except Exception as exc:
                self._send({"id": "", "ok": False, "error": f"invalid JSON request: {exc}"})
                continue
            resp = self._handle(req)
            self._send(resp)
            if self._stop:
                break


if __name__ == "__main__":
    _WorkerServer().serve_forever()
