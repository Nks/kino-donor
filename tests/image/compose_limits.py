"""Compares what check_compose in smoke.sh reads with the limits in README.md and docs/settings.md."""

import json
import sys

MIB = 1024 * 1024
LOCKED = {
    "user": "1000:1000",
    "read_only": True,
    "cap_drop": ["ALL"],
    "security_opt": ["no-new-privileges:true"],
    "cpus": 2,
}
EXPECTED = {
    "kino-donor": LOCKED
    | {
        "mem_limit": 448 * MIB,
        "memswap_limit": 448 * MIB,
        "pids_limit": 128,
        "tmpfs": ["/tmp:size=96m,nr_inodes=1024,noexec,nosuid,nodev"],
        "secrets": ["donor_token"],
        "volumes": [
            ("bind", "/media/movies", True, {"create_host_path": False}),
            ("bind", "/media/tv", True, {"create_host_path": False}),
            ("volume", "/state", False, None),
        ],
    },
    # No token and no films.
    "relay": LOCKED
    | {"mem_limit": 128 * MIB, "memswap_limit": 128 * MIB, "pids_limit": 160},
}
# Every other key, such as ports, cap_add or privileged, is a difference.
FREE = {
    "command",
    "depends_on",
    "entrypoint",
    "healthcheck",
    "image",
    "logging",
    "networks",
    "restart",
}

# Another one could weaken the agent, such as LANDLOCK or ALLOW_ROOT.
SETTINGS = {
    "ACTIVE_HOURS": "",
    "CHILD_MEMORY_LIMIT_MB": "320",
    "DAILY_LIMIT_GB": "0",
    "DONOR_TOKEN_FILE": "/run/secrets/donor_token",
    "MAX_ACTIVE_TRANSFERS": "8",
    "MONTHLY_LIMIT_GB": "0",
    "MOVIES_DIR": "/media/movies",
    "PLEDGED_MBPS": "300",
    "TV_DIR": "/media/tv",
    "TZ": "UTC",
}
PARANOID_SETTINGS = {"HUB_RELAY": "relay", "PARANOID_MODE": "true"}


def mount(volume):
    return (
        volume["type"],
        volume["target"],
        volume.get("read_only", False),
        volume.get("bind"),
    )


def limits(service, as_written):
    found = {
        key: value
        for key, value in service.items()
        if key not in FREE and value is not None
    }
    for key in ("mem_limit", "memswap_limit"):
        if key in found:
            found[key] = int(found[key])
    if "secrets" in found:
        found["secrets"] = [secret["source"] for secret in found["secrets"]]
    if "volumes" in found:
        found["volumes"] = [mount(volume) for volume in as_written["volumes"]]
    return found


services, written = (config["services"] for config in json.load(sys.stdin))
wanted = sys.argv[1:]
EXPECTED["kino-donor"]["environment"] = SETTINGS | (
    PARANOID_SETTINGS if "relay" in wanted else {}
)
wrong = sorted(services) != sorted(wanted)
if wrong:
    print(f"services: {sorted(services)}, expected {sorted(wanted)}")
for name in wanted:
    found = limits(services.get(name, {}), written.get(name, {}))
    expected = EXPECTED[name]
    for key in sorted(found.keys() | expected.keys()):
        if found.get(key) != expected.get(key):
            print(f"{name}: {key} is {found.get(key)}, expected {expected.get(key)}")
            wrong = True
sys.exit(wrong)
