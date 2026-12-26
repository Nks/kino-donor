#!/usr/bin/env python3
"""Turn the resolved compose service into arguments for docker create."""

from __future__ import annotations

import json
import sys


TARGETS = {"/media/movies", "/media/tv", "/state"}
SECRET = "/run/secrets/donor_token"
IGNORED = {"image", "networks", "command", "entrypoint"}


def arguments(service: dict) -> list[str]:
    left = {key: value for key, value in service.items() if value is not None}
    for key in IGNORED:
        left.pop(key, None)
    targets = {volume["target"] for volume in left.pop("volumes")}
    if targets != TARGETS:
        raise ValueError(f"unexpected volume targets: {sorted(targets)}")
    secrets = [secret["target"] for secret in left.pop("secrets")]
    if secrets != [SECRET]:
        raise ValueError(f"unexpected secrets: {secrets}")
    logging = left.pop("logging")
    result = [f"--log-driver={logging['driver']}"]
    result += [f"--log-opt={key}={value}" for key, value in logging["options"].items()]
    result += [f"--env={key}={value}" for key, value in left.pop("environment").items()]
    for key, option in (
        ("cap_drop", "cap-drop"), ("security_opt", "security-opt"), ("tmpfs", "tmpfs"),
    ):
        result += [f"--{option}={value}" for value in left.pop(key)]
    for key, option in (
        ("cpus", "cpus"), ("mem_limit", "memory"), ("memswap_limit", "memory-swap"),
        ("pids_limit", "pids-limit"), ("restart", "restart"), ("user", "user"),
    ):
        result.append(f"--{option}={left.pop(key)}")
    if left.pop("read_only") is True:
        result.append("--read-only")
    if left:
        raise ValueError(f"compose settings without an argument: {sorted(left)}")
    return result


def main() -> int:
    try:
        lines = arguments(json.load(sys.stdin)["services"]["kino-donor"])
        if any("\n" in line for line in lines):
            raise ValueError("a compose value has a line break")
    except (KeyError, TypeError, ValueError) as exc:
        print(f"compose settings not understood: {exc!r}", file=sys.stderr)
        return 1
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    sys.exit(main())
