# kino-donor

## What it is

`kino-donor` lends the bandwidth of your film library to the hub at kino.vas3k.cloud. It connects out to the hub, sends it a list of your films and series, and sends the parts of the files that the hub asks for, within limits that you set. It is an unofficial re-implementation in Rust of the Python donor agent, version 2.2.

## Install

You need Linux on amd64 or arm64, Docker with Compose, and a donor token. If there is no released image to pull yet, build it first (see "Build it yourself").

1. Put the token, and nothing else, into `donor_token.txt` next to `compose.yaml`. Do not commit this file. Make it readable for the container's user only:

   ```sh
   chmod 0400 donor_token.txt
   sudo chown 1000:1000 donor_token.txt
   ```

2. Tell Compose where your library is, in a file `.env` next to `compose.yaml`. Both folders must exist; Compose does not create them.

   ```text
   MOVIES_HOST_DIR=/srv/media/movies
   TV_HOST_DIR=/srv/media/tv
   PLEDGED_MBPS=100
   ```

3. If user 1000 cannot read the library, change `user:` in `compose.yaml` and the owner of the token file (see "Moving from the Python container").
4. Look at what would be published, then start:

   ```sh
   docker compose run --rm kino-donor check-config
   docker compose run --rm kino-donor scan
   docker compose up -d
   ```

Compose passes only these settings on from `.env` or your shell: `PLEDGED_MBPS`, `MAX_ACTIVE_TRANSFERS`, `DAILY_LIMIT_GB`, `MONTHLY_LIMIT_GB`, `ACTIVE_HOURS` and `TZ`. Add any other setting under `environment:` in `compose.yaml`. Settings are read once at the start; run `docker compose up -d` again after a change.

The same container without Compose, with the same restrictions:

```sh
docker run -d --name kino-donor --restart unless-stopped --user 1000:1000 --read-only --cap-drop ALL --security-opt no-new-privileges:true --tmpfs /tmp:size=96m,noexec,nosuid,nodev --memory 448m --memory-swap 448m --cpus 2 --pids-limit 128 --log-driver json-file --log-opt max-size=10m --log-opt max-file=3 --env DONOR_TOKEN_FILE=/run/secrets/donor_token --env CHILD_MEMORY_LIMIT_MB=320 --env PLEDGED_MBPS=100 --mount type=bind,src="$PWD/donor_token.txt",dst=/run/secrets/donor_token,readonly --mount type=bind,src=/srv/media/movies,dst=/media/movies,readonly --mount type=bind,src=/srv/media/tv,dst=/media/tv,readonly --mount type=volume,src=kino-state,dst=/state ghcr.io/nks/kino-donor:3
```

## Moving from the Python container

These variables keep their names and their meaning:

`HUB_URL`, `ALLOW_INSECURE_HTTP`, `DONOR_TOKEN`, `DONOR_TOKEN_FILE`, `PLEDGED_MBPS`, `RATE_LIMIT_MBPS`, `MAX_MBPS`, `RATE_LIMIT_ENABLED`, `POOL_SIZE`, `MAX_ACTIVE_TRANSFERS`, `MAX_SUB_EXTRACTIONS`, `TRANSFER_SEMAPHORE_TIMEOUT_SEC`, `HEARTBEAT_INTERVAL_SEC`, `RESCAN_INTERVAL_SEC`, `MTIME_CHECK_INTERVAL_SEC`, `CATALOG_REFRESH_INTERVAL_SEC`, `PAUSED_CATALOG_RETRY_SEC`, `PROBE_CACHE_FLUSH_EVERY`, `PROBE_FAIL_RETRY_SEC`, `SUB_FAIL_RETRY_SEC`, `POOL_BACKOFF_BASE_SEC`, `POOL_BACKOFF_MAX_SEC`, `AUTH_REVOKED_RETRY_SEC`, `MOVIES_DIR`, `TV_DIR`, `EXCLUDE_DIRS`, `PLEX_DB`, `JELLYFIN_DB`, `LOG_LEVEL`.

What changes:

- **Old cache files are not imported.** The first scan reads the details of every film again. `ALLOWLIST_CACHE` is ignored with a warning. `PROBE_CACHE` only names a folder: its parent is the state folder when `STATE_DIR` is not set.
- **Plex and Jellyfin databases are not searched for.** They are read only when `PLEX_DB` or `JELLYFIN_DB` names the file and you mount it, and only once at the start.
- **Wrong settings stop the start.** The Python agent used the default instead.
- **The process is not root any more.** The image runs as 65532:65532 and `compose.yaml` as 1000:1000. As root the agent refuses to start, unless you set `ALLOW_ROOT=1` (exactly `1`).

To pick `user:`, look at who owns the library:

```sh
ls -ln /srv/media/movies
```

The third and fourth columns are the user and group number. Use a pair that can read the files and enter the folders, and give the token file to the same user. If the state volume was already used by another user, it must be writable for the new one.

A file that this user cannot open is not published. The hub could ask for it and would only get errors, and the agent has no rights with which to get around the file's permissions.

## Your limits

| Control | What it does | Default | Example |
| --- | --- | --- | --- |
| Bandwidth | `PLEDGED_MBPS` is told to the hub and is the speed limit for all streams together, in megabits per second. `0`, or `RATE_LIMIT_ENABLED=false`, removes the limit. | `300` | `PLEDGED_MBPS=100` |
| Streams | `MAX_ACTIVE_TRANSFERS` limits the video transfers at one time, `MAX_SUB_EXTRACTIONS` the subtitle jobs. A request over the limit waits `TRANSFER_SEMAPHORE_TIMEOUT_SEC` and is then refused as busy. | `8`, `2` | `MAX_ACTIVE_TRANSFERS=3` |
| Daily quota | `DAILY_LIMIT_GB`, in GB of 10^9 bytes, for a calendar day in the time zone `TZ`. | `0`, no limit | `DAILY_LIMIT_GB=50` |
| Monthly quota | `MONTHLY_LIMIT_GB`, the same for a calendar month. | `0`, no limit | `MONTHLY_LIMIT_GB=500` |
| Active hours | `ACTIVE_HOURS`, one or more windows in the time zone `TZ`. The end is not included. A window may cross midnight; write midnight as `00:00`, not `24:00`. | empty, always | `ACTIVE_HOURS=01:00-08:00,22:00-00:00` |
| Pause | `pause` takes the agent offline until `resume`, also over a restart. | not paused | `pause` |
| Resume | `resume` ends the pause. A used-up quota or the active hours can still keep the agent offline. | | `resume` |
| Stats | `stats` shows the traffic of today and this month with the limits, whether the agent serves or why not, active streams, speed, number of files and the last heartbeat. It says so when the agent is not running. | | `stats --json` |
| Excluded folders | `EXCLUDE_DIRS`, names or paths separated by comma, semicolon or line break. Capital letters do not matter. | empty | `EXCLUDE_DIRS=Private,/Family/Videos` |
| `.kinoignore` | A file in the library with rules for its folder and everything below. | none | see below |
| Access log | `ACCESS_LOG` writes one line for each video or subtitle request: path, start, bytes, duration, speed and result. Refused requests are logged too. | `true` | `ACCESS_LOG=false` |

The commands work on the running container:

```sh
docker compose exec kino-donor /kino-donor pause
docker compose exec kino-donor /kino-donor resume
docker compose exec kino-donor /kino-donor stats
docker compose exec kino-donor /kino-donor stats --json
```

When you pause, when a quota is used up or outside the active hours, the agent sends no heartbeat, closes its connections and stops running transfers. It notices this within about a second. The container keeps running and counts as healthy.

The quotas and the speed limit cover what is sent through the tunnels: video data, subtitles and error replies. Heartbeats, the upload of the film list and the overhead of TLS are not counted. The counters are in `STATE_DIR/usage.json` and are saved every minute, after each GB and at a normal stop; if the process is killed, the traffic since the last save is not counted. When a quota is set and the counters cannot be saved, the agent stops serving until they can.

A `.kinoignore` file has one rule per line:

```text
# only in this folder
/Private/
# files with this ending, here and below
*.private.mkv
```

- A rule without `/` is compared with every name in the folder and below. A rule with `/` at the start or in the middle is a path that begins at the folder of the file. A rule that ends with `/` counts only for folders.
- `*` stands for any text, `?` for one character. Capital letters do not matter.
- A line with only `*` hides everything in the folder.
- An empty file hides its folder. In `MOVIES_DIR` or `TV_DIR` itself an empty file has no effect; use `*` there.
- A file that cannot be read, or is larger than 256 KB, hides its folder. In `MOVIES_DIR` or `TV_DIR` itself it hides all of that library.

The rules are checked again at every request, so a new rule stops playback at once. The list at the hub changes after the next check of the folders (`MTIME_CHECK_INTERVAL_SEC`, one hour) or a restart. A change of `EXCLUDE_DIRS` needs a restart.

Some things are never published: files other than mkv, mp4, m4v, avi, ts, webm and mov; files below 1 MiB; names that start with a dot; system folders such as `@eaDir`, `#recycle` and `$RECYCLE.BIN`; samples, extras, featurettes and trailers; links to folders and links that leave the library.

## What it can and cannot do to your machine

### Network

- The agent only makes outgoing connections. It opens no port and has no web page.
- It connects to the hub over HTTPS and asks your DNS server for the hub's address. Plain HTTP needs `ALLOW_INSECURE_HTTP=true`. It follows no redirects and ignores proxy variables.
- The hub can send three commands: ping, send a byte range of a file, and send the subtitles of a film. There is no command to run a program, to write a file or to list a folder.

After a lost connection the agent always waits before it connects again, and the waits are random, so that all donors do not return at the same moment:

- When connecting fails, it tries one connection at a time. The wait starts at `POOL_BACKOFF_BASE_SEC` (1 s) and doubles up to `POOL_BACKOFF_MAX_SEC` (60 s); each wait is a random 50 to 100 % of that. It goes back to the start only after a connection has lasted 5 s or carried a command.
- When the hub drops the idle connections, for example at a restart, the agent waits a random time of up to 3 s and opens one connection. When that works, the others follow one by one with random gaps.
- When the hub refuses the token, the agent waits `AUTH_REVOKED_RETRY_SEC` (300 s) and up to 20 % more.

### Files

- It reads the two media folders, which are mounted read-only: video files, subtitles, `.kinoignore` and `.nfo` files. It sends only files that are on its list and pass the rules again at the time of the request.
- A link works only when it is relative and stays inside its library folder. A link with an absolute target is not followed.
- It writes only to `/state` (film list, counters, pause) and `/tmp` (status file, subtitles in work).
- It reads the Plex and Jellyfin databases only when you name them, and never writes to them.

### What leaves your machine

- **The list:** for each film or episode whether it is a film or a series, the path inside the library folder, size, resolution, duration, bitrate, a flag if the details could not be read, IMDb, TMDB and TVDB numbers, and a fixed set of text tags from the file, such as title, comment, description and encoder. `scan` shows the paths; the tags you have to look at with a tool of your own.
- **The heartbeat:** version, pledged and measured speed, response time and whether a scan is running. The token goes with every contact.
- **On request:** any part of any file on the list, and the text subtitles in the film or beside it.
- **Always:** your IP address, and the times at which you are online.

Paths outside the library folders and the names of excluded files are not sent.

### The container

`compose.yaml` gives the container:

- a read-only file system, with `/state` and `/tmp` as the only writable places; `/tmp` is limited to 96 MB and no program can be started from it
- a normal user, no Linux capabilities, and no way to gain new rights
- at most 448 MB of memory without swap, 2 CPUs and 128 processes and threads
- at most three log files of 10 MB

The image holds three programs, `kino-donor`, `ffmpeg` and `ffprobe`, and licence texts. There is no shell and no package manager.

The container is on Docker's normal network. No setting in `compose.yaml` keeps it away from your local network; Landlock does that in part, see the next section.

### Landlock around the agent

Landlock is a part of the Linux kernel with which a program gives up rights for good. At the start the agent limits itself:

| Kernel | What is limited |
| --- | --- |
| 5.13 and later | Files. Reading: the media folders, the folders of `PLEX_DB`, `JELLYFIN_DB` and `PROBE_CACHE`, `HUB_CA_FILE`, `/etc/hosts` and `/etc/resolv.conf`. Writing: `STATE_DIR`, `TMPDIR`, `/dev/null` and existing files in `/proc`. Running: `ffmpeg`, `ffprobe` and itself. |
| 6.7 and later | Also TCP: connections only to the port of the hub and port 53, no listening. The limit is on the port, not on the address. |
| 6.12 and later | Also signals and abstract sockets to processes outside. |

`LANDLOCK=auto` takes what the kernel offers and continues without the rest. `LANDLOCK=require` refuses to start when the limits for files and TCP are not both there. `LANDLOCK=off` switches it off, also for `ffmpeg` and `ffprobe`. The line that begins with `landlock:` in the log shows what is in force. Landlock can also be missing on a new kernel, when it is not built in or not enabled, or when the container runtime blocks its system calls.

### ffmpeg and ffprobe

`ffprobe` reads the details of a film and `ffmpeg` takes out text subtitles. They read files that may come from anywhere, so each run is locked in further:

- The film is handed over as an open file. The programs do not get its path.
- They get no environment variables, so no token.
- Landlock leaves them no files but the program itself and, for `ffmpeg`, one folder for the result. From kernel 6.7 it also denies TCP. Without Landlock this part is missing and the rest stays.
- Seccomp, a filter of the kernel for system calls, lets through only a short list of calls. Not on it are network sockets, starting other processes, deleting or renaming files, mounting, and signals to other processes. It does not depend on Landlock and has no switch. When it cannot be set, the program is not started: films are then listed without details, and subtitles inside films are not available.
- Memory, processor time, the size of written files and the number of open files are limited. A run that takes too long is killed. Both run at the lowest priority.
- This build of FFmpeg has no network support and no decoders for video or audio.

### What this does not protect against

- **The hub's operator** sees the list and your IP address, can ask for every listed file in full, and can use all the bandwidth and quota that you allow.
- **Listing the wrong thing.** Whatever is in the two folders and not excluded is published. What was sent once cannot be taken back.
- **A fault in the kernel or in Docker.** All of the above depends on them.
- **A fault in the agent itself.** The agent holds the token and can read the whole media folders, also excluded files, and the databases you mount. Without Landlock's TCP limit it could also reach other machines on your network.
- **Someone with access to Docker on your machine**, who can read the token and change every setting.

## All variables

An empty value means the default. Times are in seconds. A value that cannot be read stops the start with exit code 2; a number outside its range is moved to the nearest limit, with a warning. Switches take `1`/`0`, `true`/`false`, `yes`/`no` and `on`/`off`; `ALLOW_ROOT` takes only `1`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `HUB_URL` | `https://kino.vas3k.cloud` | Address of the hub. |
| `ALLOW_INSECURE_HTTP` | `false` | Allow an `http://` address, for tests. The token then travels in the clear. |
| `HUB_CA_FILE` | not set | PEM file with certificate authorities for the hub. It replaces the built-in public ones. |
| `DONOR_TOKEN_FILE` | not set; Compose: `/run/secrets/donor_token` | File with the token. Wins over `DONOR_TOKEN`. |
| `DONOR_TOKEN` | not set | The token itself. Everybody who can inspect the container can read it; use the file. |
| `PLEDGED_MBPS` | `300` | Pledged speed and speed limit in Mbps; `0` means no limit. Text without a number at the start counts as `300`. |
| `RATE_LIMIT_MBPS`, `MAX_MBPS` | not set | Other names for `PLEDGED_MBPS`, used when it is not set. `compose.yaml` always sets it. |
| `RATE_LIMIT_ENABLED` | `true` | Enforce the speed limit. |
| `DAILY_LIMIT_GB` | `0` | Quota per day in GB; `0` means none. |
| `MONTHLY_LIMIT_GB` | `0` | Quota per month in GB; `0` means none. |
| `ACTIVE_HOURS` | empty | Windows `HH:MM-HH:MM`, separated by commas; empty means always. |
| `TZ` | `UTC` | Time zone for quotas and active hours, such as `Europe/Berlin`. |
| `MAX_ACTIVE_TRANSFERS` | `8` | Video transfers at one time, at least 1. |
| `MAX_SUB_EXTRACTIONS` | `2` | Subtitle jobs at one time, at least 1. |
| `TRANSFER_SEMAPHORE_TIMEOUT_SEC` | `2` | Wait for a free place before the answer "busy", at least 0.1. |
| `POOL_SIZE` | `8` | Idle connections kept open to the hub, 2 to 24. |
| `POOL_BACKOFF_BASE_SEC` | `1` | First wait after a failed connection, at least 0.1. |
| `POOL_BACKOFF_MAX_SEC` | `60` | Longest wait after failed connections, at least 1. |
| `AUTH_REVOKED_RETRY_SEC` | `300` | Wait after the hub refused the token, at least 5. |
| `HEARTBEAT_INTERVAL_SEC` | `60` | Time between heartbeats, at least 10. |
| `MOVIES_DIR` | `/media/movies` | Folder with films, inside the container. |
| `TV_DIR` | `/media/tv` | Folder with series, inside the container. |
| `EXCLUDE_DIRS` | empty | Names or paths that are not published. |
| `RESCAN_INTERVAL_SEC` | `86400` | Time between full scans, at least 60. |
| `MTIME_CHECK_INTERVAL_SEC` | `3600` | Time between quick checks for changed folders, at least 30. |
| `CATALOG_REFRESH_INTERVAL_SEC` | `86400` | Time after which an unchanged list is sent again, at least 300. |
| `PAUSED_CATALOG_RETRY_SEC` | `600` | Wait before the list is offered again while the hub has the donor paused, at least 60. |
| `ROOT_MISSING_GRACE_SEC` | `21600` | How long the last list is kept when a media folder is missing, empty or unreadable. |
| `SCAN_YIELD_TO_STREAMS` | `true` | Slow the scan down while transfers run. |
| `PLEX_DB` | not set | Plex database, read for film numbers. |
| `JELLYFIN_DB` | not set | Jellyfin database, read for film numbers. |
| `PROBE_TIMEOUT_SEC` | `20` | Time limit for one run of `ffprobe`, at least 1. |
| `PROBE_FAIL_RETRY_SEC` | `600` | Wait before a film whose details could not be read is tried again, at least 30. |
| `PROBE_CACHE_FLUSH_EVERY` | `25` | Films read between two saves during a scan, at least 1. |
| `SUB_MIN_READ_MBYTES_PER_SEC` | `30` | Read speed in MB/s from which the time limit for subtitles is worked out, at least 1. |
| `SUB_TIMEOUT_MAX_SEC` | `3600` | Longest time limit for subtitles, at least 90. |
| `SUB_FAIL_RETRY_SEC` | `1800` | Wait before failed subtitles are tried again, at least 60. |
| `CHILD_MEMORY_LIMIT_MB` | `512`; Compose: `320` | Memory limit for one run of `ffmpeg` or `ffprobe`, at least 64. |
| `FFMPEG_PATH` | `/usr/local/bin/ffmpeg` | Full path of `ffmpeg`. |
| `FFPROBE_PATH` | `/usr/local/bin/ffprobe` | Full path of `ffprobe`. |
| `STATE_DIR` | `/state` | Folder for the list, the counters and the pause. |
| `TMPDIR` | `/tmp` | Folder for temporary files and the status file. |
| `PROBE_CACHE` | not set | Old setting. Its parent folder is used when `STATE_DIR` is not set. |
| `ALLOWLIST_CACHE` | not set | Old setting. Ignored with a warning. |
| `LANDLOCK` | `auto` | `auto`, `require` or `off`. |
| `ALLOW_ROOT` | not set | `1` allows running as root. |
| `ACCESS_LOG` | `true` | One log line per request. It is written at every `LOG_LEVEL`. |
| `LOG_LEVEL` | `INFO` | `OFF`, `ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE`. Python's `CRITICAL`, `FATAL`, `WARNING` and `NOTSET` work too. |
| `LOG_FORMAT` | `text` | `text` or `json`. |

`MOVIES_HOST_DIR` (`./media/movies`) and `TV_HOST_DIR` (`./media/tv`) belong to `compose.yaml`: the folders on your machine that are mounted. The agent does not read them.

## Check before you trust

None of these commands needs the token or the network.

- `check-config` shows the settings in use without the token, whether each media folder can be read and why not, whether `STATE_DIR` can be written, whether both media programs are there, and what Landlock support the kernel has. It exits with 1 when the agent would not start.
- `scan` goes through the library once with the real rules. It prints every path that would be published with its size, then what is left out and why, then totals. It writes nothing to `STATE_DIR` and sends nothing.
- `version` prints the version. `healthcheck` is for Docker. Without a command the agent runs. An unknown command or option exits with 2.

To run `scan` with no network at all:

```sh
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges:true --user 1000:1000 --mount type=bind,src=/srv/media/movies,dst=/media/movies,readonly --mount type=bind,src=/srv/media/tv,dst=/media/tv,readonly ghcr.io/nks/kino-donor:3 scan
```

Releases are built by the workflow `.github/workflows/release.yml` and signed there with cosign. The notes of each release hold the digest of the image. Check that this workflow built it from the tag you expect:

```sh
cosign verify --certificate-identity 'https://github.com/Nks/kino-donor/.github/workflows/release.yml@refs/tags/v3.0.0' --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' 'ghcr.io/nks/kino-donor@sha256:<digest>'
```

A tag such as `3` can point to a new image tomorrow; a digest cannot. To stay on the image that you checked, write the digest into `compose.yaml`:

```yaml
image: ghcr.io/nks/kino-donor@sha256:<digest>
```

You then have to change it by hand for every update. The signature says where the image was built, not that it is free of faults.

## Troubleshooting

- **The library is empty or films are missing.** Run `check-config` and `scan`. Most often the user in `user:` cannot read the files or enter a folder. When a mounted folder disappears, the last list is kept for six hours (`ROOT_MISSING_GRACE_SEC`).
- **The container restarts again and again and the log says that the application state could not be opened.** `STATE_DIR` must be writable for the user in `user:`. This happens when the state volume was used by another user before. Change its owner or use a new volume; a new volume means a new scan and counters at zero.
- **The state becomes unwritable later**, for example on a full disk. With a quota set the agent goes offline until it can write again; `stats` names the reason.
- **401 or 403.** The hub refuses the token. Check that `donor_token.txt` holds the current token and nothing else, and that `user:` can read it. After a change run `docker compose up -d --force-recreate`. The agent tries again by itself after about five minutes.
- **An old NAS kernel without Landlock.** With `LANDLOCK=auto` the agent runs, and `check-config` and the `landlock:` line in the log show what is missing. The container's limits and seccomp stay. `LANDLOCK=require` does not start on such a kernel.
- **Exit code 2 at the start.** A setting has a value that cannot be read; the message names the variable.

## Build it yourself

```sh
docker build --tag kino-donor:local .
```

The build uses Rust 1.100, compiles FFmpeg 9.1 from source. The base images and the FFmpeg source are pinned by checksum, the Rust packages by `Cargo.lock`. Put `kino-donor:local` into `compose.yaml` as `image:` to use the result.

The checks that the project uses, in Docker:

```sh
scripts/check.sh all
```

Without Docker, `cargo build --release --locked` works on Linux with Rust 1.100. You then need your own `ffmpeg` and `ffprobe`, set with `FFMPEG_PATH` and `FFPROBE_PATH`.

## Licence and FFmpeg

`kino-donor` is under the MIT licence, see `LICENSE`. The image lists the Rust packages in it, with their licences, in `/licenses/third-party.txt`.

The image contains `ffmpeg` and `ffprobe` from FFmpeg 9.1, under the GNU Lesser General Public License, version 2.1 or later. They are separate programs, built without the GPL and non-free parts from the unchanged source at `https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz` (SHA-256 `1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433`). The licence text, the source address, the version and the build options are in `/licenses/ffmpeg/`. This project is not connected with FFmpeg or with the hub.

How to report a security fault is in `SECURITY.md`.
