#!/usr/bin/env python3
"""Example third-party external arah-agent JSON-RPC plugin (Persona 5)."""

from __future__ import annotations

import json
import sys

MANIFEST = {
    "id": "custom_metrics",
    "name": "Custom Scientific Metrics",
    "version": "0.1.0",
    "description": "Computes Brier calibration score and exposes metrics:// VFS.",
    "tools": [
        {
            "name": "brier_score",
            "description": "Compute mean squared error Brier calibration score from probabilities and binary labels.",
            "concurrency_safe": True,
            "parameters": {
                "type": "object",
                "properties": {
                    "probs": {"type": "array", "items": {"type": "number"}},
                    "labels": {"type": "array", "items": {"type": "number"}},
                },
                "required": ["probs", "labels"],
            },
        }
    ],
    "vfs_schemes": ["metrics"],
}

_HISTORY: list[dict] = []


def handle(req: dict) -> dict:
    req_id = req.get("id", "")
    method = req.get("method", "")
    params = req.get("params", {})

    if method == "manifest":
        return {"id": req_id, "ok": True, "result": MANIFEST}

    if method == "call_tool":
        name = params.get("name", "")
        arguments = params.get("arguments", {})
        if name == "brier_score":
            probs = [float(x) for x in arguments.get("probs", [])]
            labels = [float(x) for x in arguments.get("labels", [])]
            if not probs or len(probs) != len(labels):
                return {"id": req_id, "ok": False, "error": "probs and labels must be non-empty equal-length lists"}
            score = sum((p - y) ** 2 for p, y in zip(probs, labels)) / len(probs)
            rec = {"brier_score": round(score, 8), "n": len(probs)}
            _HISTORY.append(rec)
            return {"id": req_id, "ok": True, "result": rec}
        return {"id": req_id, "ok": False, "error": f"unknown tool: {name}"}

    if method == "read_vfs":
        uri = params.get("uri", "")
        return {"id": req_id, "ok": True, "result": {"uri": uri, "content": json.dumps({"uri": uri, "history": _HISTORY})}}

    if method == "shutdown":
        return {"id": req_id, "ok": True, "result": {"shutdown": True}}

    return {"id": req_id, "ok": False, "error": f"unknown method: {method}"}


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        resp = handle(req)
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
        if req.get("method") == "shutdown":
            break


if __name__ == "__main__":
    main()
