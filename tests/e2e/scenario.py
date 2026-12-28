"""Client-side checks for the mock-hub donor scenario."""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import http.client
import json
import os
import re
import ssl
import sys
import threading
import time
import urllib.parse
from pathlib import Path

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
    label = ""

    def __init__(self) -> None:
        self.failed = False

    def ok(self, name: str) -> None:
        print(f"ok {self.label}{name}", flush=True)

    def fail(self, name: str, detail) -> None:
        self.failed = True
        print(f"FAIL {self.label}{name}: {safe_detail(detail)}", flush=True)

    def status(self) -> int:
        return 1 if self.failed else 0


class HubHTTPError(RuntimeError):
    def __init__(self, status: int) -> None:
        self.status = status
        super().__init__(f"hub returned HTTP {status}")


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
                allow_partial: bool = False, path: str = "/e2e/command") -> dict:
        connection, response = self.open("POST", path, command, timeout)
        try:
            if response.status != 200:
                response.read(65536)
                raise HubHTTPError(response.status)
            line = response.readline(MAX_REPLY_BYTES + 1)
            if not line or len(line) > MAX_REPLY_BYTES or not line.endswith(b"\n"):
                raise RuntimeError("invalid reply line")
            try:
                reply = json.loads(line)
            except (ValueError, UnicodeDecodeError) as exc:
                raise RuntimeError("invalid reply JSON") from exc
            if not isinstance(reply, dict):
                raise RuntimeError("reply is not an object")
            try:
                heartbeat_count = int(response.getheader("X-E2E-Heartbeat-Count", "0"))
            except (TypeError, ValueError):
                heartbeat_count = 0
            result = {
                "reply": reply,
                "bytes": 0,
                "sha256": hashlib.sha256(b"").hexdigest(),
                "complete": True,
                "data": b"",
                "scanning": response.getheader("X-E2E-Scanning") == "true",
                "heartbeat_count": heartbeat_count,
            }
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
            except (TimeoutError, ConnectionError, http.client.IncompleteRead):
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


EXTRA_ITEMS: list[dict] = []


def load_manifest(path: str) -> dict:
    value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict) or not isinstance(value.get("catalog"), list):
        raise ValueError("invalid media manifest")
    value["catalog"].extend(EXTRA_ITEMS)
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


def wait_catalog(client: HubClient, manifest: dict, timeout: float = 150.0,
                 extra: int = 0) -> dict:
    expected = set(expected_items(manifest))

    def ready(state: dict) -> bool:
        items = state.get("catalog_items")
        if not isinstance(items, list) or not state.get("heartbeat_count"):
            return False
        paths = {
            (str(item.get("kind")), str(item.get("rel_path")))
            for item in items if isinstance(item, dict)
        }
        return expected.issubset(paths) and len(paths) >= len(expected) + extra

    return wait_for(client, ready, timeout)


def wait_idle(client: HubClient, count: int, timeout: float = 45.0) -> dict:
    return wait_for(client, lambda state: state.get("idle_tunnels", 0) >= count, timeout)


def offline_problem(client: HubClient) -> str | None:
    before = wait_for(
        client,
        lambda state: state.get("idle_tunnels") == 0
        and state.get("active_tunnels") == 0,
        45,
    )
    if (
        not isinstance(before.get("heartbeat_count"), int)
        or before["heartbeat_count"] <= 0
    ):
        return "no heartbeat was recorded before going offline"
    if not isinstance(before.get("tunnel_count"), int):
        return "hub did not report a tunnel count"

    def unchanged(current: dict) -> str | None:
        if current.get("heartbeat_count") != before.get("heartbeat_count"):
            return "heartbeat continued while offline"
        if current.get("tunnel_count") != before.get("tunnel_count"):
            return "a new tunnel opened while offline"
        if current.get("idle_tunnels") != 0 or current.get("active_tunnels") != 0:
            return "a tunnel remained open while offline"
        return None

    for _ in range(12):
        time.sleep(1)
        problem = unchanged(client.json("GET", "/e2e/state", timeout=5))
        if problem:
            return problem

    try:
        client.command({"op": "ping"}, timeout=20)
    except HubHTTPError as exc:
        if exc.status != 503:
            return f"unexpected offline command status: {exc.status}"
    except Exception as exc:
        return f"offline command failed unexpectedly: {safe_detail(exc)}"
    else:
        return "offline agent accepted a new command"
    return unchanged(client.json("GET", "/e2e/state", timeout=5))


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
                if "size" in wanted and item.get("size") != wanted["size"]:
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

    if state is None:
        for name in (
            "tunnel keep-alive", "range full", "range partial", "range past end",
            "refuse uncatalogued", "refuse dotdot", "refuse absolute", "refuse symlink",
            "subtitles extracted", "8 parallel ranges",
        ):
            checks.fail(name, "catalog unavailable")
        return checks.status()

    def ping_check():
        result = client.command({"op": "ping"}, timeout=30, path="/e2e/keepalive")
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
            args.wait,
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
        return offline_problem(client)

    run_check(checks, "rust pause", check)
    return checks.status()


def serve(args) -> int:
    return restart_check(args, "range served")


def extract(args) -> int:
    client = HubClient(args.hub, args.ca)
    client.command({"op": "extract_subs", "kind": "movies", "path": "slow.mkv"}, timeout=120)
    return 0


def version(args) -> int:
    checks = Checks()
    client = HubClient(args.hub, args.ca)

    def check():
        state = wait_for(client, lambda state: state.get("last_heartbeat"), 45)
        sent = state["last_heartbeat"].get("agent_version")
        if sent != f"{args.agent_version}-rust":
            return f"heartbeat says {sent!r}, the program says {args.agent_version!r}"
        return None

    run_check(checks, "rust version in the heartbeat", check)
    return checks.status()


def early(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    film = item_for(manifest, "movies", "film.mkv")
    partial = manifest["partial"]

    def scanning_heartbeat(state: dict) -> bool:
        last = state.get("last_heartbeat")
        return (
            state.get("heartbeat_count", 0) > 0
            and isinstance(last, dict)
            and last.get("scanning") is True
            and state.get("idle_tunnels", 0) >= 1
        )

    def check():
        wait_for(client, scanning_heartbeat, 75)
        result = client.command(
            range_for(film, int(partial["start"]), int(partial["end"])), timeout=60
        )
        problem = range_error(
            result, int(partial["length"]), partial["sha256"], int(film["size"])
        )
        if problem:
            return problem
        if result.get("heartbeat_count", 0) <= 0 or result.get("scanning") is not True:
            return "range was not answered while the last heartbeat said scanning: true"
        return None

    run_check(checks, "rust restart serves before first scan", check)
    return checks.status()


def readonly(args) -> int:
    return restart_check(args, "rust read-only range")


def quota(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    large = manifest["large"]

    def check():
        wait_idle(client, 1, timeout=60)
        if not args.prior_day_bytes_file:
            return "prior daily usage was not supplied"
        raw_prior = Path(args.prior_day_bytes_file).read_text(encoding="ascii").strip()
        if not re.fullmatch(r"[0-9]+", raw_prior):
            return "prior daily usage is not an unsigned integer"
        prior = int(raw_prior)
        limit = args.quota_limit
        if limit <= 0:
            return "daily quota limit must be positive"
        remaining = limit - prior
        if remaining <= 0:
            return "daily quota was already exhausted before the transfer"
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
        tolerance = 2 * 1024 * 1024
        transferred = result.get("bytes", 0)
        if transferred < max(0, remaining - tolerance) or transferred > remaining + tolerance:
            return (
                f"quota cut at {transferred} bytes; expected near "
                f"{remaining} bytes after earlier traffic"
            )
        return offline_problem(client)

    run_check(checks, "rust daily quota cuts transfer", check)
    return checks.status()


def stats(args) -> int:
    checks = Checks()
    try:
        payload = json.loads(args.stats_json)
        if not isinstance(payload, dict):
            raise ValueError("stats JSON is not an object")
        usage = payload.get("usage")
        if not isinstance(usage, dict):
            usage = payload
        day_bytes = usage.get("day_bytes", payload.get("day_bytes"))
        if (
            isinstance(day_bytes, bool)
            or not isinstance(day_bytes, int)
            or day_bytes < 0
        ):
            raise ValueError("stats day_bytes is not an unsigned integer")
        state = payload.get("state", usage.get("state"))
        reason = payload.get(
            "reason",
            payload.get(
                "pause_reason",
                usage.get("reason", usage.get("pause_reason")),
            ),
        )
        reasons = payload.get("reasons")
        if not isinstance(reasons, list):
            raise ValueError("stats reasons is not a list")
        if reason != (reasons[0] if reasons else None):
            raise ValueError(f"reason={reason!r} is not the first of reasons={reasons!r}")
        if args.expect == "running":
            valid = state in ("starting", "serving", "running") and not reasons
            if payload.get("paused") is True:
                valid = False
        elif args.expect in ("serving", "not_connected"):
            valid = state == args.expect and not reasons
        elif args.expect in ("outside_hours", "returning"):
            valid = state == "offline" and reasons == [args.expect]
        elif args.expect == "owner":
            valid = state == "owner" or (
                state in ("paused", "offline") and reason == "owner"
            )
            if payload.get("paused") is False:
                valid = False
        elif args.expect == "daily_quota":
            valid = state == "daily_quota" or (
                state in ("paused", "offline") and reason == "daily_quota"
            )
            if payload.get("paused") is False:
                valid = False
        else:
            raise ValueError(f"unknown expected stats state: {args.expect}")
        if not valid:
            raise ValueError(
                f"expected {args.expect}, got state={state!r} reason={reason!r}"
            )
        if args.output:
            Path(args.output).write_text(f"{day_bytes}\n", encoding="ascii")
    except Exception as exc:
        checks.fail(args.name, exc)
    else:
        checks.ok(args.name)
    return checks.status()


def log(args) -> int:
    checks = Checks()
    manifest = load_manifest(args.manifest)
    count = len(manifest["catalog"])
    paths = [str(item["rel_path"]) for item in manifest["catalog"]]
    names = [Path(path).name for path in paths]
    lines = sys.stdin.read().splitlines()
    # large.mkv holds random bytes, so ffprobe cannot read it.
    scanned = (
        rf"{count} media files in [0-9]+\.[0-9]s; films that ffprobe could not read: 1 "
        r"\(they are published without details; the log names them, at most 20 an hour\)"
    )
    events = (
        ("scan", "WARN", "Catalog scan finished", scanned, ": "),
        ("publish", "INFO", "Published catalog", rf"\({count} files, RTT [0-9]+\.[0-9] ms\)", " "),
    )
    for name, level, text, detail, separator in events:
        def check(level=level, text=text, detail=detail, separator=separator):
            prefix = rf"\S+ \[donor\] {level} "
            found = [line for line in lines if text in line]
            if len(found) != 1:
                return f"expected one line, got {len(found)}: {found}"
            if not re.fullmatch(prefix + re.escape(text + separator) + detail, found[0]):
                return f"unexpected line: {found[0]}"
            return None

        run_check(checks, f"rust log {name} line", check)

    def no_names():
        for line in lines:
            text = line
            for path in paths:
                text = re.sub(
                    rf"^\S+ \[donor\] WARN ffprobe failed for {re.escape(path)}: ", "", text, count=1
                )
            if "INFO access " not in text and any(name in text for name in names):
                return f"unexpected file name: {line}"
        return None

    run_check(checks, "rust log names films only for a request or a failed ffprobe", no_names)
    return checks.status()


def unseen(args) -> int:
    checks = Checks()
    client = HubClient(args.hub, args.ca)

    def check():
        entries = client.json("GET", "/e2e/records").get("records")
        if not isinstance(entries, list):
            return "hub returned an invalid request record list"
        for entry in entries:
            path = str(entry.get("path", ""))
            agent = str((entry.get("headers") or {}).get("User-Agent", ""))
            own = path.startswith("/e2e/") or (
                path == "/bridge/health" and agent.startswith("Python-urllib/")
            )
            if not own:
                return f"hub received {entry.get('method')} {path}"
        return None

    run_check(checks, "hub sees no request", check)
    return checks.status()


def token(args) -> int:
    client = HubClient(args.hub, args.ca)
    try:
        audit = client.json("GET", "/e2e/audit")
        if audit.get("token_outside_donor_header") is not False:
            raise RuntimeError("hub flagged a token outside X-Donor-Token")
        if audit.get("token_occurrences") != 0:
            raise RuntimeError("redacted request log still contains the token")
        records = client.json("GET", "/e2e/records")
        entries = records.get("records")
        if not isinstance(entries, list):
            raise RuntimeError("hub returned an invalid request record list")
        if any(
            isinstance(entry, dict) and entry.get("token_outside_donor_header")
            for entry in entries
        ):
            raise RuntimeError("a request record is flagged for token leakage")
    except Exception as exc:
        print(f"FAIL token request records: {safe_detail(exc)}", flush=True)
        return 1
    return 0


def transfer(args) -> int:
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    large = item_for(manifest, "movies", "large.mkv")
    wait_idle(client, 1, timeout=45)
    fixtures = Path(args.fixtures)
    (fixtures / "sigterm-transfer-started").write_text("started\n", encoding="ascii")
    try:
        client.command(
            range_for(large, 0, int(large["size"]) - 1), timeout=180
        )
    except Exception:  # noqa: S110 the agent is stopped in the middle of this transfer
        pass
    return 0


def ready(args) -> int:
    manifest = load_manifest(args.manifest)
    client = HubClient(args.hub, args.ca)
    try:
        wait_catalog(client, manifest, 150.0 + args.library * 0.2, args.library)
        if args.live:
            marker = Path(args.fixtures) / "sigterm-transfer-started"
            if not marker.is_file():
                raise RuntimeError("live transfer did not start")
            wait_for(
                client,
                lambda state: state.get("active_tunnels", 0) >= 1
                and state.get("idle_tunnels", 0) >= 1,
                45,
            )
        else:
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

    workers = [threading.Thread(target=worker, daemon=False) for _ in range(args.streams)]
    for thread in workers:
        thread.start()
    try:
        while time.monotonic() < deadline:
            time.sleep(min(1.0, max(0.0, deadline - time.monotonic())))
            write_progress(progress_path)
    finally:
        stop.set()
        for thread in workers:
            thread.join()
        write_progress(progress_path)
        write_progress(done_path)
    with lock:
        errors = stats["errors"]
        requests = stats["requests"]
        transferred = stats["bytes"]
    if errors or requests <= 0 or transferred <= 0:
        print(
            f"soak load incomplete: requests={requests} bytes={transferred} errors={errors}",
            flush=True,
        )
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=(
        "initial", "restart", "pause", "resume", "early", "readonly", "quota",
        "ready", "soak", "stats", "log", "unseen", "token", "transfer",
        "serve", "extract", "version",
    ))
    parser.add_argument("--hub", default="https://hub:8443")
    parser.add_argument("--ca", default="/certs/ca.crt")
    parser.add_argument("--manifest", default="/fixtures/manifest.json")
    parser.add_argument("--fixtures", default="/fixtures")
    parser.add_argument("--duration", type=float, default=300.0)
    parser.add_argument("--streams", type=int, default=8)
    parser.add_argument("--label", default="")
    parser.add_argument("--extra", action="append", default=[])
    parser.add_argument("--wait", type=float, default=75.0)
    parser.add_argument("--library", type=int, default=0)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--stats-json", default="")
    parser.add_argument("--expect", choices=(
        "running", "serving", "not_connected", "owner", "daily_quota",
        "outside_hours", "returning",
    ), default="running")
    parser.add_argument("--name", default="rust stats")
    parser.add_argument("--output", default="")
    parser.add_argument("--agent-version", default="")
    parser.add_argument("--quota-limit", type=int, default=100000000)
    parser.add_argument("--prior-day-bytes-file", default="")
    args = parser.parse_args()
    Checks.label = args.label
    for item in args.extra:
        kind, _, rel_path = item.partition("/")
        EXTRA_ITEMS.append({"kind": kind, "rel_path": rel_path})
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
        if args.command == "readonly":
            return readonly(args)
        if args.command == "quota":
            return quota(args)
        if args.command == "ready":
            return ready(args)
        if args.command == "stats":
            return stats(args)
        if args.command == "log":
            return log(args)
        if args.command == "unseen":
            return unseen(args)
        if args.command == "token":
            return token(args)
        if args.command == "transfer":
            return transfer(args)
        if args.command == "serve":
            return serve(args)
        if args.command == "extract":
            return extract(args)
        if args.command == "version":
            return version(args)
        return soak(args)
    except Exception as exc:
        print(f"FAIL {args.command}: {safe_detail(exc)}", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
