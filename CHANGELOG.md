# Changelog

## 3.0.0

First version in Rust. It replaces the Python agent, version 2.2, and speaks the same protocol with the hub. The differences:

### New

- Quotas per day and per month, active hours, pause and resume. While one of them applies, the agent is offline for the hub. After a quota or the time outside the active hours has ended, it comes back after a random wait of up to 60 s.
- The commands `check-config`, `scan`, `pause`, `resume`, `stats`, `healthcheck` and `version`.
- An access log with one line for each request.
- The whole list of films is saved in `STATE_DIR`, together with the counters and the pause. The Python agent kept the film details and the allowed paths.
- The settings `STATE_DIR`, `TMPDIR`, `DAILY_LIMIT_GB`, `MONTHLY_LIMIT_GB`, `ACTIVE_HOURS`, `TZ`, `ACCESS_LOG`, `LOG_FORMAT`, `LANDLOCK`, `ALLOW_ROOT`, `CHILD_MEMORY_LIMIT_MB`, `HUB_CA_FILE`, `FFMPEG_PATH`, `FFPROBE_PATH`, `PROBE_TIMEOUT_SEC`, `SUB_MIN_READ_MBYTES_PER_SEC`, `SUB_TIMEOUT_MAX_SEC`, `SCAN_YIELD_TO_STREAMS` and `ROOT_MISSING_GRACE_SEC`.

### Security

- One static program in an image without a shell or package manager. `compose.yaml` gives it a read-only file system, no capabilities, and limits for memory, CPU, processes and logs.
- The agent refuses to run as root unless `ALLOW_ROOT=1` is set.
- Landlock limits the agent to its own folders and to the port of the hub, as far as the kernel supports it.
- `ffmpeg` and `ffprobe` run without environment variables, get the film as an open file and not as a path, and are held by Landlock, a seccomp allow list and limits for memory, time and output. Only one of them runs at a time.
- FFmpeg is a build of its own without network support and without decoders for video or audio.
- Base images and the FFmpeg source are pinned by checksum. The release workflow adds an SBOM and provenance and signs the image with cosign. The licence texts are in the image, in `/licenses`.

### Changed

- **Reconnecting.** A new connection alone no longer ends the backoff: it must last 5 s or carry a command. After the hub drops its idle connections, the agent waits up to 3 s, opens one connection, and then the others one by one; the wait grows only when the hub again drops connections less than 45 s old, and connections that reach the agent's own limit of 260 s are replaced one by one too. When the hub keeps asking for files that are not there, the agent waits up to 3 s before it replaces some of the connections; when it keeps sending invalid commands, the wait grows each time. The waits after a refused token and after a failed heartbeat are up to 20 % longer, at random.
- **Speed limit.** Subtitles count against the speed limit too, and a burst can be larger: 256 KB or 50 ms of traffic, whichever is more. In the Python agent it was never more than 256 KB.
- **Settings.** A value that cannot be read stops the start; the Python agent used the default. An empty switch means its default. `HUB_URL` with `?`, `#` or a user name is refused. `PLEDGED_MBPS` is still read leniently, but a negative number is refused and a value without a number gives a warning. Numbers that do not fit in 64 bits are invalid, also in commands from the hub. `/` is refused as a folder or file.
- **Proxy variables** are ignored for every connection. The Python agent used them for heartbeats, but never for tunnels.
- **Files that cannot be opened** are not listed, and a request for one is refused at once. A file that was listed before leaves the list at the next scan.
- **Links.** Links with an absolute target are not followed, even inside the library. A link to a subtitle must end at a subtitle file. The film numbers of a linked file come from the folder of the link.
- **`.kinoignore`.** A file larger than 256 KB, with more than 1,000 rules, with a rule longer than 1,024 characters or in UTF-16 counts as unusable and hides its folder. An unusable file in the top folder hides that whole library. A path that takes the rules more than 10,000,000 steps to compare is hidden.
- **Names and depth.** Names that are not valid UTF-8, names with a backslash and folders more than 64 levels deep are left out.
- **Missing media folder.** When `MOVIES_DIR` or `TV_DIR` is missing, unreadable or without any video, its last list is kept for `ROOT_MISSING_GRACE_SEC` (6 hours), not without end, and only when the agent has found a video in the folder since its start. When neither folder can be opened at the start, no list is sent. When your rules hide all of it, the list is emptied at once.
- **Film details.** `ffprobe` gets one try of 20 s, not one of 10 s and one of 20 s. Failed films are tried again alone, without a new scan of the whole library.
- **Subtitles.** The time limit assumes a read speed of 30 MB/s and ends at 3600 s; it was 40 MB/s and 2400 s. A reply holds at most 256 tracks. `ffmpeg` and `ffprobe` read one film at a time, whatever `MAX_SUB_EXTRACTIONS` says; other requests are answered as busy after a short wait. After a run of `ffmpeg` that failed or delivered no subtitles, the wait is `SUB_FAIL_RETRY_SEC` or ten times what that run took, whichever is longer; subtitle files beside the film are still sent.
- **Plex and Jellyfin.** The databases are read only at the paths in `PLEX_DB` and `JELLYFIN_DB`; usual places are not searched. A match by file name or by the last two parts of the path also needs the same file size. Reading a database stops after 30 s.
- **Order of the list.** Files inside films and series can be in another order.

### Removed

- The cache files of the Python agent are not imported. `ALLOWLIST_CACHE` is ignored with a warning. `PROBE_CACHE` only names the state folder when `STATE_DIR` is not set, and that folder must not be `/`.
