# Releasing

The steps here need the owner of the repository. The release workflow does the rest.

## Once, before the first release

1. Create the public repository `Nks/kino-donor`. The image name in `compose.yaml` and the links in `SECURITY.md` and `Cargo.toml` depend on this name.
2. Push the branch that contains `.github` and make it the default branch. The weekly checks and Dependabot use the default branch.
3. In Settings, Advanced Security, enable private vulnerability reporting. `SECURITY.md` sends reporters there.
4. In Settings, Rules, add a ruleset for the default branch and one for tags that match `v*`. Block force pushes and deletion in both, and block updates of the tags.

## Every release

1. Set the version in `Cargo.toml` and `Cargo.lock`, merge it, and wait until CI is green.
2. Check the pins that Dependabot does not update: the BuildKit image (`driver-opts`, three times) and the SBOM scanner (`sbom`, two times) in `.github/workflows/release.yml`. Change the version and the digest together. This command prints the digest:

   ```sh
   docker buildx imagetools inspect moby/buildkit:<version>
   ```

3. Push the tag `vX.Y.Z`. Wait until its workflow ends before you push the next tag, because GitHub cancels a waiting release when a newer one arrives.

The workflow pushes `X.Y.Z`, signs it, and only then moves `X.Y`, `X` and `latest`. If signing fails, `X.Y.Z` exists without a signature and the other tags stay where they were. Run the failed jobs again.

## Once, after the first release

GitHub creates the container package as private, so nobody else can pull it yet.

1. Open the package `kino-donor`, then Package settings, Change visibility, Public. A public package cannot be made private again.
2. Check a pull without a login:

   ```sh
   docker logout ghcr.io
   docker pull ghcr.io/nks/kino-donor:3
   ```

3. Run the `cosign verify` command from the release notes.
