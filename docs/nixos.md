# NixOS

The flake in this repository has a package for Linux (amd64 and arm64) and a NixOS module that runs the agent as a service. The package contains its own `ffmpeg` and `ffprobe`.

## Look at the list first

**The service starts to share as soon as it is switched on.** So look first at what it would publish. This command sends nothing and needs no token:

```sh
MOVIES_DIR=/srv/media/movies TV_DIR=/srv/media/tv nix run github:Nks/kino-donor -- scan
```

Hide files with [`.kinoignore`](../README.md#hide-files-with-kinoignore) or with `EXCLUDE_DIRS`. If you use `EXCLUDE_DIRS`, put it into this command too.

## Install

Add the flake to your inputs, and `kino-donor` to the arguments of `outputs`:

```nix
inputs.kino-donor.url = "github:Nks/kino-donor";
```

Add the module to the `modules` of your system:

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
      settings.TZ = "Europe/Berlin";
    };
  }
];
```

- **`tokenFile`** is a file with only the token in it. Write the path as a string, so that the file does not get into the Nix store. Only root has to be able to read it. With sops-nix use `config.sops.secrets.kino-donor.path`, with agenix `config.age.secrets.kino-donor.path`. Restart the service after you change the token.
- **`moviesDir` and `tvDir`** must exist. Without them the service does not start, and tries again later.
- **`extraGroups`** are groups that may read the library. The service runs as the user `kino-donor`.

## Options

| Option | Default | Setting |
| --- | --- | --- |
| `tokenFile` | none, you must set it | `DONOR_TOKEN_FILE` |
| `moviesDir` | `/media/movies` | `MOVIES_DIR` |
| `tvDir` | `/media/tv` | `TV_DIR` |
| `pledgedMbps` | `300` | `PLEDGED_MBPS` |
| `maxActiveTransfers` | `8` | `MAX_ACTIVE_TRANSFERS` |
| `dailyLimitGB` | `0` | `DAILY_LIMIT_GB` |
| `monthlyLimitGB` | `0` | `MONTHLY_LIMIT_GB` |
| `webhookTokenFile` | none | `WEBHOOK_TOKEN_FILE` |
| `extraGroups` | none | |
| `package` | the package of this flake | |
| `settings` | none | all others |

[settings.md](settings.md) explains the settings. Put those without an option of their own into `settings`:

```nix
services.kino-donor.settings = {
  ACTIVE_HOURS = "22:00-24:00,01:00-08:00";
  EXCLUDE_DIRS = "Private,/Family/Videos";
  JELLYFIN_DB = "/var/lib/jellyfin/data/jellyfin.db";
};
```

**Everybody on the machine can read `settings`, because they are in the Nix store.** The module refuses `DONOR_TOKEN` and `WEBHOOK_TOKEN` there. Use `tokenFile` and `webhookTokenFile`.

With `PLEX_DB` or `JELLYFIN_DB`, the service sees the whole folder of the database, read-only. The folder must exist, and one of the `extraGroups` must be allowed to read it.

## Daily use

```sh
systemctl status kino-donor
journalctl -u kino-donor -f
```

`pause`, `resume` and `stats` need the two folders of the service:

```sh
sudo -u kino-donor env STATE_DIR=/var/lib/kino-donor TMPDIR=/run/kino-donor kino-donor stats
```

The warning `DONOR_TOKEN_FILE is readable by group or others` is normal here. It means the copy that systemd makes for the service. Only root and the service can read it.

After a wrong setting the service stops, and the log names the setting. After any other failure it starts again: first after 10 to 20 seconds, then after longer and longer waits, up to about 5 minutes.

## Limits

The service has the same limits as the container:

| Limit | Value |
| --- | --- |
| Memory | 448 MB, no swap |
| Processors | 2 |
| Processes and threads | 128 |
| Memory of `ffmpeg` and `ffprobe` | 320 MB |
| Temporary files in `/run/kino-donor` | 96 MB, part of the memory |

All but the last can be changed:

```nix
systemd.services.kino-donor.serviceConfig = {
  MemoryMax = "1G";
  CPUQuota = "400%";
  TasksMax = 256;
};
services.kino-donor.settings.CHILD_MEMORY_LIMIT_MB = 512;
```

Raise `MemoryMax` when you raise `CHILD_MEMORY_LIMIT_MB`.

## What the service can reach

- It sees only its own program, your two media folders, the folders of the databases that you name, `HUB_CA_FILE`, `/etc/hosts` and a copy of `/etc/resolv.conf`. Other homes, the state of other services and the rest of the Nix store are not there.
- It uses a new DNS server without a restart: `kino-donor-dns` renews the copy when the file changes. A rebuild that changes `/etc/hosts` restarts the service.
- It can write only to `/var/lib/kino-donor` and `/run/kino-donor`. On a kernel without Landlock it can also write to a `/tmp` and a `/var/tmp` of its own, which are gone when it stops.
- It has no root rights and cannot get any. A filter refuses system calls that it does not need.
- It opens no port, unless you set `WEBHOOK_PORT`. The firewall of NixOS stays closed for that port until you open it.

`systemd-analyze security kino-donor` shows the details.

## What differs from the container

- [Paranoid mode](paranoid.md) with a relay or a VPN is only for Docker. In the service, the agent can reach your home network, like the container without paranoid mode.
- The service uses the FFmpeg and the Rust version of the flake's nixpkgs. The options of FFmpeg are the same: the flake reads them from the `Dockerfile`.
- The signature of a release is for the image. The Nix package is built from the source.

## Only the command

To install the program without the service, add this module instead:

```nix
({ pkgs, ... }: {
  environment.systemPackages = [
    kino-donor.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
})
```

Run it as a user that can read your library:

```sh
export DONOR_TOKEN_FILE="$HOME/.config/kino-donor/token"
export MOVIES_DIR=/srv/media/movies TV_DIR=/srv/media/tv
export STATE_DIR="$HOME/.local/state/kino-donor"
export MALLOC_TRIM_THRESHOLD_=131072 # So that the agent gives freed memory back.
mkdir -p "$STATE_DIR"
kino-donor check-config
kino-donor scan
```

`kino-donor run` then starts to share. Without the service, the limits and the isolation above do not apply.
