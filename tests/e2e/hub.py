#!/usr/bin/env python3
"""Small TLS hub used by the donor end-to-end scenario."""

from __future__ import annotations

import copy
import hmac
import http.server
import json
import os
from pathlib import Path
import select
import signal
import socket
import ssl
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from collections import deque


MAX_HEARTBEAT_BYTES = 4 * 1024 * 1024
MAX_COMMAND_BYTES = 64 * 1024
MAX_REPLY_BYTES = 32 * 1024 * 1024
MAX_RECORD_BODY_BYTES = 1024 * 1024
SENSITIVE_HEADERS = {"x-donor-token", "authorization", "cookie"}


def redact_text(value: str, token: str) -> str:
    if token:
        return value.replace(token, "[redacted]")
    return value


def redact_object(value, token: str):
    if isinstance(value, dict):
        result = {}
        for key, item in value.items():
            key_low = str(key).lower()
            if key_low in SENSITIVE_HEADERS or key_low == "token" or key_low.endswith("_token"):
                result[key] = "[redacted]"
            else:
                result[key] = redact_object(item, token)
        return result
    if isinstance(value, list):
        return [redact_object(item, token) for item in value]
    if isinstance(value, tuple):
        return [redact_object(item, token) for item in value]
    if isinstance(value, str):
        return redact_text(value, token)
    return value


def token_outside_donor_header(value, token: str, header_map: bool = False) -> bool:
    if not token:
        return False
    if isinstance(value, dict):
        for key, item in value.items():
            key_text = str(key)
            key_low = key_text.lower()
            if header_map and key_low == "x-donor-token":
                continue
            if token in key_text:
                return True
            child_header_map = key_low == "headers" and isinstance(item, dict)
            if token_outside_donor_header(item, token, child_header_map):
                return True
        return False
    if isinstance(value, (list, tuple)):
        return any(token_outside_donor_header(item, token) for item in value)
    if isinstance(value, str):
        return token in value
    return False


class RequestLog:
    def __init__(self, path: Path, token: str) -> None:
        self.path = path
        self.token = token
        self.lock = threading.Lock()
        self.recent = deque(maxlen=1500)
        self.count = 0
        self.token_leaks = 0
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.touch(exist_ok=True)

    def add(self, entry: dict) -> None:
        leaked = token_outside_donor_header(entry, self.token)
        safe = redact_object(entry, self.token)
        with self.lock:
            self.count += 1
            if leaked:
                self.token_leaks += 1
                safe = dict(safe)
                safe["token_outside_donor_header"] = True
            self.recent.append(safe)
            line = json.dumps(safe, sort_keys=True, separators=(",", ":"), default=str) + "\n"
            try:
                with self.path.open("a", encoding="utf-8") as handle:
                    handle.write(line)
                    handle.flush()
            except OSError:
                print("mock hub could not append its request record", file=sys.stderr)

    def recent_items(self) -> list[dict]:
        with self.lock:
            return copy.deepcopy(list(self.recent))

    def request_count(self) -> int:
        with self.lock:
            return self.count

    def token_leak_count(self) -> int:
        with self.lock:
            return self.token_leaks

    def token_occurrences(self) -> int:
        if not self.token:
            return 0
        needle = self.token.encode("utf-8")
        total = 0
        with self.lock:
            try:
                with self.path.open("rb") as handle:
                    for line in handle:
                        total += line.count(needle)
            except OSError:
                return -1
        return total


class Tunnel:
    def __init__(self, identifier: int, sock: socket.socket, rfile) -> None:
        self.identifier = identifier
        self.sock = sock
        self.rfile = rfile
        self.state = "idle"
        self.done = threading.Event()
        self.io_lock = threading.Lock()
        self.connected_at = time.time()

    def close(self) -> None:
        self.done.set()
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except (OSError, ValueError):
            pass
        try:
            self.sock.close()
        except (OSError, ValueError):
            pass
        try:
            self.rfile.close()
        except (OSError, ValueError):
            pass


class HubState:
    def __init__(self, token: str, records: RequestLog) -> None:
        self.token = token
        self.records = records
        self.lock = threading.RLock()
        self.condition = threading.Condition(self.lock)
        self.tunnels: dict[int, Tunnel] = {}
        self.next_tunnel = 1
        self.tunnel_count = 0
        self.heartbeat_count = 0
        self.catalog_items: list[dict] = []
        self.scan_completed = False
        self.last_heartbeat: dict | None = None

    def token_ok(self, supplied: str) -> bool:
        if not self.token or not isinstance(supplied, str):
            return False
        return hmac.compare_digest(
            supplied.encode("utf-8"), self.token.encode("utf-8")
        )

    def add_tunnel(self, sock: socket.socket, rfile) -> Tunnel:
        with self.condition:
            tunnel = Tunnel(self.next_tunnel, sock, rfile)
            self.next_tunnel += 1
            self.tunnel_count += 1
            self.tunnels[tunnel.identifier] = tunnel
            self.condition.notify_all()
            return tunnel

    def claim(self, timeout: float) -> Tunnel | None:
        deadline = time.monotonic() + timeout
        with self.condition:
            while True:
                for tunnel in self.tunnels.values():
                    if tunnel.state == "idle" and not tunnel.done.is_set():
                        tunnel.state = "active"
                        return tunnel
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self.condition.wait(remaining)

    def release(self, tunnel: Tunnel) -> None:
        with self.condition:
            if self.tunnels.get(tunnel.identifier) is tunnel:
                del self.tunnels[tunnel.identifier]
            tunnel.state = "done"
            self.condition.notify_all()
        tunnel.close()

    def drop(self, tunnel: Tunnel) -> None:
        with self.condition:
            if self.tunnels.get(tunnel.identifier) is tunnel:
                del self.tunnels[tunnel.identifier]
                self.condition.notify_all()

    def close_all(self) -> None:
        with self.condition:
            tunnels = list(self.tunnels.values())
            self.tunnels.clear()
            self.condition.notify_all()
        for tunnel in tunnels:
            tunnel.close()

    def note_heartbeat(self, payload: dict) -> None:
        with self.lock:
            self.heartbeat_count += 1
            self.scan_completed = payload.get("scanning") is False
            if isinstance(payload.get("items"), list):
                self.catalog_items = copy.deepcopy(payload["items"])
            self.last_heartbeat = {
                "at": time.time(),
                "agent_version": payload.get("agent_version"),
                "scanning": payload.get("scanning"),
                "items": len(payload["items"]) if isinstance(payload.get("items"), list) else None,
                "rtt_ms": payload.get("rtt_ms"),
            }

    def snapshot(self) -> dict:
        with self.lock:
            tunnels = [
                {
                    "id": tunnel.identifier,
                    "state": tunnel.state,
                    "connected_at": tunnel.connected_at,
                }
                for tunnel in self.tunnels.values()
            ]
            return {
                "heartbeat_count": self.heartbeat_count,
                "tunnel_count": self.tunnel_count,
                "catalog_items": copy.deepcopy(self.catalog_items),
                "scan_completed": self.scan_completed,
                "last_heartbeat": copy.deepcopy(self.last_heartbeat),
                "idle_tunnels": sum(t.state == "idle" for t in self.tunnels.values()),
                "active_tunnels": sum(t.state == "active" for t in self.tunnels.values()),
                "tunnels": tunnels,
                "requests": self.records.request_count(),
            }


def run_openssl(arguments: list[str]) -> None:
    result = subprocess.run(
        ["openssl", *arguments],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"openssl exited {result.returncode}")


def make_certificates(directory: Path, host: str) -> None:
    ca_cert = directory / "ca.crt"
    ca_key = directory / "ca.key"
    server_cert = directory / "server.crt"
    server_key = directory / "server.key"
    if all(path.is_file() for path in (ca_cert, ca_key, server_cert, server_key)):
        return
    directory.mkdir(parents=True, exist_ok=True)
    run_openssl([
        "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(ca_key), "-out", str(ca_cert), "-days", "2",
        "-subj", "/CN=Kino E2E CA",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
    ])
    run_openssl([
        "req", "-new", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(server_key), "-out", str(directory / "server.csr"),
        "-subj", f"/CN={host}",
    ])
    extension = directory / "server.ext"
    extension.write_text(
        "basicConstraints=CA:FALSE\n"
        "keyUsage=digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        f"subjectAltName=DNS:{host},DNS:localhost,IP:127.0.0.1\n",
        encoding="utf-8",
    )
    run_openssl([
        "x509", "-req", "-in", str(directory / "server.csr"),
        "-CA", str(ca_cert), "-CAkey", str(ca_key), "-CAcreateserial",
        "-out", str(server_cert), "-days", "2", "-sha256",
        "-extfile", str(extension),
    ])
    os.chmod(ca_key, 0o600)
    os.chmod(server_key, 0o600)
    os.chmod(ca_cert, 0o644)
    os.chmod(server_cert, 0o644)


def configure_tcp_keepalive(sock: socket.socket) -> None:
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
        if hasattr(socket, "TCP_KEEPIDLE"):
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPIDLE, 30)
        if hasattr(socket, "TCP_KEEPINTVL"):
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 10)
        if hasattr(socket, "TCP_KEEPCNT"):
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 3)
    except OSError:
        pass


class HubHTTPServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address, handler, tls_context: ssl.SSLContext, hub: HubState) -> None:
        self.tls_context = tls_context
        self.hub = hub
        super().__init__(address, handler)

    def get_request(self):
        request, address = super().get_request()
        try:
            wrapped = self.tls_context.wrap_socket(
                request, server_side=True, do_handshake_on_connect=False
            )
            return wrapped, address
        except Exception:
            request.close()
            raise

    def handle_error(self, request, client_address) -> None:
        print("mock hub connection failed", file=sys.stderr)


class HubHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args) -> None:
        return

    @property
    def hub(self) -> HubState:
        return self.server.hub

    def record(self, status: int, body=None, extra: dict | None = None) -> None:
        entry = {
            "ts": time.time(),
            "method": getattr(self, "command", None),
            "path": getattr(self, "path", ""),
            "status": status,
        }
        headers = getattr(self, "headers", None)
        if headers is not None:
            entry["headers"] = {key: value for key, value in headers.items()}
        if body is not None:
            entry["body"] = body
        if extra:
            entry.update(extra)
        self.hub.records.add(entry)

    def send_json(self, status: int, value: dict) -> None:
        raw = json.dumps(value, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def send_error(self, code, message=None, explain=None) -> None:
        error = "bad_request" if code == 400 else "request_failed"
        self.record(code, {"ok": False, "error": error})
        raw = json.dumps({"ok": False, "error": error}, separators=(",", ":")).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.close_connection = True

    def read_body(self, maximum: int) -> bytes:
        raw_length = self.headers.get("Content-Length")
        try:
            length = int(raw_length) if raw_length is not None else 0
        except ValueError as exc:
            raise ValueError("invalid content length") from exc
        if length < 0 or length > maximum:
            raise OverflowError("request body too large")
        return self.rfile.read(length)

    def do_GET(self) -> None:
        path = urllib.parse.urlsplit(self.path).path
        if path == "/bridge/health":
            self.record(200)
            self.send_json(200, {"ok": True, "service": "kino-e2e-hub"})
            return
        if path == "/bridge/tunnel":
            self.handle_tunnel()
            return
        if path == "/e2e/state":
            self.record(200)
            self.send_json(200, self.hub.snapshot())
            return
        if path == "/e2e/records":
            self.record(200)
            self.send_json(200, {"records": self.hub.records.recent_items()})
            return
        if path == "/e2e/audit":
            occurrences = self.hub.records.token_occurrences()
            leaks = self.hub.records.token_leak_count()
            self.record(200)
            self.send_json(200, {
                "token_occurrences": occurrences,
                "token_outside_donor_header": leaks > 0,
                "token_leaks": leaks,
                "request_records": self.hub.records.request_count(),
            })
            return
        self.send_error(404)

    def do_POST(self) -> None:
        path = urllib.parse.urlsplit(self.path).path
        if path == "/bridge/api/heartbeat":
            self.handle_heartbeat()
            return
        if path == "/e2e/command" or path == "/e2e/keepalive":
            self.handle_command()
            return
        self.send_error(404)

    def handle_heartbeat(self) -> None:
        try:
            raw = self.read_body(MAX_HEARTBEAT_BYTES)
        except OverflowError:
            self.send_error(413)
            return
        except ValueError:
            self.send_error(400)
            return
        supplied = self.headers.get("X-Donor-Token", "")
        if not self.hub.token_ok(supplied):
            self.record(401, extra={"token_ok": False})
            self.send_json(401, {"ok": False, "error": "unauthorized"})
            self.close_connection = True
            return
        try:
            payload = json.loads(raw) if raw else None
        except (ValueError, UnicodeDecodeError):
            payload = None
        if not isinstance(payload, dict):
            self.record(400, extra={"token_ok": True})
            self.send_json(400, {"ok": False, "error": "invalid_json"})
            return
        self.hub.note_heartbeat(payload)
        self.record(200, body=payload, extra={"token_ok": True})
        self.send_json(200, {"ok": True, "paused": False})

    def handle_tunnel(self) -> None:
        supplied = self.headers.get("X-Donor-Token", "")
        if not self.hub.token_ok(supplied):
            self.record(403, extra={"token_ok": False})
            self.send_json(403, {"ok": False, "error": "unauthorized"})
            self.close_connection = True
            return
        upgrade = self.headers.get("Upgrade", "").lower()
        connection = self.headers.get("Connection", "").lower()
        if upgrade != "vas3k-donor" or "upgrade" not in connection:
            self.record(400, extra={"token_ok": True})
            self.send_error(400)
            return
        self.send_response(101)
        self.send_header("Upgrade", "vas3k-donor")
        self.send_header("Connection", "Upgrade")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        configure_tcp_keepalive(self.connection)
        tunnel = self.hub.add_tunnel(self.connection, self.rfile)
        self.record(101, extra={"token_ok": True, "tunnel": tunnel.identifier})
        deadline = time.monotonic() + 300
        try:
            while not tunnel.done.is_set():
                with tunnel.io_lock:
                    with self.hub.lock:
                        state = tunnel.state
                    if state == "idle":
                        readable, _, _ = select.select([tunnel.sock], [], [], 0.5)
                        if readable:
                            with self.hub.lock:
                                still_idle = tunnel.state == "idle" and not tunnel.done.is_set()
                            if still_idle:
                                if not tunnel.rfile.peek(1):
                                    break
                                break
                with self.hub.lock:
                    state = tunnel.state
                if state != "idle":
                    tunnel.done.wait(max(0.0, deadline - time.monotonic()))
                    break
                if time.monotonic() >= deadline:
                    break
        except (OSError, ValueError):
            pass
        finally:
            self.hub.drop(tunnel)
            tunnel.close()

    def handle_command(self) -> None:
        try:
            raw = self.read_body(MAX_COMMAND_BYTES)
            command = json.loads(raw)
        except (ValueError, OverflowError, UnicodeDecodeError):
            self.send_error(400)
            return
        if not isinstance(command, dict) or command.get("op") not in ("ping", "range", "extract_subs"):
            self.send_error(400)
            return
        tunnel = self.hub.claim(10.0)
        if tunnel is None:
            self.record(503, body=command, extra={"error": "no_idle_tunnel"})
            self.send_json(503, {"ok": False, "error": "no_idle_tunnel"})
            self.close_connection = True
            return
        with self.hub.lock:
            heartbeat_count = self.hub.heartbeat_count
            last_heartbeat = self.hub.last_heartbeat
            scanning = (
                last_heartbeat.get("scanning")
                if isinstance(last_heartbeat, dict)
                else None
            )
        self.record(200, body=command, extra={"tunnel": tunnel.identifier})
        tunnel.io_lock.acquire()
        response_started = False
        try:
            tunnel.sock.sendall((json.dumps(command) + "\n").encode("utf-8"))
            tunnel.sock.settimeout(45.0)
            operation = command.get("op")
            line_limit = MAX_REPLY_BYTES if operation == "extract_subs" else 8192
            reply = tunnel.rfile.readline(line_limit + 1)
            if not reply or len(reply) > line_limit or not reply.endswith(b"\n"):
                raise OSError("invalid tunnel reply")
            try:
                parsed = json.loads(reply)
            except (ValueError, UnicodeDecodeError):
                parsed = None
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            if scanning is True:
                scanning_header = "true"
            elif scanning is False:
                scanning_header = "false"
            else:
                scanning_header = "unknown"
            self.send_header("X-E2E-Scanning", scanning_header)
            self.send_header("X-E2E-Heartbeat-Count", str(heartbeat_count))
            self.send_header("Connection", "close")
            self.end_headers()
            response_started = True
            self.wfile.write(reply)
            self.wfile.flush()
            if (
                operation == "range"
                and isinstance(parsed, dict)
                and parsed.get("ok") is True
            ):
                length = parsed.get("length")
                if isinstance(length, bool) or not isinstance(length, int) or length < 0:
                    return
                remaining = length
                while remaining > 0:
                    chunk = tunnel.rfile.read(min(65536, remaining))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    self.wfile.flush()
                    remaining -= len(chunk)
        except Exception:
            if not response_started:
                try:
                    self.send_json(502, {"ok": False, "error": "tunnel_failed"})
                    self.close_connection = True
                except OSError:
                    pass
        finally:
            tunnel.io_lock.release()
            self.hub.release(tunnel)
            self.close_connection = True


def healthcheck() -> int:
    ca_file = os.environ.get("E2E_CA_FILE", "/certs/ca.crt")
    port = int(os.environ.get("E2E_LISTEN_PORT", "8443"))
    context = ssl.create_default_context(cafile=ca_file)
    url = f"https://127.0.0.1:{port}/bridge/health"
    try:
        with urllib.request.urlopen(url, context=context, timeout=2) as response:
            value = json.loads(response.read())
            return 0 if response.status == 200 and value.get("ok") is True else 1
    except Exception:
        return 1


def main() -> int:
    if "--healthcheck" in sys.argv:
        return healthcheck()
    token = os.environ.get("E2E_DONOR_TOKEN", "")
    certificate_dir = Path(os.environ.get("E2E_CERT_DIR", "/certs"))
    host = os.environ.get("E2E_HUB_HOST", "hub")
    listen_host = os.environ.get("E2E_LISTEN_HOST", "0.0.0.0")
    port = int(os.environ.get("E2E_LISTEN_PORT", "8443"))
    try:
        make_certificates(certificate_dir, host)
        records = RequestLog(certificate_dir / "requests.jsonl", token)
        hub = HubState(token, records)
        tls_context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls_context.minimum_version = ssl.TLSVersion.TLSv1_2
        tls_context.set_alpn_protocols(["http/1.1"])
        tls_context.load_cert_chain(
            certfile=str(certificate_dir / "server.crt"),
            keyfile=str(certificate_dir / "server.key"),
        )
        server = HubHTTPServer((listen_host, port), HubHandler, tls_context, hub)
    except Exception as exc:
        print(f"mock hub startup failed: {type(exc).__name__}", file=sys.stderr)
        return 1

    def stop_signal(_signum, _frame) -> None:
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop_signal)
    signal.signal(signal.SIGINT, stop_signal)
    print(f"mock hub listening on {listen_host}:{port}", flush=True)
    try:
        server.serve_forever(poll_interval=0.2)
    finally:
        hub.close_all()
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
