# Releasing

The steps here need the owner of the repository. The release workflow does the rest.

## Once, before the first release

1. Create the public repository `Nks/kino-donor`. The image name in `compose.yaml` and the links in `SECURITY.md` and `Cargo.toml` depend on this name.
2. Push the branch that contains `.github` and make it the default branch. The weekly checks and Dependabot use the default branch.
3. In Settings, Advanced Security, enable private vulnerability reporting. `SECURITY.md` sends reporters there.
4. In Settings, Rules, add a ruleset for the default branch and one for tags that match `v*`. Block force pushes and deletion in both, and block updates of the tags.

## Every release

1. Check the pins that Dependabot does not update. Change the version and the hash together.

   - `.github/workflows/release.yml`: the BuildKit image (`driver-opts`, three times) and the SBOM scanner (`sbom`, two times). This command prints the digest:

     ```sh
     docker buildx imagetools inspect moby/buildkit:<version>
     ```

   - `.github/workflows/ci.yml`: `CARGO_DENY_VERSION` with `CARGO_DENY_SHA256`.
   - `Dockerfile`: `FFMPEG_VERSION` with `FFMPEG_SHA256`. Nothing reports a security release of FFmpeg, so look at ffmpeg.org. Check the archive against its PGP signature before you pin the hash. `README.md` names both values too.
   - `Dockerfile`: the musl archive for the licence text, with its checksum.

2. Set the version in `Cargo.toml`, in `Cargo.lock` and in `heartbeat_prefix` in `src/hub/http.rs`, which tells it to the hub; `tests/hub_client.rs` checks that text. Merge everything and wait until CI is green.
3. Push the tag `vX.Y.Z`. Wait until its workflow ends before you push the next tag, because GitHub cancels a waiting release when a newer one arrives.

The workflow pushes `X.Y.Z`, signs it, and only then moves `X.Y`, `X` and `latest`. If signing fails, `X.Y.Z` exists without a signature and the other tags stay where they were. Use "Re-run failed jobs".

"Re-run failed jobs" is safe. Never use "Re-run all jobs" on a finished release: it builds the image again and puts another digest behind a version that people have already checked and pinned.

## Once, after the first release

GitHub creates the container package as private, so nobody else can pull it yet.

1. Open the package `kino-donor`, then Package settings, Change visibility, Public. A public package cannot be made private again.
2. Check a pull without a login:

   ```sh
   docker logout ghcr.io
   docker pull ghcr.io/nks/kino-donor:3
   ```

3. Run the `cosign verify` command from the release notes.
