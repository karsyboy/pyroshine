# Contributing to Pyroshine

Bug reports, fixes, documentation and focused features are welcome.

## Report a bug

Open an [issue](https://github.com/karsyboy/pyroshine/issues) with:

- what you did, what you expected and what happened;
- the client, its version, and the codec and stream settings you used;
- a support bundle: run `pyroshine diag` as the streaming user, or use
  **Logs → Diagnostics → Save support bundle** in the web interface.

The bundle replaces names, addresses and IDs, but look through it before you
share it ([details](docs/TIPS.md#collect-a-support-bundle)).

## Make a change

1. Create a branch from `dev`.
2. Make the change, with a test where that is practical.
3. Run the [checks](#run-the-checks).
4. If users will notice it, add a line under **Unreleased** in the
   [changelog](docs/CHANGELOG.md), in an `Added`, `Changed`, `Deprecated`,
   `Removed`, `Fixed` or `Security` section.
5. Open a pull request against `dev`. Say what changes for users, what you
   tested (GPU and client, if it affects streaming) and what you could not test.

Keep a pull request to one topic. Leave the internal `moonshine` names (crates,
configuration paths, `MOONSHINE_*` variables) and the license notices as they
are.

### Branches

| Branch | Holds | A merge publishes |
| --- | --- | --- |
| `dev` | Merged work that is being tested | A nightly prerelease |
| `main` | Tested work only | A stable release |

Only the maintainer's release pull request, from `dev` to `main`, targets
`main`. See [releasing](docs/RELEASING.md).

## Build

Install the [build dependencies](docs/BUILDING.md#dependencies), then run:

```sh
cargo build --workspace
```

PyroWave and the web interface are built separately. To add them, or to install
your build and stream from it, see [building from source](docs/BUILDING.md).

## Run the checks

CI runs these on every pull request:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features
python3 scripts/changelog.py check
```

For a change in `web/`, also run:

```sh
cd web
npm ci && npm run typecheck && npm test && npm run build
```

Tests that need a GPU or other hardware are skipped by default. If your change
affects streaming, run the ones your host supports:

```sh
python3 scripts/hardware_tests.py run --json /tmp/pyroshine-tests/report.json
```

[Testing](docs/TESTING.md) lists every CI check and explains the hardware tests.

## More guides

| Topic | Guide |
| --- | --- |
| How the code fits together | [Architecture](docs/ARCHITECTURE.md) |
| The guide for each part of the code | [Documentation index](docs/README.md#development) |
| Web interface development | [web/README.md](web/README.md) |
| Pixelforge, PyroWave and tokio-enet patches | [Vendored dependencies](vendor/README.md) |
| Repository rules, also for coding agents | [AGENTS.md](AGENTS.md) |
| Nightlies and stable releases | [Releasing](docs/RELEASING.md) |
