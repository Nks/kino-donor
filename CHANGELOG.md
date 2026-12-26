# Changelog

## 3.0.0

Differences from the Python 2.2-hardened agent:

- Replaced the Python agent with a Rust 3.0.0 binary in a scratch-based image. The image defaults to UID/GID 65532, Compose uses 1000:1000, and root requires an explicit `ALLOW_ROOT=true`.
- Added a read-only root filesystem, dropped capabilities, `no-new-privileges`, read-only media mounts, and container memory, CPU, PID, tmpfs, and log limits.
- Confined media access to root-relative regular files. Absolute symlinks are rejected even when their targets are inside the root, unlike the Python behaviour.
- Added persistent catalog, publish, directory, and journal state, with atomic catalog, publish, and directory writes and private file permissions.
- Added daily and monthly decimal-GB quotas, active hours with `TZ`, owner pause and resume, `stats [--json]`, and per-request access logging.
- Added the FFmpeg and ffprobe sandbox contract: re-exec, resource limits, Landlock, seccomp, empty environments, process-group timeouts, capped output, standard-input media, and a network-disabled minimal FFmpeg build.
- Changed the shared rate limiter's burst behaviour and separated observed throughput from the configured pledge.
- Limited Plex and Jellyfin lookups to the configured database paths and required size matches for partial path matches.
- Kept the Python donor variable names, but made configuration parsing stricter, ignored `ALLOWLIST_CACHE` with a warning, and made `PROBE_CACHE` supply the default state directory when `STATE_DIR` is unset.
- Added digest-pinned base images and FFmpeg source, release SBOM and provenance, and keyless cosign signing.

Command output and performance measurements are not included yet. Several runtime modules are still being merged on separate branches, so this is not an integrated-build verification statement.
