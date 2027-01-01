# Changelog

## Unreleased

- The hub can ask for only the subtitle files beside a film, without reading the film.

## 3.0.0

First release. It replaces the Python donor agent 2.2 and works with the same hub and the same token.

- Small: written in Rust, about 7 MB of memory when idle.
- New limits: traffic per day and month, and active hours.
- New commands: `pause`, `resume`, `stats`, `scan` and `check-config`.
- New command `relay` and setting `HUB_RELAY`: the agent can work in a network without a way out.
- New command `check-isolation` and setting `PARANOID_MODE`: the agent checks that it is cut off from your network, and stops if not. The page [paranoid mode](docs/paranoid.md) and `compose.paranoid.yaml` show how to set it up.
- The access log has one line for each request.
- The log names the films that `ffprobe` cannot read, and the reason: at most 20 films an hour.
- The container is read-only, has no shell and does not run as root.
- `ffmpeg` and `ffprobe` run locked in: without network and, on a kernel with Landlock, without access to the token and your other files.
- The programs in the image are linked statically with glibc. `/licenses/glibc` in the image names its source.
- Images are signed.
- New: a Nix package and a [NixOS service](docs/nixos.md) with the same limits as the container.
- The speed limit now covers subtitles too.
- After a problem, the agent comes back to the hub slowly and at random times.
- The last line of a scan in the log counts the files that could not be opened or read by `ffprobe`.
- The log says when a scan stands still, for example because a network folder does not answer.
- `scan` and the log name the rules in `EXCLUDE_DIRS` that match nothing.
- When the hub does not take the film list, the agent waits longer before each new try, and does not send the whole list with every status message.
- A wrong setting stops the start. The Python agent used the default. For the speed limit this means: `.5` or `fast` was 300, and `1,000` was 1. Both now stop the start.
- Plex and Jellyfin databases are read only if you set `PLEX_DB` or `JELLYFIN_DB`. New films, removed films and new film numbers in them then start a scan within about a minute.
- A Plex or Jellyfin database is read in a separate process, locked in like `ffmpeg` and with limits for time and memory. If a damaged or hostile database breaks it, the agent goes on.
- Plex and Jellyfin can call the agent when a film is added, if you set `WEBHOOK_PORT`. It is off by default.
- A film that was still being copied during a scan gets its right size a few minutes after the copy, not a day later.
- A film whose details cannot be read is tried again less and less often, or soon after you replace it, and many such films do not hold back new films.
- Files that the agent cannot open, and links with an absolute target, are not published.
- When a media folder disappears or its disk fails, also in the middle of a scan, its films stay on the list for 6 hours, not for ever.
- The cache of the Python agent is not imported. The first scan reads the details of every film again.
