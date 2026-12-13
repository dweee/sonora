# Fleet builds of this fork

`.github/workflows/fleet.yml` builds `packages.<system>.default` of this fork's `flakey`
branch for x86_64-linux, aarch64-linux and aarch64-darwin, and publishes the closures to the
private Flakey Attic cache at `https://attic.monke.fail/flakey`. Upstream's `nix.yml` stays as
it is; it only runs on `sonorahq/sonora` and pushes to `sonora.cachix.org`.

The helpers here are the fleet's shared publication helpers, as the other application forks
carry them:

- `native-target.py` picks the immutable `git+https` flake reference at `GITHUB_SHA` and checks
  that the build produced exactly that output.
- `public-closure.py` rejects on-premises-only derivations before a public build or export.
- `transfer-attic.py` exports the selected runtime closure as an artifact and imports it in the
  publisher without running anything from it.
- `configure-attic-read.py` and `push-attic.py` hold the only uses of `ATTIC_TOKEN`.

Nothing runs until the repository variable `DAVE_FORK_CI_ENABLED` is `true`. Publication also
needs `ATTIC_PUSH_ENABLED`, the `ATTIC_TOKEN` secret, and a push or dispatch on the repository's
default branch, as the shared helpers require.

Credential-free checks:

```sh
for test in .github/fleet/test-*.py; do python3 "$test"; done
```
