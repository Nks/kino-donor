# kino-donor

`kino-donor` shares the bandwidth of your film library with the hub at kino.vas3k.cloud. It sends the hub a list of your films and series. When the hub asks for a part of a film, it sends that part. This is an unofficial client, written in Rust. It replaces the Python donor agent.

- **Small.** The agent needs about 7 MB of memory when idle and 11 MB with 8 streams. Reading film details and subtitles needs more for a short time.
- **Locked down.** It only reads your library. It runs as a normal user in a read-only container.
- **Your limits.** You set the speed, the number of streams, the traffic per day and month, and the hours.
- **No surprises.** The command `scan` shows every file name before you publish it.

## Install

You need Linux (amd64 or arm64), Docker with Compose, and a donor token.

**Mount your disks before you start the container.** Otherwise the library looks empty.

1. Get the files and save your token. Put only the token into the file.

   ```sh
   git clone https://github.com/Nks/kino-donor.git
   cd kino-donor
   nano donor_token.txt
   ```

2. Change the two folders and the speed, then paste this:

   ```sh
   cat > .env <<'END'
   MOVIES_HOST_DIR=/srv/media/movies
   TV_HOST_DIR=/srv/media/tv
   PLEDGED_MBPS=100
   END
   chmod 0400 donor_token.txt
   sudo chown 1000:1000 donor_token.txt
   ```

3. Check the settings. The answer must say `readable` for both folders and end with `run would start`.

   ```sh
   docker compose run --rm kino-donor check-config
   ```

4. See what would be published. Nothing is sent yet.

   ```sh
   docker compose run --rm kino-donor scan
   ```

5. Start it:

   ```sh
   docker compose up -d
   ```

The container runs as user 1000. If that user cannot read your library, change `user:` in `compose.yaml` and the owner of `donor_token.txt`. `ls -ln` shows the owner of a folder as numbers.

If there is no released image yet, [build it yourself](#build-it-yourself).

### Coming from the Python container

- Your token and your settings keep working. Stop the old container first.
- It no longer runs as root, so user 1000 must be able to read the library.
- A wrong setting now stops the start. The log names the setting.
- The old cache is not used. The first scan reads the details of every film again.
- Plex and Jellyfin databases are read only if you [set their path](docs/settings.md#library).

## Your limits

| Setting | What it does | Default | Example |
| --- | --- | --- | --- |
| `PLEDGED_MBPS` | Speed limit for all streams together, in Mbps. `0` means no limit. | `300` | `100` |
| `MAX_ACTIVE_TRANSFERS` | Video streams at the same time. | `8` | `3` |
| `DAILY_LIMIT_GB` | Traffic per day. `0` means no limit. | `0` | `50` |
| `MONTHLY_LIMIT_GB` | Traffic per calendar month. `0` means no limit. | `0` | `500` |
| `ACTIVE_HOURS` | Hours when it may run. Empty means always. | empty | `22:00-24:00,01:00-08:00` |
| `TZ` | Your time zone, for the hours and the traffic. | `UTC` | `Europe/Berlin` |
| `EXCLUDE_DIRS` | Folders or names that are never published. | empty | `Private,/Family/Videos` |

Write them into `.env`. Only `EXCLUDE_DIRS` goes under `environment:` in `compose.yaml`, like all other settings. Then run `docker compose up -d` again.

When a traffic limit is reached or the hours are over, the agent stops all streams and goes offline. It comes back by itself.

All settings are in [docs/settings.md](docs/settings.md).

### Commands

```sh
docker compose exec kino-donor /kino-donor pause    # go offline, also after a restart
docker compose exec kino-donor /kino-donor resume   # go online again
docker compose exec kino-donor /kino-donor stats    # state, traffic, speed, number of files
docker compose exec kino-donor /kino-donor scan     # what is published, what is not, and why
```

### Hide files with .kinoignore

Put a file named `.kinoignore` into any folder of the library. Its rules work for that folder and everything below.

```text
/Private/
*.private.mkv
```

This hides the folder `Private` and all files that end with `.private.mkv`. An empty `.kinoignore` hides its whole folder, but not at the top of the library. Write `*` there to hide everything.

New requests for the file are refused at once. The name leaves the hub's list at the next check, normally within an hour.

## Security

- It opens no port. It only connects out, to the hub over HTTPS and to your DNS server.
- Your library is mounted read-only. The agent writes only to `/state` and `/tmp`.
- The hub can ask for three things: a sign of life, a part of a listed file, and subtitles. It cannot run programs, write files or look into folders.
- The hub gets the list: path inside the library, size, film numbers such as IMDb, technical details, and text tags such as title and comment.
- The hub also sees your IP address, your speed and when you are online.
- The container has no root rights, no shell, and limits for memory, CPU and processes.
- On Linux 5.13 and later, the kernel (Landlock) also limits which files the agent can open. From 6.7 it limits the TCP ports too.
- `ffmpeg` and `ffprobe` read the film files. They run without network and without your token.

### What this does not protect against

- **The hub.** Its operator can download every listed file in full, within your limits.
- **Your own mistakes.** Everything in the two folders that you do not exclude is published. A name that was sent cannot be taken back.
- **A fault in the agent.** It could use your token and read the whole library, also hidden files. Its outgoing network is open: it could reach the Docker host and your home network. Landlock limits the TCP ports, but UDP stays open on most kernels.
- **A full disk.** `/state` has no size limit. A fault could fill the disk behind it.
- **A fault in the kernel or in Docker.** All of this depends on them. Everybody with access to Docker can read your token.

How to report a security problem: [SECURITY.md](SECURITY.md).

## Troubleshooting

First look at the log: `docker compose logs kino-donor`.

- **No films, or too few.** Mount the disk, then run `docker compose restart kino-donor`. If that does not help, run `scan`: the user may not be able to read the files.
- **No list at the hub yet.** The first scan is slow, because it reads the details of every film. The log says `Published catalog` when the list is sent.
- **The container restarts all the time.** The log names the wrong setting, or says that the state cannot be opened. Then `/state` must be writable for `user:`.
- **401 or 403.** The hub refuses the token. Correct `donor_token.txt`, then run `docker compose up -d --force-recreate`.
- **`not_connected` in `stats`.** The hub cannot be reached. The agent keeps trying by itself.
- **`offline` in `stats`.** You or one of your limits stopped it. The [reason](docs/settings.md#states-in-stats) stands beside it.

## Build it yourself

```sh
docker build --tag kino-donor:local .
```

Then write `image: kino-donor:local` into `compose.yaml`. `scripts/check.sh all` runs the tests in Docker.

Released images are signed. The notes of each release contain the command to check the signature.

## Licence

`kino-donor` is under the [MIT licence](LICENSE). It is not connected with the hub or with FFmpeg.

The image contains `ffmpeg` and `ffprobe` 9.1 as separate programs, under the LGPL 2.1 or later, built from the unchanged [source](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz). All licence texts and the build options are in the image, in `/licenses`.
