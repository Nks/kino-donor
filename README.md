# kino-donor

## What it is

`kino-donor` 3.0.0 is an unofficial Rust re-implementation of the Python donor agent, version 2.2-hardened. It lends bandwidth from a film library to the kino.vas3k.cloud hub over outbound connections. It catalogues the configured movie and TV folders and serves only catalogued media and subtitles under local limits.

## Install

From a checkout containing `compose.yaml`:

1. Create `donor_token.txt` next to `compose.yaml` and put only the donor token in it. Keep it private and do not commit it. The supplied Compose file reads it as a Docker secret and sets `DONOR_TOKEN_FILE=/run/secrets/donor_token`. The agent warns if the file is readable by group or others.
2. Set `MOVIES_HOST_DIR` and `TV_HOST_DIR` if your library is not in `./media/movies` and `./media/tv`. These are host paths used by Compose. The container paths remain `MOVIES_DIR=/media/movies` and `TV_DIR=/media/tv`.
3. Start the service with `docker compose up -d`.

The supplied `compose.yaml` uses `ghcr.io/nks/kino-donor:3`, `restart: unless-stopped`, and `user: "1000:1000"`. It makes the root filesystem read-only, drops all capabilities, sets `no-new-privileges:true`, mounts both media folders read-only, and keeps `/state` in the `kino-state` volume. It also caps memory at 256 MB, caps memory plus swap at 256 MB, and limits the container to 2 CPUs and 128 PIDs. `/tmp` is a 64 MB `noexec,nosuid,nodev` tmpfs. Docker logs are capped at 10 MB per file with three files retained.

For one container without Compose, pre-create the token file and host media directories, then run this line. Replace the `$PWD` paths if your library is elsewhere:

```sh
docker run -d --name kino-donor --restart unless-stopped --user 1000:1000 --read-only --cap-drop ALL --security-opt no-new-privileges:true --tmpfs /tmp:size=64m,noexec,nosuid,nodev --memory 256m --memory-swap 256m --cpus 2 --pids-limit 128 --log-driver json-file --log-opt max-size=10m --log-opt max-file=3 --env DONOR_TOKEN_FILE=/run/secrets/donor_token --env MOVIES_DIR=/media/movies --env TV_DIR=/media/tv --env PLEDGED_MBPS=300 --env MAX_ACTIVE_TRANSFERS=8 --env DAILY_LIMIT_GB=0 --env MONTHLY_LIMIT_GB=0 --env ACTIVE_HOURS= --env TZ=UTC --mount type=bind,src="$PWD/donor_token.txt",dst=/run/secrets/donor_token,readonly --mount type=bind,src="$PWD/media/movies",dst=/media/movies,readonly --mount type=bind,src="$PWD/media/tv",dst=/media/tv,readonly --mount type=volume,src=kino-state,dst=/state ghcr.io/nks/kino-donor:3
```

The token bind mount is read-only. The media bind mounts are read-only too; `/state` and `/tmp` are the writable locations. The UID/GID in `user:` or `--user` must be able to read the token and library and write the state volume.

*Command implementations are being added separately. The command examples below describe the intended 3.0.0 interface; no command output is shown yet.*

## Moving from the Python container

The donor-specific Python variable names stay, including the bandwidth aliases:

```text
HUB_URL, ALLOW_INSECURE_HTTP, DONOR_TOKEN, DONOR_TOKEN_FILE,
PLEDGED_MBPS, RATE_LIMIT_MBPS, MAX_MBPS, RATE_LIMIT_ENABLED,
POOL_SIZE, MAX_ACTIVE_TRANSFERS, MAX_SUB_EXTRACTIONS,
TRANSFER_SEMAPHORE_TIMEOUT_SEC, HEARTBEAT_INTERVAL_SEC,
RESCAN_INTERVAL_SEC, MTIME_CHECK_INTERVAL_SEC,
CATALOG_REFRESH_INTERVAL_SEC, PAUSED_CATALOG_RETRY_SEC,
PROBE_CACHE_FLUSH_EVERY, PROBE_FAIL_RETRY_SEC, SUB_FAIL_RETRY_SEC,
POOL_BACKOFF_BASE_SEC, POOL_BACKOFF_MAX_SEC, AUTH_REVOKED_RETRY_SEC,
MOVIES_DIR, TV_DIR, EXCLUDE_DIRS, PLEX_DB, JELLYFIN_DB,
PROBE_CACHE, ALLOWLIST_CACHE, LOG_LEVEL
```

All other Rust variables in the table below are new controls. Two compatibility details need attention: `ALLOWLIST_CACHE` is accepted but ignored with a warning, and `PROBE_CACHE` supplies the parent directory as `STATE_DIR` only when `STATE_DIR` is unset. Python's implicit cache discovery through `HOME` and XDG variables is not carried over; choose `STATE_DIR` and the state volume explicitly.

The process no longer runs as root by default. The image uses `USER 65532:65532`, Compose uses `user: "1000:1000"`, and `ALLOW_ROOT` defaults to `false`. Pick a UID:GID that can read your token and library and write `/state`; use that value in `user:` or `--user`. Do not use UID 0 unless you deliberately set `ALLOW_ROOT=true` and accept the additional risk.

A file that the chosen user cannot read is not published. The agent does not temporarily become root to read it. Use `check-config` and `scan` to see unreadable roots and excluded files before relying on the catalog.

## Your limits

These are configuration controls, not measurements. Defaults are shown with the example.

| Control | Behaviour and default | Short example |
| --- | --- | --- |
| Bandwidth | `PLEDGED_MBPS` defaults to `300` Mbps and is a shared limit, not a per-stream limit. `RATE_LIMIT_ENABLED` defaults to `true`; `0` or `false` disables enforcement. `RATE_LIMIT_MBPS` and `MAX_MBPS` are parser aliases. | `PLEDGED_MBPS=100` |
| Streams | `POOL_SIZE=8` keeps 8 idle outbound tunnels (allowed range 2–24). `MAX_ACTIVE_TRANSFERS=8` limits range transfers, `MAX_SUB_EXTRACTIONS=2` limits subtitle jobs, and `TRANSFER_SEMAPHORE_TIMEOUT_SEC=2.0` is the wait before a `busy` reply. | `MAX_ACTIVE_TRANSFERS=4` |
| Daily quota | `DAILY_LIMIT_GB=0` means unlimited. A positive value is a decimal-GB (10^9-byte) cap for the current day. | `DAILY_LIMIT_GB=50` |
| Monthly quota | `MONTHLY_LIMIT_GB=0` means unlimited. A positive value is a decimal-GB cap for the current calendar month. | `MONTHLY_LIMIT_GB=500` |
| Active hours | `ACTIVE_HOURS` is empty by default, meaning always. It accepts comma-separated `HH:MM-HH:MM` windows, including windows that cross midnight. `TZ` defaults to `UTC` and selects the IANA time zone. | `ACTIVE_HOURS=01:00-18:00`, `TZ=UTC` |
| Pause and resume | `pause` creates `STATE_DIR/paused`; `resume` removes it. The owner pause survives a restart, and both commands can be repeated. | `pause`, then `resume` |
| Stats | `stats` and `stats --json` report today's and this month's traffic, limits, state, active streams, observed speed, file counts, and last heartbeat from `usage.json` and `status.json`. They also say when the agent is not running. | `stats --json` |
| Excluded folders | `EXCLUDE_DIRS` defaults to empty. Its comma-, semicolon-, or newline-separated patterns are case-insensitive. `.kinoignore` files add scoped rules; junk paths are excluded as well. | `EXCLUDE_DIRS=Extras,*.sample` |
| Access log | `ACCESS_LOG` defaults to `true` (`1`). It writes one info line per served range or subtitle request with kind, path, start, bytes, duration, speed, and result. Control characters in names are escaped. | `ACCESS_LOG=1`, `LOG_FORMAT=json` |

For example, with the Compose service running:

```sh
docker compose exec kino-donor /kino-donor pause
docker compose exec kino-donor /kino-donor resume
docker compose exec kino-donor /kino-donor stats
docker compose exec kino-donor /kino-donor stats --json
```

A quota, active-hours, or owner pause makes the donor offline for the hub: it stops heartbeats, closes idle tunnels, refuses new tunnels, and stops a running transfer at its next chunk. `resume` clears only the owner pause; a quota or the active-hours window must also allow serving. An intentionally paused agent is still considered healthy by the health check. Usage counters are kept in `STATE_DIR/usage.json`.

A short `.kinoignore` example, placed in `/media/movies/.kinoignore`, is:

```text
/trailers/
*.sample
```

Patterns are relative to the folder containing the file. A leading slash anchors a pattern and a trailing slash restricts it to directories. An empty `.kinoignore` or a `*` line skips that folder; an unreadable ignore file also fails closed by skipping it.

## What it can and cannot do to your machine

### Network and files

- The agent makes outbound connections to `HUB_URL`; it does not open an inbound listener, web UI, or metrics port. HTTPS is required unless `ALLOW_INSECURE_HTTP=true` is deliberately enabled for local testing.
- Media payload reads are limited to regular files admitted to the catalog and their subtitle sidecars or embedded tracks under `MOVIES_DIR` and `TV_DIR`. Compose mounts both directories read-only and the agent does not write there.
- The scanner also reads `.kinoignore` files and NFO metadata. Optional Plex and Jellyfin databases are opened only at the configured `PLEX_DB` and `JELLYFIN_DB` paths, read-only.
- Root-relative opens, regular-file checks, and rejection of absolute symlinks keep requests inside the two roots. Relative links that stay inside a root can work; an absolute link is not followed even when its target is inside that root.

### What leaves the machine

When the catalog is uploaded, it contains the media kind, relative path, size, resolution and dimensions, duration, probe tags blob, bitrate, provider IDs (IMDb, TMDb, TVDb), and a probe-failure flag. It does not contain the host's absolute library path.

When the hub requests playback or subtitles, the requested video byte range or extracted subtitle is sent over the outbound connection as well. The hub therefore sees both published metadata and the content you choose to serve.

### FFmpeg and ffprobe

The 3.0.0 sandbox contract re-executes `/proc/self/exe` through the hidden `sandbox-exec` command for every ffprobe or ffmpeg run. The child gets address-space, CPU, file-size, open-file, and core-dump limits, low priority and OOM settings, an empty environment, its own process group, a wall-clock timeout, and capped output.

Landlock denies TCP and file access other than the binary and one output directory. Seccomp denies sockets, fork, and signals to other processes. The media file is passed on standard input; ffprobe and ffmpeg read it through the `fd:` protocol with an `fd` whitelist, so the child is not given a media path. The image builds FFmpeg 9.1 with networking disabled and a minimal protocol and codec set.

The container adds a read-only root filesystem, dropped capabilities, `no-new-privileges`, and memory, CPU, and PID limits. These controls reduce exposure; they do not make untrusted media or a malicious hub harmless.

### What the hub operator can still do

The hub operator can request any catalogued video or byte range and can request subtitle extraction. That can consume your pledged bandwidth and the container's CPU and disk resources. The operator can also receive the catalog metadata and the content served in response to requests.

The protocol is not a general shell or arbitrary-file-read interface. It cannot directly write your library, but the sandbox and container controls should not be treated as a guarantee against every malicious client or crafted media file.

## All variables

The Rust binary reads these variables once at startup. `MOVIES_HOST_DIR` and `TV_HOST_DIR` are Compose-only host-path settings; all other rows are Rust settings. To pass another setting through the supplied Compose file, add it under `services.kino-donor.environment`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `HUB_URL` | `https://kino.vas3k.cloud` | Hub base URL; HTTPS is required unless insecure HTTP is explicitly allowed. |
| `ALLOW_INSECURE_HTTP` | `false` | Permit an `http://` hub URL for local testing. |
| `DONOR_TOKEN_FILE` | Unset in Rust; Compose sets `/run/secrets/donor_token` | Read the token from this file. This takes precedence over `DONOR_TOKEN`. |
| `DONOR_TOKEN` | Unset; required when no token file is used | Supply the donor token directly. It is redacted from configuration output. |
| `PLEDGED_MBPS` | `300` | Pledged and enforced bandwidth in Mbps. `RATE_LIMIT_MBPS` and `MAX_MBPS` are fallback aliases; `0` disables enforcement. |
| `RATE_LIMIT_ENABLED` | `true` | Enable bandwidth enforcement when the pledge is positive. |
| `POOL_SIZE` | `8` (minimum 2, maximum 24) | Number of idle outbound tunnels to keep open. |
| `MAX_ACTIVE_TRANSFERS` | `8` (minimum 1) | Maximum concurrent range transfers. |
| `MAX_SUB_EXTRACTIONS` | `2` (minimum 1) | Maximum concurrent subtitle extractions. |
| `TRANSFER_SEMAPHORE_TIMEOUT_SEC` | `2.0` seconds | Wait for a transfer permit before returning `busy`. |
| `HEARTBEAT_INTERVAL_SEC` | `60` seconds | Heartbeat period. |
| `RESCAN_INTERVAL_SEC` | `86400` seconds | Full catalog rescan period. |
| `MTIME_CHECK_INTERVAL_SEC` | `3600` seconds | Interval for cheap directory-change checks. |
| `CATALOG_REFRESH_INTERVAL_SEC` | `86400` seconds | Interval for re-sending an unchanged catalog. |
| `PAUSED_CATALOG_RETRY_SEC` | `600` seconds | Retry delay while the hub reports a pause. |
| `PROBE_CACHE_FLUSH_EVERY` | `25` | Probe records between state flushes. |
| `PROBE_FAIL_RETRY_SEC` | `600` seconds | Delay before retrying a failed probe. |
| `SUB_FAIL_RETRY_SEC` | `1800` seconds | Delay before retrying a failed subtitle extraction. |
| `POOL_BACKOFF_BASE_SEC` | `1.0` seconds | Lower reconnect-backoff bound. |
| `POOL_BACKOFF_MAX_SEC` | `60.0` seconds | Upper reconnect-backoff bound. |
| `AUTH_REVOKED_RETRY_SEC` | `300` seconds | Retry delay after authentication is revoked. |
| `MOVIES_DIR` | `/media/movies` | Movie root inside the container. |
| `TV_DIR` | `/media/tv` | TV root inside the container. |
| `EXCLUDE_DIRS` | Empty | Case-insensitive exclusion patterns. |
| `PLEX_DB` | Unset | Optional Plex database path, opened read-only. |
| `JELLYFIN_DB` | Unset | Optional Jellyfin database path, opened read-only. |
| `PROBE_CACHE` | Unset | Legacy path. If `STATE_DIR` is unset, its parent directory supplies the state directory. |
| `ALLOWLIST_CACHE` | Unset | Ignored with a warning; it has no effect. |
| `LOG_LEVEL` | `INFO` | Log verbosity; accepts `OFF`, `ERROR`/`CRITICAL`/`FATAL`, `WARN`/`WARNING`, `INFO`, `DEBUG`, and `TRACE`/`NOTSET`. |
| `STATE_DIR` | `/state` | Writable persistent state. If unset and `PROBE_CACHE` is set, its parent is used; a bare cache filename gives `.`. |
| `TMPDIR` | `/tmp` | Scratch space and the location of the health-check status file. |
| `LOG_FORMAT` | `text` | `text` or `json`. |
| `FFMPEG_PATH` | `/usr/local/bin/ffmpeg` | Absolute path to ffmpeg. |
| `FFPROBE_PATH` | `/usr/local/bin/ffprobe` | Absolute path to ffprobe. |
| `PROBE_TIMEOUT_SEC` | `20` seconds | ffprobe wall-clock timeout. |
| `SUB_MIN_READ_MBYTES_PER_SEC` | `30` | Assumed minimum read speed used for subtitle timeouts. |
| `SUB_TIMEOUT_MAX_SEC` | `3600` seconds | Maximum subtitle extraction timeout. |
| `SCAN_YIELD_TO_STREAMS` | `true` | Yield scanning work while transfers are active. |
| `ROOT_MISSING_GRACE_SEC` | `21600` seconds | Time to retain the last good entries for a missing or unreadable root. |
| `HUB_CA_FILE` | Unset | Optional PEM CA file for a private hub CA. |
| `LANDLOCK` | `auto` | `auto`, `off`, or `require`. |
| `ALLOW_ROOT` | `false` | Permit running as UID 0. |
| `CHILD_MEMORY_LIMIT_MB` | `512` (minimum 64) | Address-space limit for each ffmpeg or ffprobe child; this is separate from the container memory limit. |
| `DAILY_LIMIT_GB` | `0` | Daily decimal-GB quota; `0` or unset means unlimited. |
| `MONTHLY_LIMIT_GB` | `0` | Monthly decimal-GB quota; `0` or unset means unlimited. |
| `ACTIVE_HOURS` | Empty | Comma-separated active windows; empty means always. |
| `TZ` | `UTC` | IANA time zone used for quotas and active hours. |
| `ACCESS_LOG` | `true` | Enable the per-request access log. |
| `MOVIES_HOST_DIR` | `./media/movies` | Compose host directory mounted at `MOVIES_DIR`; Compose only. |
| `TV_HOST_DIR` | `./media/tv` | Compose host directory mounted at `TV_DIR`; Compose only. |

Booleans accept `1`/`0`, `true`/`false`, `yes`/`no`, and `on`/`off`, case-insensitively. Malformed typed values are configuration errors with exit code 2; values outside the supported numeric ranges are clamped with a warning where the parser supports clamping. `PLEDGED_MBPS` keeps Python's lenient leading-number parsing, including a comma decimal mark and ignored trailing text, and falls back to `300` when no number is found. The supplied Compose file sets `PLEDGED_MBPS` to `300` when it is empty, so use `PLEDGED_MBPS` with that file rather than relying on an alias to override it.

## Check before you trust

Run the owner checks without starting a hub connection:

```sh
docker compose run --rm kino-donor scan
docker compose run --rm kino-donor check-config
```

`scan` walks once with the real exclusion rules, lists each path that would be published with its size, then lists exclusions and totals. It writes nothing to `STATE_DIR`. `check-config` prints the effective configuration without the token, reports whether each media root is readable and why it is not, checks whether `STATE_DIR` is writable, finds both media tools, and reports the kernel's Landlock support. It exits 1 when the normal run would not start. Neither command needs the hub token or network access.

With no command, the binary runs the agent. An unknown command or option prints usage to stderr and exits 2. `version` prints the version, and `healthcheck` is the command used by the container health check.

Verify a release signature with cosign v4.1.4 and the release workflow identity. Replace `<release-digest>` with the digest from the signed GitHub release:

```sh
cosign verify --certificate-identity 'https://github.com/Nks/kino-donor/.github/workflows/release.yml@refs/tags/v3.0.0' --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' 'ghcr.io/nks/kino-donor@sha256:<release-digest>'
```

For a pinned installation, use that same digest in `compose.yaml`:

```yaml
image: ghcr.io/nks/kino-donor@sha256:<release-digest>
```

A signature verifies the release identity; it does not replace checking your library permissions and configuration.

## Troubleshooting

- **Unreadable library:** Check the host permissions and the UID/GID in `user:` or `--user`. The chosen user must be able to traverse the mount and read each file. `check-config` reports unreadable roots and `scan` shows what is excluded. An unreadable file is not published, and the agent does not use root as a fallback.
- **State not writable:** Give the same UID/GID write access to `STATE_DIR`, normally the `kino-state` volume at `/state`. Do not mount the state directory read-only or point it at a media mount. `check-config` reports the problem; the agent does not silently choose another state directory.
- **401 or 403:** Check that the token file is present, readable, and contains the current token. `DONOR_TOKEN_FILE` wins over `DONOR_TOKEN`. Authentication revocation can trigger the `AUTH_REVOKED_RETRY_SEC` backoff, whose default is 300 seconds. Never put the token in `HUB_URL` or a log message.
- **Old NAS kernels without Landlock:** `LANDLOCK=auto` is the default and is best-effort where Landlock is unavailable. `LANDLOCK=require` refuses to continue if the required sandbox cannot be applied; `LANDLOCK=off` explicitly disables Landlock. `check-config` reports kernel support so you can choose deliberately.

## Build it yourself

The image is Linux-only and uses a multi-stage Dockerfile. Build the local image with:

```sh
docker build --tag kino-donor:local .
```

For a Rust build matching the Dockerfile's Rust 1.100.0 toolchain:

```sh
cargo +1.100.0 build --release --locked
```

`Cargo.lock` is committed, and the build uses `--locked`. The Dockerfile pins the base images and the FFmpeg source checksum. CI builds amd64 and arm64 images on native runners and produces SBOM and provenance before signing the release digest.

The checked-in `rust-toolchain.toml` and `scripts/check.Dockerfile` currently select Rust 1.88.0, while the Dockerfile selects 1.100.0. Align those local check files before treating the local check script as equivalent to the image build.

## Licence and FFmpeg notice

The project is distributed under the MIT licence; see `LICENSE` in the release source. The image includes project and third-party notices under `/licenses/`.

FFmpeg 9.1 is included under the GNU LGPL v2.1 notice. The build uses the pinned source archive `https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz` with SHA-256 `1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433`. The image includes `/licenses/ffmpeg/COPYING.LGPLv2.1`, `SOURCE`, `VERSION`, and `CONFIGURE` with the source and build details. FFmpeg's GPL and nonfree components are disabled in this build.
