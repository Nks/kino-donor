"""Compares what `docker compose config --format json` prints with the limits that README.md promises."""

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
            ("bind", "/media/movies", True, False),
            ("bind", "/media/tv", True, False),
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
FREE_SETTINGS = {
    "ACTIVE_HOURS",
    "CHILD_MEMORY_LIMIT_MB",
    "DAILY_LIMIT_GB",
    "DONOR_TOKEN_FILE",
    "HUB_RELAY",
    "MAX_ACTIVE_TRANSFERS",
    "MONTHLY_LIMIT_GB",
    "MOVIES_DIR",
    "PARANOID_MODE",
    "PLEDGED_MBPS",
    "TV_DIR",
    "TZ",
}


def mount(volume):
    bind = volume.get("bind", {})
    return (
        volume["type"],
        volume["target"],
        volume.get("read_only", False),
        bind.get("create_host_path"),
    )


def limits(service):
    found = {
        key: value
        for key, value in service.items()
        if key not in FREE and value is not None
    }
    settings = found.pop("environment", {}).keys() - FREE_SETTINGS
    if settings:
        found["environment"] = sorted(settings)
    for key in ("mem_limit", "memswap_limit"):
        if key in found:
            found[key] = int(found[key])
    if "secrets" in found:
        found["secrets"] = [secret["source"] for secret in found["secrets"]]
    if "volumes" in found:
        found["volumes"] = [mount(volume) for volume in found["volumes"]]
    return found


services = json.load(sys.stdin)["services"]
wanted = sys.argv[1:]
wrong = sorted(services) != sorted(wanted)
if wrong:
    print(f"services: {sorted(services)}, expected {sorted(wanted)}")
for name in wanted:
    found = limits(services.get(name, {}))
    expected = EXPECTED[name]
    for key in sorted(found.keys() | expected.keys()):
        if found.get(key) != expected.get(key):
            print(f"{name}: {key} is {found.get(key)}, expected {expected.get(key)}")
            wrong = True
sys.exit(wrong)
