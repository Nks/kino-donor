#!/usr/bin/env python3
"""Namespace-aware metric readers for the E2E helper containers."""

from __future__ import annotations

import os
from pathlib import Path
import sys


def read_uint(path: Path) -> int:
    try:
        raw = path.read_text(encoding="ascii").strip()
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(f"cannot read {path}") from exc
    if not raw or not raw.isascii() or not raw.isdigit():
        raise RuntimeError(f"invalid unsigned integer in {path}")
    return int(raw)


def read_stat(path: Path, key: str) -> int:
    try:
        lines = path.read_text(encoding="ascii").splitlines()
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(f"cannot read {path}") from exc
    for line in lines:
        fields = line.split()
        if len(fields) >= 2 and fields[0] == key:
            value = fields[1]
            if value.isascii() and value.isdigit():
                return int(value)
            raise RuntimeError(f"invalid {key} in {path}")
    raise RuntimeError(f"missing {key} in {path}")


def matching_cgroups(agent_id: str) -> list[Path]:
    if len(agent_id) != 64 or any(
        char not in "0123456789abcdefABCDEF" for char in agent_id
    ):
        raise RuntimeError("agent container id is not a full Docker id")
    matches = []
    for directory, _, _ in os.walk("/sys/fs/cgroup"):
        if agent_id.lower() in directory.lower():
            matches.append(Path(directory))
    if not matches:
        raise RuntimeError("agent cgroup was not found by full container id")
    return matches


def cgroup_values(agent_id: str) -> tuple[int, int, int, int, int]:
    matches = matching_cgroups(agent_id)
    v2 = [
        directory
        for directory in matches
        if (directory / "memory.current").is_file()
        or (directory / "cpu.stat").is_file()
    ]
    if v2:
        if len(v2) != 1:
            raise RuntimeError("agent cgroup v2 path is ambiguous")
        directory = v2[0]
        return (
            read_uint(directory / "memory.current"),
            read_stat(directory / "memory.stat", "anon"),
            read_uint(directory / "memory.peak"),
            read_stat(directory / "cpu.stat", "usage_usec"),
            read_stat(directory / "memory.stat", "inactive_file"),
        )

    memory = [
        directory
        for directory in matches
        if (directory / "memory.usage_in_bytes").is_file()
    ]
    cpu = [
        directory
        for directory in matches
        if (directory / "cpuacct.usage").is_file()
    ]
    if len(memory) != 1 or len(cpu) != 1:
        raise RuntimeError("agent cgroup v1 controllers were not found")
    memory_dir = memory[0]
    cpu_dir = cpu[0]
    cpu_ns = read_uint(cpu_dir / "cpuacct.usage")
    return (
        read_uint(memory_dir / "memory.usage_in_bytes"),
        read_stat(memory_dir / "memory.stat", "anon"),
        read_uint(memory_dir / "memory.max_usage_in_bytes"),
        cpu_ns // 1000,
        read_stat(memory_dir / "memory.stat", "total_inactive_file"),
    )


def fd_count() -> int:
    try:
        entries = os.listdir("/proc/1/fd")
    except OSError as exc:
        raise RuntimeError("cannot list /proc/1/fd") from exc
    if not entries:
        raise RuntimeError("no open descriptors found in /proc/1/fd")
    return len(entries)


def rss_values() -> tuple[int, int]:
    status = Path("/proc/1/status")
    return read_stat(status, "VmRSS:") * 1024, read_stat(status, "VmHWM:") * 1024


def main() -> int:
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "cgroup":
            values = cgroup_values(sys.argv[2])
            for key, value in zip(
                ("memory_total", "memory_anon", "memory_peak", "cpu_usage", "memory_cache"),
                values,
            ):
                print(f"{key}={value}")
            return 0
        if len(sys.argv) == 2 and sys.argv[1] == "fd":
            print(fd_count())
            return 0
        if len(sys.argv) == 2 and sys.argv[1] == "rss":
            rss, peak = rss_values()
            print(f"rss={rss}\nrss_peak={peak}")
            return 0
    except Exception as exc:
        print(f"metrics reader failed: {exc}", file=sys.stderr)
        return 1
    print("usage: metrics.py cgroup FULL_CONTAINER_ID | metrics.py fd | metrics.py rss", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
