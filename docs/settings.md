# Settings

This is the complete list. You need only the token and your two folders; the rest has good defaults.

`compose.yaml` takes these from `.env`: `MOVIES_HOST_DIR`, `TV_HOST_DIR`, `PLEDGED_MBPS`, `MAX_ACTIVE_TRANSFERS`, `DAILY_LIMIT_GB`, `MONTHLY_LIMIT_GB`, `ACTIVE_HOURS` and `TZ`. Add every other setting under `environment:` in `compose.yaml`. Run `docker compose up -d` after a change.

- An empty value means the default.
- Names that end with `_SEC` are times in seconds.
- Switches take `true` or `false`, `yes` or `no`, `on` or `off`, `1` or `0`.
- A value that cannot be read stops the start. So does a negative speed or quota, and `/` as a folder or file.
- Another number that is too small or too large is moved to the nearest limit, with a warning in the log.

## Hub

| Setting | Default | Meaning |
| --- | --- | --- |
| `DONOR_TOKEN_FILE` | none; Compose: `/run/secrets/donor_token` | File with the token. It wins over `DONOR_TOKEN`. |
| `DONOR_TOKEN` | none | The token itself. The file is safer: everybody who can inspect the container sees this value. |
| `HUB_URL` | `https://kino.vas3k.cloud` | Address of the hub. Another hub can move the agent to the default address until the next restart, unless `HUB_CA_FILE` or `HUB_RELAY` is set. |
| `HUB_CA_FILE` | none | PEM file with your own certificate authorities for the hub. It replaces the built-in ones. |
| `HUB_RELAY` | none | Name or address of a relay, such as `relay` or `relay:443`. The agent then connects only to the relay and stays with the hub in `HUB_URL`. The port is the port of the hub if you leave it out. |
| `ALLOW_INSECURE_HTTP` | `false` | Allows an `http://` hub, for tests. The token is then sent without encryption. |

The command `relay` is the other end of `HUB_RELAY`, see [paranoid mode](paranoid.md). It passes connections on to the hub in `HUB_URL` and to nothing else. It needs no token and no films, and it cannot read what it passes on, because the encryption goes from the agent to the hub. It takes 64 connections at the same time. That is enough for one agent with `MAX_ACTIVE_TRANSFERS` up to 50 and the default `POOL_SIZE` and `MAX_SUB_EXTRACTIONS`. When one side has closed a connection and the other side is silent for 5 minutes, the relay ends it.

## Limits

| Setting | Default | Meaning |
| --- | --- | --- |
| `PLEDGED_MBPS` | `300` | Speed that you promise to the hub, and the speed limit. `0` means no limit. Write `1000`, not `1,000`. Only the number at the start counts: `50 mbps` means 50, but `1 000` and `1e3` mean 1. |
| `RATE_LIMIT_MBPS`, `MAX_MBPS` | none | Old names, used when `PLEDGED_MBPS` is not set. `compose.yaml` always sets it. |
| `RATE_LIMIT_ENABLED` | `true` | `false` removes the speed limit. |
| `MAX_ACTIVE_TRANSFERS` | `8` | Video streams at the same time, at least 1. Each stream counts as a process for `pids_limit` in `compose.yaml`: raise it too for many more than 50. |
| `MAX_SUB_EXTRACTIONS` | `2` | Subtitle requests at the same time, at least 1. |
| `TRANSFER_SEMAPHORE_TIMEOUT_SEC` | `2` | How long a request waits for a free place before the answer "busy". At least 0.1. |
| `DAILY_LIMIT_GB` | `0` | Traffic per day in GB (10^9 bytes). `0` means no limit. |
| `MONTHLY_LIMIT_GB` | `0` | Traffic per calendar month in GB. `0` means no limit. |
| `ACTIVE_HOURS` | empty | Times such as `22:00-24:00,01:00-08:00`. The end is not included. A time can go over midnight. |
| `TZ` | `UTC` | Time zone for the hours and the traffic, such as `Europe/London`. |

Video, subtitles and error replies count as traffic. The film list and the regular status messages do not.

When a traffic limit is reached or the hours end, the agent stops all streams and goes offline. It comes back by itself, up to a minute after the limit has ended.

If the file with the counted traffic, `usage.json`, is damaged, the agent writes a warning to the log, keeps the file as `usage.json.bad` and counts from 0 again.

## Library

| Setting | Default | Meaning |
| --- | --- | --- |
| `MOVIES_HOST_DIR` | `./media/movies` | Folder with films on your machine. Only `compose.yaml` reads it. |
| `TV_HOST_DIR` | `./media/tv` | Folder with series on your machine. Only `compose.yaml` reads it. |
| `MOVIES_DIR` | `/media/movies` | Folder with films inside the container. |
| `TV_DIR` | `/media/tv` | Folder with series inside the container. |
| `EXCLUDE_DIRS` | empty | Names or paths that are not published, separated by commas, such as `Private,/Family/Videos`. Capital letters do not matter. The [rules](#rules-in-kinoignore) for `*`, `?`, `[ ]`, `/` and `#` are the same as in `.kinoignore`. |
| `ROOT_MISSING_GRACE_SEC` | `21600` | How long the last list is kept when a media folder disappears while the agent runs, see below. If the folder is missing at the start, its films leave the list. |
| `PLEX_DB` | none | Plex database, read to find film numbers. |
| `JELLYFIN_DB` | none | Jellyfin database, read to find film numbers. |

When a media folder disappears while the agent runs, its films stay on the list for `ROOT_MISSING_GRACE_SEC`. The same is true for a folder in it that a disk error makes unreadable. The time counts for each film from the scan that first misses it. The agent looks every minute if the media folder is back, and then scans, at least 5 minutes after the last scan. A folder that you delete, or that the agent has no right to read, leaves the list with the next scan if the library still has other films. If not, it looks like a library that has disappeared, and its films stay for the same time.

To use a database, mount its folder read-only and name the file:

```yaml
    environment:
      PLEX_DB: /plex/com.plexapp.plugins.library.db
    volumes:
      - type: bind
        source: /srv/media/plex
        target: /plex
        read_only: true
```

Mount the folder, not the single file: the server keeps its newest entries in a second file beside it. The database must lie on the same machine, not on a network share.

**The Jellyfin database also contains password hashes and access tokens.** If you mount it, the agent can read them, but not change them. [Webhooks](#webhooks) work without it.

### Rules in .kinoignore

- One rule per line. A line that starts with `#` is a comment.
- `*` stands for any text, `?` for one character, `[abc]` for one of these characters. Capital letters do not matter.
- A rule without `/` is compared with every name in the folder and below.
- A rule with `/` at the start or in the middle is a path from the folder of the file.
- A rule that ends with `/` is only for folders.
- For a name with a bracket write `[[]`: the rule `[[]Private]` hides the folder `[Private]`.
- Accents must be stored in the same way. A name from a Mac can look the same as your rule and still be another one. Copy the name from the output of `scan`.
- A `.kinoignore` that cannot be used hides its whole folder. The reason is in the log. Common reasons: it cannot be read, it is UTF-16, it is larger than 256 KB, it has more than 1,000 rules, or a rule is longer than 1,024 characters.

Never published: files smaller than 1 MiB, hidden files, samples, extras and trailers, system folders, links that leave the library or lead to a file without a film name, and all files other than mkv, mp4, m4v, avi, ts, webm and mov. `scan` gives the reason for each file.

A rule in `EXCLUDE_DIRS` that matches nothing hides nothing. `scan` names such rules at its end. The log names them once, after the first scan in which no library is missing. Common reasons:

- An accent or a bracket in the name, as above.
- The path starts at the wrong place. Write `/Private`, not `/media/movies/Private`.
- The rule starts with `#`, so it is a comment.
- The folder lies in a folder that is hidden already. It stays hidden, but the agent does not look into it.

Rules in `.kinoignore` are not checked in this way, so look for the folder in the output of `scan`.

## Scan

| Setting | Default | Meaning |
| --- | --- | --- |
| `RESCAN_INTERVAL_SEC` | `86400` | Time between full scans, at least 60. |
| `MTIME_CHECK_INTERVAL_SEC` | `3600` | Time between quick checks for changed folders, at least 30. |
| `MEDIA_DB_CHECK_INTERVAL_SEC` | `60` | Time between looks into `PLEX_DB` and `JELLYFIN_DB` for changed films, at least 10. `0` switches it off. |
| `SCAN_YIELD_TO_STREAMS` | `true` | Slows the scan down while streams run. |
| `PROBE_TIMEOUT_SEC` | `20` | Time limit to read the details of one film, at least 1. |
| `PROBE_FAIL_RETRY_SEC` | `600` | First wait before such a film is tried again, at least 30. It doubles after each failure, up to one day, and begins again after a restart. A film whose size or date has changed is tried at the next quick check. |
| `PROBE_CACHE_FLUSH_EVERY` | `25` | Number of films between two saves during a scan, at least 1. |
| `CATALOG_REFRESH_INTERVAL_SEC` | `86400` | Time after which an unchanged list is sent again, at least 300. |
| `PAUSED_CATALOG_RETRY_SEC` | `600` | First wait before the list is offered again when the hub does not take it, at least 60. It doubles after each failure in a row. |

While the list waits, the status messages go on without it. Each wait is up to a fifth longer by chance. The longest wait is 2 hours, or longer only if you set more than 100 minutes. The list is sent earlier when the hub ends a pause, when it accepts a token that it refused before, and when the list has changed after the first failure. If the hub does not take it then either, the wait goes on growing. After a restart, the agent offers the list at the end of its first scan and begins again with the first wait.

Films that failed are tried for one minute at a time, so that they do not hold back new films.

The last line of a scan in the log is a warning if something could not be read. It counts the files and folders that could not be opened, and the films that `ffprobe` could not read. `scan` lists the files and folders. The log names each film when it is tried, at most 20 films an hour.

If the log says `media process ... is still there after the kill`, a disk does not answer. Until it does, no other film is read, or the database that the line names is left alone. So check the disk.

If a scan stands still for 5 minutes, for example because a network folder does not answer, the log says so once, and once more when it goes on. Until then the film list stays as it is. `healthcheck` does not fail for this, because a restart does not help.

### Find new films faster

A new film is normally found within an hour. With `PLEX_DB` or `JELLYFIN_DB` it takes about a minute after the server has added it: the agent sees new and removed films, and new film numbers. Playing a film starts nothing.

Scans that start this way keep 5 minutes distance, so many new films share one scan.

If the database cannot be read, the log says so once, the timed scans go on, and the films keep the numbers from the last list. A film that was replaced by one with another size does not keep them. If it was locked only during a scan, the agent scans again after 5 minutes. It waits twice as long after each further failure.

A database is a file that another program writes, so the agent sets limits:

- A separate process reads the database. It has no network. Landlock lets it open only this database and the files beside it with the same name and `-wal`, `-shm` or `-journal`. If the database breaks this process, the agent and your films go on.
- This process may use 64 MB of memory and 30 seconds. If it fails after more than 10 seconds, the agent leaves this database alone for 10 minutes.
- A database may have at most 229,376 films and episodes. Their numbers take at most 32 MB of memory. With more, the agent takes no number from this database, and films keep their last ones. New films are still found.
- It reads only normal files, and leaves out values that are no film numbers.

If a limit is reached, the log says which one.

A film that was written to in the hour before a scan may still be copied. The agent looks at it every 5 minutes, and scans again when it has stopped changing. So the right size is on the list 5 to 10 minutes after the copy has ended, also if the copy stood still for up to an hour. After a longer stop the next timed scan finds it. A recording starts no scans while it runs.

### Webhooks

Without a database, Plex or Jellyfin can call the agent when a film is added. This is off by default.

| Setting | Default | Meaning |
| --- | --- | --- |
| `WEBHOOK_PORT` | empty | Port for the calls, 1024 to 65535. Empty means that no port is opened. |
| `WEBHOOK_TOKEN_FILE` | none | File with a password for the calls. It wins over `WEBHOOK_TOKEN`. |
| `WEBHOOK_TOKEN` | none | The password itself: 16 to 512 letters, digits, or `.`, `_`, `~`, `-`. |

Make a password with `openssl rand -hex 24 > webhook_token.txt`, give the file the same owner and rights as `donor_token.txt`, and add to `compose.yaml`:

```yaml
services:
  kino-donor:
    environment:
      WEBHOOK_PORT: "8099"
      WEBHOOK_TOKEN_FILE: /run/secrets/webhook_token
    secrets:
      - donor_token
      - webhook_token
secrets:
  webhook_token:
    file: ./webhook_token.txt
```

The address for the server is `http://kino-donor:8099/webhook/<password>`.

- **Jellyfin:** install the plugin "Webhook", add a "Generic" destination with this address, and choose "Item Added".
- **Plex:** add the address under Webhooks in your account settings. This needs Plex Pass. Plex does not call for every new film.

The best way is to put the server and the agent into the same Docker network. No port is then published. If the server runs outside Docker, publish the port for this machine only, with `ports: ["127.0.0.1:8099:8099"]`, and use `127.0.0.1` in the address. If it runs on another machine, write the one address of yours that it can reach.

**The calls are plain HTTP, so everybody on the way can read the password. Use them in your own network only, never over the internet.** With the password somebody can only make the agent look for new films. Without it, somebody in the same network can delay the calls, but not stop the timed checks.

In [paranoid mode](paranoid.md#databases-and-webhooks) the network, and in one setup the address, are different.

A call only means "look now". The agent throws away what is in it, and starts a scan only if it finds a change. It looks at most every 30 seconds, and a call in between is not lost.

## Subtitles

| Setting | Default | Meaning |
| --- | --- | --- |
| `SUB_TIMEOUT_MAX_SEC` | `3600` | Longest time to take subtitles out of one film, at least 90. |
| `SUB_MIN_READ_MBYTES_PER_SEC` | `30` | Expected speed of your disk in MB/s, at least 1. A lower value gives large films more time. |
| `SUB_FAIL_RETRY_SEC` | `1800` | Wait before a film without a result is tried again, at least 60. The wait is longer after a long run. If `ffprobe` ran out of time, the wait is only ten times `PROBE_TIMEOUT_SEC`. |

A subtitle request can read the whole film from your disk, each time. The speed limit and the traffic limits count only what is sent. The agent reads one film at a time for this.

The hub can ask for only the files beside a film with `sidecars_only`. Then the film is not read.

## Connection

| Setting | Default | Meaning |
| --- | --- | --- |
| `POOL_SIZE` | `8` | Open connections that wait for requests, 2 to 24. |
| `HEARTBEAT_INTERVAL_SEC` | `60` | Time between status messages to the hub, at least 10. |
| `POOL_BACKOFF_BASE_SEC` | `1` | First wait after a failed connection, at least 0.1. It doubles after each failure. |
| `POOL_BACKOFF_MAX_SEC` | `60` | Longest wait after failed connections, at least 1. |
| `AUTH_REVOKED_RETRY_SEC` | `300` | Wait after the hub refused the token, at least 5. |

All waits have a random part, so that not all donors come back at the same moment.

## Security

| Setting | Default | Meaning |
| --- | --- | --- |
| `PARANOID_MODE` | `false` | Checks at the start and every 30 seconds that the agent is cut off from your network, and stops it if not. It needs one of the setups in [paranoid mode](paranoid.md). |
| `LANDLOCK` | `auto` | `auto` uses what the kernel offers. `require` does not start without limits for files and TCP. `off` switches it off. Without Landlock, a fault in `ffmpeg`, `ffprobe` or the reader of the media databases could read every file that the agent can read, also the token and hidden films. |
| `ALLOW_ROOT` | `false` | Allows the agent to run as root. |
| `CHILD_MEMORY_LIMIT_MB` | `512`; Compose: `320` | Memory limit for `ffmpeg` and `ffprobe`, at least 64. The reader of the media databases has [its own](#find-new-films-faster). |

## Files and log

| Setting | Default | Meaning |
| --- | --- | --- |
| `ACCESS_LOG` | `true` | One log line for each request, at every `LOG_LEVEL`. |
| `LOG_LEVEL` | `INFO` | `OFF`, `ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE`. The names from Python work too. |
| `LOG_FORMAT` | `text` | `text` or `json`. |
| `STATE_DIR` | `/state` | Folder for the film list, the traffic counters and the pause. |
| `TMPDIR` | `/tmp` | Folder for temporary files. |
| `FFMPEG_PATH` | `/usr/local/bin/ffmpeg` | Full path of `ffmpeg`. |
| `FFPROBE_PATH` | `/usr/local/bin/ffprobe` | Full path of `ffprobe`. |
| `PROBE_CACHE` | none | Old setting. Its folder is used when `STATE_DIR` is not set. |
| `ALLOWLIST_CACHE` | none | Old setting, ignored. |

In the access log, `closed_by_hub` is normal: players close the connection when they jump. `read_error` means that the disk could not read the film.

## States in stats

| State | Meaning |
| --- | --- |
| `serving` | The agent is online and the hub answers. |
| `starting` | The agent has just started or come back, and waits for the hub. |
| `not_connected` | The hub does not answer. The log says why. |
| `not_running` | No agent is running. |
| `offline` | One of the reasons below. |

| Reason | Meaning |
| --- | --- |
| `owner` | You used `pause`. |
| `daily_quota`, `monthly_quota` | The traffic limit is reached. |
| `outside_hours` | It is outside `ACTIVE_HOURS`. |
| `returning` | A limit has just ended. The agent is online again within a minute. |
| `state_unwritable` | A traffic limit is set, but the counters cannot be saved. Look at the disk behind `/state`. |

`stats --json` prints the same for programs.

## Exit codes

| Command | Codes |
| --- | --- |
| `run` (the default) | 0: stopped normally. 1: cannot start, or `PARANOID_MODE` stopped it. 2: wrong setting. |
| `check-config` | 0: the agent would start. 1: it would not. It also warns about old files in `STATE_DIR` that the user of the agent cannot use. |
| `check-isolation` | 0: no `FAIL`. 1: at least one. 2: wrong setting. |
| `scan` | 0: everything could be read. 1: something could not. 2: wrong setting. |
| `pause`, `resume`, `stats` | 0: done. 1: failed. 2: wrong setting. |
| `relay` | 0: stopped normally. 1: cannot start. 2: wrong setting. |
| `healthcheck` | 0: healthy. 1: not healthy. |
| `healthcheck relay` | 0: healthy. 1: not healthy. 2: wrong setting. |

`version` prints the version. An unknown command exits with 2.

## Check the signature of an image

You need `cosign` 3 or later. An older one says `no signatures found`, although the image is signed.

The notes of each release contain this command with the right values:

```sh
cosign verify \
  --certificate-identity 'https://github.com/Nks/kino-donor/.github/workflows/release.yml@refs/tags/v3.0.0' \
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' \
  'ghcr.io/nks/kino-donor@sha256:<digest>'
```

To stay on the image that you checked, write `image: ghcr.io/nks/kino-donor@sha256:<digest>` into `compose.yaml`. You then change it by hand for every update.
