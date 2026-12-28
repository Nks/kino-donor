# kino-donor

> [!WARNING]
> **Made by AI.** AI agents wrote this project: the code, the tests and the documents. Some parts come from [other people](https://github.com/Nks/kino-donor/graphs/contributors). AI agents also checked it, against these practices: [Idiomatic Rust](https://github.com/mre/idiomatic-rust), [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/), [Rust Design Patterns](https://rust-unofficial.github.io/patterns/), [Canonical's Rust Best Practices](https://canonical.github.io/rust-best-practices/), [Pitfalls of Safe Rust](https://corrode.dev/blog/pitfalls-of-safe-rust/) and [Defensive Programming in Rust](https://corrode.dev/blog/defensive-programming/). The project's own rules are in [AGENTS.md](AGENTS.md).
>
> **No warranty.** The tool is provided "as is", and you use it at your own risk. The author is not responsible for any harm or damage that it causes. The [licence](LICENSE) has the full text.

`kino-donor` shares the bandwidth of your film library with the hub at kino.vas3k.cloud. It sends the hub a list of your films and series. When the hub asks for a part of a film, it sends that part. This is an unofficial client, written in Rust. It replaces the Python donor agent.

- **Small.** The agent needs about 7 MB of memory when idle and 13 MB with 8 streams. Reading film details and subtitles needs more for a short time.
- **Locked down.** It only reads your library. It runs as a normal user in a read-only container.
- **No surprises.** The command `scan` shows every file name before you publish it.

## Install

### Docker Compose

You need Linux (amd64 or arm64), Docker with Compose, and a donor token.

**Mount your disks before you start the container.** Otherwise the library looks empty.

1. Get the files and save your token. Put only the token into the file.

   ```sh
   git clone https://github.com/Nks/kino-donor.git
   cd kino-donor
   nano donor_token.txt
   ```

2. Change the two folders and the speed (in Mbps), then paste this:

   ```sh
   cat > .env <<'END'
   MOVIES_HOST_DIR=/srv/media/movies
   TV_HOST_DIR=/srv/media/tv
   PLEDGED_MBPS=100
   END
   chmod 0400 donor_token.txt
   sudo chown 1000:1000 donor_token.txt
   ```

3. Check the settings. If there is no released image yet, [build it](#build-it-yourself) first. The answer must say `readable` for both folders and end with `run would start`.

   ```sh
   docker compose run --rm kino-donor check-config
   ```

   The container runs as user 1000. If that user cannot read your library, change `user:` in `compose.yaml` and the owner of `donor_token.txt`. `ls -ln` shows the owner of a folder as numbers.

4. See what would be published. Nothing is sent yet.

   ```sh
   docker compose run --rm kino-donor scan
   ```

5. Start it:

   ```sh
   docker compose up -d
   ```

### Coming from the Python container

- Your token and your settings keep working. Stop the old container first.
- It no longer runs as root, so user 1000 must be able to read the library.
- A wrong setting now stops the start, also a speed limit such as `.5` or `1,000`. The log names the setting.
- The old cache is not used. The first scan reads the details of every film again.
- Plex and Jellyfin databases are read only if you [set their path](docs/settings.md#library).

## Commands

```sh
docker compose exec kino-donor /kino-donor pause    # go offline, also after a restart
docker compose exec kino-donor /kino-donor resume   # go online again
docker compose exec kino-donor /kino-donor stats    # state, traffic, speed, number of files
docker compose exec kino-donor /kino-donor scan     # what is published, what is not, and why
docker compose pull && docker compose up -d         # update the agent
```

The speed, the traffic per day and month, the hours and all other settings, and how to change them, are in [docs/settings.md](docs/settings.md).

## NixOS

Add the flake to your inputs and include `kino-donor` in the arguments to your
`outputs` function.

```nix
inputs.kino-donor.url = "github:Nks/kino-donor";
```

For a service that starts at boot, add the module and its configuration to
the `modules` list in `nixpkgs.lib.nixosSystem`.

```nix
modules = [
  kino-donor.nixosModules.default
  {
    services.kino-donor = {
      enable = true;
      tokenFile = "/run/secrets/kino-donor";
      moviesDir = "/srv/media/movies";
      tvDir = "/srv/media/tv";
      extraGroups = [ "media" ];
      pledgedMbps = 100;
      maxActiveTransfers = 8;
      dailyLimitGB = 0;
      monthlyLimitGB = 0;
      settings = {
        TZ = "Asia/Yekaterinburg";
        LANDLOCK = "require";
      };
    };
  }
];
```

**Enabling the service starts sharing immediately.** Review your library
with the CLI below first. Both directories must exist. Give the
`kino-donor` user read and traversal access, for example through an existing
`media` group. The service mounts both directories read-only.

Set `tokenFile` to an absolute string path outside the Nix store. A root-only
file works. With sops-nix or agenix, use `config.sops.secrets.kino-donor.path`
or `config.age.secrets.kino-donor.path` in your configuration module.
Systemd loads the token at startup. Restart the service after rotating it.

Use `settings` for additional [environment variables](docs/settings.md),
including `ACTIVE_HOURS`, `EXCLUDE_DIRS`, `PLEX_DB` and `JELLYFIN_DB`.
Values can be strings, numbers or booleans. Keep secrets out of `settings`.
Systemd manages persistent state in `/var/lib/kino-donor` and temporary files
in `/run/kino-donor`.

```sh
journalctl -u kino-donor -f
sudo -u kino-donor env STATE_DIR=/var/lib/kino-donor TMPDIR=/run/kino-donor kino-donor stats
```

Use the same command with `pause` or `resume` in place of `stats`.

### CLI only

To install just the CLI on x86_64 or aarch64 Linux, add this module to the
list instead. The package includes FFmpeg and FFprobe.

```nix
({ pkgs, ... }: {
  environment.systemPackages = [
    kino-donor.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
})
```

Run it as a user with read access to your library.

```sh
export DONOR_TOKEN_FILE="$HOME/.config/kino-donor/token"
export MOVIES_DIR=/srv/media/movies TV_DIR=/srv/media/tv
export STATE_DIR="$HOME/.local/state/kino-donor"
mkdir -p "$STATE_DIR"
kino-donor check-config
kino-donor scan
```

Review the scan before starting `kino-donor run`. From a local checkout,
use `nix run . -- version` to try the package without installing it.

## Hide files with .kinoignore

Put a file named `.kinoignore` into any folder of the library. Its rules work for that folder and everything below.

```text
/Private/
*.private.mkv
```

This hides the folder `Private` and all files that end with `.private.mkv`. An empty `.kinoignore` hides its whole folder, but not at the top of the library. Write `*` there to hide everything.

A new rule works at once: the agent refuses every new request for a hidden file. The name of a hidden file leaves the hub's list at the next check, normally within an hour.

## Security

- It opens no port, unless you switch on [webhooks](docs/settings.md#webhooks). It only connects out, to the hub over HTTPS and to your DNS server.
- Your library is mounted read-only. The agent writes only to `/state` and `/tmp`.
- The hub can ask for three things: a sign of life, a part of a listed file, and subtitles. It cannot run programs, write files or look into folders.
- The hub gets the list: path inside the library, size, film numbers such as IMDb, technical details, and text tags such as title and comment.
- The hub also sees your IP address, your speed and when you are online.
- The container has no root rights, no shell, and limits for memory, CPU and processes.
- On Linux 5.13 and later, the kernel (Landlock) also limits which files the agent can open. From 6.7 it limits the TCP ports too.
- `ffmpeg` and `ffprobe` read the film files. They run without network, and the agent does not give them your token. Landlock also keeps them away from the token file and all your other files. Without Landlock, a film that takes over one of them could read these files and send them to the hub as subtitles.
- A Plex or Jellyfin database is read by a separate process that is locked in the same way.

### What this does not protect against

- **The hub.** Its operator can download every listed file in full.
- **Your own mistakes.** Everything in the two folders that you do not exclude is published. A name that was sent cannot be taken back.
- **A fault in the agent.** It could use your token and read the whole library, also hidden files. Its outgoing network is open: it could reach the Docker host and your home network. Landlock limits the TCP ports, but UDP stays open on most kernels. [Paranoid mode](docs/paranoid.md) closes this way.
- **A full disk.** `/state` has no size limit. A fault could fill the disk behind it.
- **A fault in the kernel or in Docker.** All of this depends on them. Everybody with access to Docker can read your token.

How to report a security problem: [SECURITY.md](SECURITY.md).

## Troubleshooting

First look at the log: `docker compose logs kino-donor`.

- **No films, or too few.** Mount the disk, then run `docker compose restart kino-donor`. If that does not help, run `scan`: the user may not be able to read the files.
- **No list at the hub yet.** The first scan is slow, because it reads the details of every film. The log says `Published catalog` when the list is sent.
- **The container restarts all the time.** The log names the wrong setting, or says that the state cannot be opened or read. After a change of `user:`, remove the state of the old user with `docker compose down --volumes`. This also resets the traffic counters and a pause.
- **401 or 403.** The hub refuses the token. Correct it with `sudo nano donor_token.txt`, then run `docker compose up -d --force-recreate`.
- **`not_connected` in `stats`.** The hub cannot be reached. The agent keeps trying by itself.
- **`offline` in `stats`.** You paused it, or a setting stopped it. The [reason](docs/settings.md#states-in-stats) stands beside it.

## Build it yourself

```sh
docker build --tag kino-donor:local .
```

Then write `image: kino-donor:local` into `compose.yaml`. `bash scripts/check.sh all` runs the tests in Docker.

Released images are signed. The notes of each release contain the command to check the signature.

Do you want to change something? Read [CONTRIBUTING.md](CONTRIBUTING.md) first.

## Licence

`kino-donor` is under the [MIT licence](LICENSE). It is not connected with the hub or with FFmpeg.

The image contains `ffmpeg` and `ffprobe` 9.1 as separate programs, under the LGPL 2.1 or later, built from the unchanged [source](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz). All three programs contain parts of glibc, under the LGPL 2.1 or later. All licence texts and the build options are in the image, in `/licenses`.
