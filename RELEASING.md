# Releasing

## Before the first release

1. Push the main branch to `Nks/kino-donor` and make it the default branch.
2. In Settings, Advanced Security, enable private vulnerability reporting.
3. In Settings, Rules, protect the default branch and the tags `v*`: no force push, no deletion. Block updates of the tags too.

## Every release

1. Update what Dependabot does not update. Always change the version and its checksum together:
   - `Dockerfile`: FFmpeg. The README names the FFmpeg version too.
   - `.github/workflows/release.yml`: BuildKit (three places) and the SBOM scanner (two places).
   - `.github/workflows/ci.yml`: cargo-deny.
   - `.github/workflows/nix.yml`: Nix.
   - `tests/image/smoke.sh`: Alpine (three places) and Python.
   - `tests/image/paranoid.sh`: Alpine, the same as in `tests/image/smoke.sh`.
   - `tests/e2e/run.sh`: Python, the same as in `tests/image/smoke.sh`.
   - `docs/paranoid.md`: gluetun (two places).
2. Set the version in `Cargo.toml` and `Cargo.lock`, and add it to `CHANGELOG.md`.
3. Merge, and wait until CI is green. The workflow "Nix" must be green too: start it by hand if it did not run.
4. On the commit of the tag, run what CI does not run. `AGENTS.md` shows how to build the image:

   ```sh
   sh tests/e2e/run.sh kino-donor:local
   E2E_RELAY=1 sh tests/e2e/run.sh kino-donor:local
   E2E_TRIGGERS=1 sh tests/e2e/run.sh kino-donor:local
   ```

5. Push the tag `vX.Y.Z`. Wait until its workflow has ended before you push another tag.

The workflow builds, tests, signs and publishes the image and writes the release notes. It refuses a tag whose commit is not in the default branch, and a version that is already released. If it fails, use "Re-run failed jobs", not "Re-run all jobs": that builds other images, which cannot replace the ones that are already published.

## After the first release

1. Open the package `kino-donor` on GitHub: Package settings, Change visibility, Public. This cannot be undone.
2. Test it without a login: `docker logout ghcr.io`, then `docker pull ghcr.io/nks/kino-donor:3`.
3. Run the `cosign verify` command from the release notes.
