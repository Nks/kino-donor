#!/usr/bin/env python3
"""Client-side checks for the mock-hub donor scenario."""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import socket
import ssl
import threading
import time
import urllib.parse


MAX_JSON_BYTES = 8 * 1024 * 1024
MAX_REPLY_BYTES = 32 * 1024 * 1024


def safe_detail(value) -> str:
    text = str(value).replace("\r", " ").replace("\n", " ")
    token = os.environ.get("E2E_DONOR_TOKEN", "")
    if token:
        text = text.replace(token, "[redacted]")
    text = re.sub(r"(?i)(x-donor-token\s*[:=]\s*)[^\s,}]+", r"\1[redacted]", text)
    return text[:600]


class Checks:
    def __init__(self) -> None:
        self.failed = False

    def ok(self, name: str) -> None:
        print(f"ok {name}", flush=True)

    def fail(self, name: str, detail) -> None:
        self.failed = True
        print(f"FAIL {name}: {safe_detail(detail)}", flush=True)

    def status(self) -> int:
        return 1 if self.failed else 0


class HubClient:
    def __init__(self, hub: str, ca_file: str) -> None:
        parsed = urllib.parse.urlsplit(hub)
        if parsed.scheme != "https" or not parsed.hostname:
            raise ValueError("hub must be an HTTPS URL")
        self.host = parsed.hostname
        self.port = parsed.port or 443
        self.context = ssl.create_default_context(cafile=ca_file)

    def open(self, method: str, path: str, payload=None, timeout: float = 30.0):
        connection = http.client.HTTPSConnection(
            self.host, self.port, timeout=timeout, context=self.context
        )
        body = None
        headers = {}
        if payload is not None:
            body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"
            headers["Content-Length"] = str(len(body))
        connection.request(method, path, body=body, headers=headers)
        return connection, connection.getresponse()

    def json(self, method: str, path: str, payload=None, timeout: float = 30.0):
        connection, response = self.open(method, path, payload, timeout)
        try:
            raw = response.read(MAX_JSON_BYTES + 1)
            if len(raw) > MAX_JSON_BYTES:
                raise RuntimeError("hub JSON response is too large")
            if response.status != 200:
                raise RuntimeError(f"hub returned HTTP {response.status}")
            return json.loads(raw)
        finally:
            connection.close()

    def command(self, command: dict, timeout: float = 90.0, capture: bool = False,
                allow_partial: bool = False) -> dict:
        connection, response = self.open("POST", "/e2e/command", command, timeout)
        try:
            if response.status != 200:
                response.read(65536)
                raise RuntimeError(f"hub returned HTTP {response.status}")
            line = response.readline(MAX_REPLY_BYTES + 1)
            if not line or len(line) > MAX_REPLY_BYTES or not line.endswith(b"\n"):
                raise RuntimeError("invalid reply line")
            try:
                reply = json.loads(line)
            except (ValueError, UnicodeDecodeError) as exc:
                raise RuntimeError("invalid reply JSON") from exc
            if not isinstance(reply, dict):
                raise RuntimeError("reply is not an object")
            result = {"reply": reply, "bytes": 0, "sha256": hashlib.sha256(b"").hexdigest(),
                      "complete": True, "data": b""}
            is_range_data = (
                command.get("op") == "range" and reply.get("ok") is True
            )
            if not is_range_data:
                if response.read(1):
                    raise RuntimeError("unexpected data after reply line")
                return result
            length = reply.get("length")
            if isinstance(length, bool) or not isinstance(length, int) or length < 0:
                raise RuntimeError("invalid range length")
            digest = hashlib.sha256()
            chunks = [] if capture else None
            count = 0
            try:
                while count < length:
                    chunk = response.read(min(65536, length - count))
                    if not chunk:
                        break
                    count += len(chunk)
                    digest.update(chunk)
                    if chunks is not None:
                        chunks.append(chunk)
            except (socket.timeout, TimeoutError, ConnectionError, http.client.IncompleteRead):
                if not allow_partial or count >= length:
                    raise
            result.update({
                "bytes": count,
                "sha256": digest.hexdigest(),
                "complete": count == length,
                "data": b"".join(chunks) if chunks is not None else b"",
            })
            return result
        finally:
            connection.close()


def load_manifest(path: str) -> dict:
    value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict) or not isinstance(value.get("catalog"), list):
        raise ValueError("invalid media manifest")
    return value


def expected_items(manifest: dict) -> dict[tuple[str, str], dict]:
    result = {}
    for item in manifest["catalog"]:
        if not isinstance(item, dict) or not item.get("kind") or not item.get("rel_path"):
            raise ValueError("invalid catalog entry in manifest")
        result[(str(item["kind"]), str(item["rel_path"]))] = item
    return result


def item_for(manifest: dict, kind: str, path: str) -> dict:
    for item in manifest["catalog"]:
        if item.get("kind") == kind and item.get("rel_path") == path:
            return item
    raise KeyError(f"missing manifest item {kind}/{path}")


def wait_for(client: HubClient, predicate, timeout: float, interval: float = 0.5):
    deadline = time.monotonic() + timeout
    last_error = None
    last_state = None
    while time.monotonic() < deadline:
        try:
            state = client.json("GET", "/e2e/state", timeout=5)
            last_state = state
            last_error = None
            if predicate(state):
                return state
        except Exception as exc:
            last_error = exc
        time.sleep(interval)
    if last_error is not None:
        raise RuntimeError(f"wait failed: {safe_detail(last_error)}")
    raise RuntimeError(f"condition not reached; last state: {safe_detail(last_state)}")


def wait_catalog(client: HubClient, manifest: dict, timeout: float = 150.0) -> dict:
    expected = set(expected_items(manifest))

    def ready(state: dict) -> bool:
        items = state.get("catalog_items")
        if not isinstance(items, list) or not state.get("heartbeat_count"):
            return False
        paths = {
            (str(item.get("kind")), str(item.get("rel_path")))
            for item in items if isinstance(item, dict)
        }
        return expected.issubset(paths)

    return wait_for(client, ready, timeout)


def wait_idle(client: HubClient, count: int, timeout: float = 45.0) -> dict:
    return wait_for(client, lambda state: state.get("idle_tunnels", 0) >= count, timeout)


def range_for(item: dict, start: int, end: int) -> dict:
    return {
        "op": "range",
        "kind": item["kind"],
        "path": item["rel_path"],
        "start": start,
        "end": end,
    }


def range_error(result: dict, length: int, sha256: str, total: int) -> str | None:
    reply = result.get("reply") or {}
    if reply.get("ok") is not True:
        return f"range refused: {reply.get('error', 'unknown error')}"
    if reply.get("length") != length or reply.get("total") != total:
        return f"wrong range header: {reply}"
    if result.get("bytes") != length or not result.get("complete"):
        return f"short range: got {result.get('bytes')} of {length}"
    if result.get("sha256") != sha256:
        return "range sha256 differs"
    return None


def refusal_error(result: dict) -> str | None:
    reply = result.get("reply") or {}
    if reply.get("ok") is not False:
        return "request was accepted"
    if reply.get("error") not in ("not_allowed", "not_found", "invalid_path"):
        return f"unexpected refusal: {reply.get('error')}"
    return None


def catalog_difference(state: dict, manifest: dict) -> str | None:
    expected = expected_items(manifest)
    items = state.get("catalog_items") or []
    actual_list = [
        (str(item.get("kind")), str(item.get("rel_path")))
        for item in items if isinstance(item, dict)
    ]
    actual = set(actual_list)
    missing = sorted(expected.keys() - actual)
    unexpected = sorted(actual - expected.keys())
    problems = []
    if missing:
        problems.append(f"missing={missing}")
    if unexpected:
        problems.append(f"unexpected={unexpected}")
    if len(actual_list) != len(actual):
        problems.append("duplicate catalog entries")
    for key, wanted in expected.items():
        for item in items:
            if isinstance(item, dict) and (item.get("kind"), item.get("rel_path")) == key:
                if item.get("size") != wanted.get("size"):
                    problems.append(f"size differs for {key}")
                break
    return "; ".join(problems) if problems else None


def run_check(checks: Checks, name: str, function) -> None:
    try:
        problem = function()
    except Exception as exc:
        checks.fail(name, exc)
        return
    if problem:
        checks.fail(name, problem)
    else:
        checks.ok(name)


def initial(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    state = None
    try:
        state = wait_catalog(client, manifest)
    except Exception as exc:
        checks.fail("catalog content", exc)
    if state is not None:
        run_check(checks, "catalog content", lambda: catalog_difference(state, manifest))

    film = item_for(manifest, "movies", "film.mkv")
    partial = manifest["partial"]
    full_command = range_for(film, 0, int(film["size"]) - 1)
    partial_command = range_for(film, int(partial["start"]), int(partial["end"]))

    def unavailable():
        return "catalog unavailable"

    if state is None:
        for name in (
            "tunnel keep-alive", "range full", "range partial", "range past end",
            "refuse uncatalogued", "refuse dotdot", "refuse absolute", "refuse symlink",
            "subtitles extracted", "8 parallel ranges",
        ):
            checks.fail(name, "catalog unavailable")
        return checks.status()

    def ping_check():
        result = client.command({"op": "ping"}, timeout=30)
        reply = result["reply"]
        if reply.get("ok") is True and reply.get("pong") is True:
            return None
        return f"bad ping reply: {reply}"

    run_check(checks, "tunnel keep-alive", ping_check)
    run_check(
        checks, "range full",
        lambda: range_error(
            client.command(full_command, timeout=60),
            int(film["size"]), film["sha256"], int(film["size"]),
        ),
    )
    run_check(
        checks, "range partial",
        lambda: range_error(
            client.command(partial_command, timeout=60),
            int(partial["length"]), partial["sha256"], int(film["size"]),
        ),
    )

    def past_end():
        result = client.command(range_for(film, int(film["size"]), int(film["size"]) + 100), timeout=30)
        reply = result["reply"]
        if reply.get("ok") is False and reply.get("error") == "range_out_of_bounds":
            return None
        return f"expected range_out_of_bounds, got {reply}"

    run_check(checks, "range past end", past_end)
    refusals = [
        ("refuse uncatalogued", "uncatalogued.mkv"),
        ("refuse dotdot", "../../outside/secret.mkv"),
        ("refuse absolute", "/outside/secret.mkv"),
        ("refuse symlink", "escape.mkv"),
    ]
    for name, path in refusals:
        command = range_for({"kind": "movies", "rel_path": path}, 0, 99)
        run_check(checks, name, lambda command=command: refusal_error(client.command(command, timeout=30)))

    def subtitles_check():
        result = client.command(
            {"op": "extract_subs", "kind": "movies", "path": "film.mkv"},
            timeout=90,
        )
        reply = result["reply"]
        if reply.get("ok") is not True or not isinstance(reply.get("tracks"), list):
            return f"subtitle extraction failed: {reply}"
        tracks = reply["tracks"]
        decoded = []
        for track in tracks:
            if not isinstance(track, dict) or not track.get("data_b64"):
                continue
            try:
                decoded.append(base64.b64decode(track["data_b64"], validate=True))
            except (ValueError, TypeError):
                return "invalid subtitle data"
        joined = b"\n".join(decoded)
        if len(tracks) < 2 or b"E2E-SUB-ONE" not in joined or b"E2E-SUB-TWO" not in joined:
            return f"expected two marked subtitle tracks, got {len(tracks)}"
        return None

    run_check(checks, "subtitles extracted", subtitles_check)

    def parallel_check():
        wait_idle(client, 8, timeout=45)
        command = partial_command
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as executor:
            futures = [executor.submit(client.command, command, 60, False, False) for _ in range(8)]
            results = [future.result() for future in futures]
        for index, result in enumerate(results):
            problem = range_error(
                result, int(partial["length"]), partial["sha256"], int(film["size"])
            )
            if problem:
                return f"parallel range {index}: {problem}"
        return None

    run_check(checks, "8 parallel ranges", parallel_check)
    return checks.status()


def restart_check(args, name: str) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    film = item_for(manifest, "movies", "film.mkv")
    partial = manifest["partial"]

    def check():
        wait_for(
            client,
            lambda state: state.get("heartbeat_count", 0) > 0 and state.get("idle_tunnels", 0) >= 1,
            75,
        )
        return range_error(
            client.command(
                range_for(film, int(partial["start"]), int(partial["end"])), timeout=60
            ),
            int(partial["length"]), partial["sha256"], int(film["size"]),
        )

    run_check(checks, name, check)
    return checks.status()


def restart(args) -> int:
    return restart_check(args, "hub restart")


def resume(args) -> int:
    return restart_check(args, "rust resume")


def pause(args) -> int:
    checks = Checks()
    client = HubClient(args.hub, args.ca)

    def check():
        time.sleep(2)
        before = client.json("GET", "/e2e/state", timeout=5)
        time.sleep(12)
        after = client.json("GET", "/e2e/state", timeout=5)
        if after.get("heartbeat_count") != before.get("heartbeat_count"):
            return "heartbeat continued while paused"
        return None

    run_check(checks, "rust pause", check)
    return checks.status()


def early(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    film = item_for(manifest, "movies", "film.mkv")
    partial = manifest["partial"]

    def check():
        state = wait_for(client, lambda value: value.get("idle_tunnels", 0) >= 1, 45)
        scan_was_complete = bool(state.get("scan_completed"))
        result = client.command(
            range_for(film, int(partial["start"]), int(partial["end"])), timeout=60
        )
        problem = range_error(
            result, int(partial["length"]), partial["sha256"], int(film["size"])
        )
        if problem:
            return problem
        if scan_was_complete:
            return "first scan completed before the persisted catalog served a range"
        return None

    run_check(checks, "rust restart serves before first scan", check)
    return checks.status()


def quota(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    large = manifest["large"]

    def check():
        wait_idle(client, 1, timeout=60)
        result = client.command(
            range_for(large, 0, int(large["size"]) - 1),
            timeout=150,
            allow_partial=True,
        )
        reply = result["reply"]
        if reply.get("ok") is not True:
            return f"large range refused: {reply}"
        if result.get("complete") or result.get("bytes", 0) >= int(large["size"]):
            return "200 MB transfer was not cut by the daily limit"
        return None

    run_check(checks, "rust daily quota cuts transfer", check)
    return checks.status()


def ready(args) -> int:
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    try:
        wait_catalog(client, manifest)
        wait_idle(client, 1)
    except Exception as exc:
        print(f"FAIL ready: {safe_detail(exc)}", flush=True)
        return 1
    return 0


def soak(args) -> int:
    if args.duration <= 0 or args.streams <= 0 or args.streams > 64:
        raise ValueError("duration and streams must be positive; streams <= 64")
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    film = item_for(manifest, "movies", "film.mkv")
    wait_catalog(client, manifest)
    wait_idle(client, 1)
    fixtures = Path(args.fixtures)
    progress_path = fixtures / "soak-progress"
    done_path = fixtures / "soak-done"
    lock = threading.Lock()
    stats = {"bytes": 0, "requests": 0, "errors": 0}
    deadline = time.monotonic() + args.duration
    stop = threading.Event()
    length = min(1024 * 1024, int(film["size"]))
    command = range_for(film, 0, length - 1)

    def write_progress(path: Path) -> None:
        with lock:
            text = f"{stats['bytes']} {stats['requests']} {stats['errors']}\n"
        temporary = path.with_name(path.name + ".tmp")
        temporary.write_text(text, encoding="utf-8")
        os.replace(temporary, path)

    def worker() -> None:
        while not stop.is_set() and time.monotonic() < deadline:
            try:
                result = client.command(command, timeout=45)
                reply = result["reply"]
                if reply.get("ok") is True and result.get("complete") and result.get("bytes") == length:
                    with lock:
                        stats["bytes"] += result["bytes"]
                        stats["requests"] += 1
                else:
                    with lock:
                        stats["errors"] += 1
            except Exception:
                with lock:
                    stats["errors"] += 1
            time.sleep(0.02)

    workers = [threading.Thread(target=worker, daemon=True) for _ in range(args.streams)]
    for thread in workers:
        thread.start()
    try:
        while time.monotonic() < deadline:
            time.sleep(min(1.0, max(0.0, deadline - time.monotonic())))
            write_progress(progress_path)
    finally:
        stop.set()
        for thread in workers:
            thread.join(timeout=5)
        write_progress(progress_path)
        write_progress(done_path)
    with lock:
        errors = stats["errors"]
    if errors:
        print(f"soak load errors: {errors}", flush=True)
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("initial", "restart", "pause", "resume", "early", "quota", "ready", "soak"))
    parser.add_argument("--hub", default="https://hub:8443")
    parser.add_argument("--ca", default="/certs/ca.crt")
    parser.add_argument("--manifest", default="/fixtures/manifest.json")
    parser.add_argument("--fixtures", default="/fixtures")
    parser.add_argument("--duration", type=float, default=300.0)
    parser.add_argument("--streams", type=int, default=8)
    args = parser.parse_args()
    try:
        if args.command == "initial":
            return initial(args)
        if args.command == "restart":
            return restart(args)
        if args.command == "pause":
            return pause(args)
        if args.command == "resume":
            return resume(args)
        if args.command == "early":
            return early(args)
        if args.command == "quota":
            return quota(args)
        if args.command == "ready":
            return ready(args)
        return soak(args)
    except Exception as exc:
        print(f"FAIL {args.command}: {safe_detail(exc)}", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
