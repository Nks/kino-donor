# Rules for coding agents

`kino-donor` runs on home servers, next to private files, and serves a hub that its user does not control. Three priorities decide every trade-off, in this order:

1. Security of the machine it runs on.
2. Low memory use.
3. Full control for the owner: what is published, how much traffic, when.

## Rules for the code

**Treat as hostile** everything that comes from outside: the hub, film files and their names, subtitles, `.nfo` files, the Plex and Jellyfin databases, webhook callers.

- **Bounded:** data from the hub, a child process, a database, a webhook or a small file such as `.nfo` is read with a size limit. Waiting for a network peer or a child process has a time limit.
- **Library files** are opened only through `MediaRoot` in `src/fsroot.rs`. It keeps links and `..` inside the library.
- **Hidden stays hidden:** `.kinoignore` and `EXCLUDE_DIRS` are checked again for every request, not only during a scan.
- **Child processes** start only through `run` and, for a media database, `run_reader` in `src/media/sandbox.rs`. Both take away their network, do not hand them the token, and limit their memory. Only Landlock keeps them from opening the token file and other files, and a kernel can be without it.
- **Secrets** live in the type `Secret`. The donor token goes to the hub and nowhere else: not into a log, an error text, `check-config` or a child process.
- **Printed text** from outside goes through `escape_text`. The logger does this itself; `println!` does not.
- **The hub** may restart at any time with all donors connected. Every retry waits longer each time, with a random part.
- **The sandbox** in `src/run.rs` and `src/relay.rs` (`policy`), `src/media/sandbox.rs`, `src/media/syscalls.rs`, `compose.yaml` and `compose.paranoid.yaml` gets only the one right that a feature needs. If a test fails because of it, fix the code or the test.
- **Off by default:** a feature that opens a port, sends more data to the hub or needs more rights is switched on by a setting.
- **Owner commands:** `pause`, `resume` and `stats` work even when the token or another secret is missing or broken.
- **Memory:** stream data, and do not collect it. The library can have tens of thousands of films.

Write the smallest change that is right. Use the standard library and the crates that are already there; a new crate needs the maintainer's approval first. Make names and types explain the code. A comment gives a reason that the code cannot show.

## Rust practices

Follow [Idiomatic Rust](https://github.com/mre/idiomatic-rust), the [API Guidelines](https://rust-lang.github.io/api-guidelines/), [Rust Design Patterns](https://rust-unofficial.github.io/patterns/), [Canonical's Best Practices](https://canonical.github.io/rust-best-practices/), [Pitfalls of Safe Rust](https://corrode.dev/blog/pitfalls-of-safe-rust/) and [Defensive Programming](https://corrode.dev/blog/defensive-programming/). Here this means above all:

- **A panic ends the whole agent** with all its streams. The lints do not find an overflow: use `checked_` or `saturating_` for a number from outside.
- **Test the function that the agent runs**, not a second one for the tests. The compiler does not report a `pub` function that only tests use.
- **Tell the owner:** an error or a left-out file goes to the log with its cause, not only into a counter.
- **Locks:** let go before the network or a child process. If you had to wait for a lock, check again whether the work is still to be done.
- **Threads** have a name, and each wait ends with `Stop` or a time limit.
- **Helpers** for locks, waiting and time are in `src/sync.rs` and `src/time.rs`. Look in `src` before you write one: two copies of a path rule are a security risk.
- **No trait, closure type or generic parameter for one user.** A test double counts only if the real code gets simpler too.
- **No `_ =>` for our own enums:** a new variant must force a decision.

## Checks

All checks run in Docker, so you need no Rust on your machine.

| Command | When |
| --- | --- |
| `bash scripts/check.sh test <filter>` | While you work. |
| `bash scripts/check.sh repeat 20 <filter>` | After a change to a test or code that depends on time or threads. |
| `bash scripts/check.sh all` | Before every commit: format, clippy and all tests. |
| `bash scripts/lint.sh` | After a change to a script, a Dockerfile, a workflow, `dependabot.yml` or a Python file. |
| `docker build --tag kino-donor:local .`, then `bash tests/image/smoke.sh kino-donor:local` | After a change to the image, the sandbox or `compose.yaml`. |
| `bash tests/image/paranoid.sh kino-donor:local` | After a change to the relay, `check-isolation` or `compose.paranoid.yaml`. |
| `sh tests/e2e/run.sh kino-donor:local` | After a change to the hub connection, streaming, limits, scan or start and stop. **CI does not run this one.** |
| The same with `E2E_RELAY=1` in front | After a change to the relay or paranoid mode. **CI does not run this one.** |
| The same with `E2E_TRIGGERS=1` in front | After a change to the database watch or the webhook: both are on in this run. **CI does not run this one.** |

- The Nix package and the NixOS service are tested by the workflow "Nix". With Nix on your machine: `nix build .` and `nix build .#checks.x86_64-linux.service`. The flake reads the options of FFmpeg from the `Dockerfile`.
- Set `CHECK_NAME` to a name of your own if another checkout runs checks at the same time.
- Every fix starts with a test that is red without it.
- A red test shows a fault in the code until you have proved a fault in the test. Never loosen a check, skip a test or raise a limit to get green.
- The JSON files in `tests/vectors` come from `generate.py` and record how the original Python agent behaves. Correct the Rust code, not the vectors.
- Say in your report what you did not test.

A change is done when the checks for it are green and the documents below agree with it.

## Documents

Change them in the same commit as the code.

- `README.md` stays short: installation, daily use, security.
- `docs/settings.md` lists every setting, command and exit code.
- `docs/nixos.md` describes the NixOS service in `nix/nixos.nix`. A new setting with a secret, a folder or a port needs a change there too.
- `docs/paranoid.md` shows how to cut the agent off from the network, and what the check of it can and cannot see.
- `CHANGELOG.md` says what changes for the user.
- `CONTRIBUTING.md` and the templates in `.github` are for people who report a problem or send a change.

Write short sentences in simple English. Claim only what the code does and what was measured.

## Git and GitHub

- **This repository is public.** Commits, tests, documents and pull requests contain no real host names, IP addresses, local paths, tokens, e-mail addresses or names from a real library. Use `example` names and `/srv/media`.
- A commit message is one plain English sentence that says what changes, such as "End a stuck stream after one write timeout". No prefix, no co-author line and no line about the tool that wrote it.
- The maintainer decides about every push, merge, tag, release and comment on GitHub. Ask first.
- Published commits and tags stay as they are: no force push.
- Downloads and images are pinned by checksum. Change the version and its checksum together. Rust has the same version in `Dockerfile`, `scripts/check.Dockerfile` and `rust-toolchain.toml`.
- Before you prepare a release, read `RELEASING.md`.
