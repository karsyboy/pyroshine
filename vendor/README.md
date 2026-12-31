# Maintaining vendored dependencies

Pixelforge and PyroWave use the same maintenance workflow. Each source tree is
generated from an immutable upstream commit plus a numbered patch series.
Dependency-specific behavior and hardware acceptance checks live in each
`LOCAL_CHANGES.md`.

| Dependency | Generated source | Patch series and base | Local changes |
| --- | --- | --- | --- |
| Pixelforge | `pixelforge/` | `pixelforge-patches/`, `pixelforge-patches/UPSTREAM` | [Pixelforge notes](pixelforge/LOCAL_CHANGES.md) |
| PyroWave | `pyrowave/` | `pyrowave-patches/`, `pyrowave-patches/UPSTREAM` | [PyroWave notes](pyrowave/LOCAL_CHANGES.md) |

## ENet crate

The [tokio-enet notes](tokio-enet/LOCAL_CHANGES.md) describe the two
patches. The core crate uses an exact path dependency. Normal builds
use the checked-in source. To regenerate it, run
`scripts/vendor-tokio-enet.sh` with the published crate archive in Cargo's
registry cache or set `TOKIO_ENET_ARCHIVE` to the archive path as CI does.
The script checks the SHA-256 pin before applying the
numbered series from `tokio-enet-patches/`. Use `--check` to compare the
tree or `--test` to test a clean reconstruction.

## Source and patch format

`UPSTREAM` records `commit <40-character SHA>` and `describe <tag or short SHA>`.
The commit is authoritative; descriptions are human-readable. Patches use
`0001-description.patch`, `0002-description.patch`, and so on, in lexical order,
with paths relative to the upstream repository root. Prefer one concern per
patch and create patches with `git format-patch` in a temporary upstream
checkout. Preserve upstream license notices.

Never edit generated source directly. The two `scripts/vendor-*.sh` entry points
share `scripts/vendor-dependency.sh`: clone, check out the pin, apply each patch,
and copy the dependency's selected files. Regeneration replaces the tree only
after every patch applies, preserving the root `LOCAL_CHANGES.md` and the
[generated files](#generated-files).
`--check` rebuilds in a temporary directory and detects content, symlink,
executable-mode and file-inventory drift without rewriting source or pins.

The root Cargo patch keeps the upstream dependency declaration and substitutes
only the Pixelforge crate. Pixelforge keeps its upstream release tag, verified
against the base commit.
`--check` also checks these declarations, local crate versions and Cargo.lock.
PyroWave is a native library, not a Cargo dependency: `scripts/build-pyrowave.sh`
and `nix/pyrowave.nix` build `vendor/pyrowave` directly, and `--check` verifies
that `SOURCE_REVISION` in `pyrowave.rs` and Nix's `upstreamRevision` equal the
base commit. Its Granite changes are patch files inside the series
(`vendor/pyrowave/patches/`), applied by the vendored `checkout_granite.sh` or
by Nix to the pinned Granite; changing a Granite shader also means regenerating
`shaders/slangmosh_scaler.hpp` in the same change. Nightjar pins its own
decoder build of the same upstream, so bitstream changes must stay decodable
by it.

Nix includes the Pixelforge source tree through `nix/package.nix`'s vendor fileset.

## Generated files

PyroWave's `shaders/slangmosh.hpp` and `shaders/slangmosh_scaler.hpp` hold
compiled shaders and are written by the tool `slangmosh`. A small shader change
rewrites megabytes of them, so they are committed only in `pyrowave/` and never
in the patch series. The list is in `scripts/vendor-dependency.sh`, which keeps
the committed files and refuses a patch that contains one.

`pyrowave-patches/GENERATED` holds the SHA-256 of each of these files and of
every file it is made from: the command in `slangmosh.sh`, the JSON file, the
shaders it names and their includes, and for the scaler the pinned Granite
commit and the Granite patches. `--check` fails when an input changed, because
the header is then stale, and when a header changed on its own.

After a change to a shader or another input:

1. Write the patch without the generated files. In the temporary upstream
   checkout, with the patches as commits on top of the base:

   ```sh
   git format-patch --zero-commit --no-numbered <base> -- . \
     ':!shaders/slangmosh.hpp' ':!shaders/slangmosh_scaler.hpp'
   ```

2. Run `scripts/vendor-pyrowave.sh`. It warns that the header may be stale.
3. Build `slangmosh` from the Granite commit that `checkout_granite.sh` pins,
   with Granite's `GRANITE_TOOLS`, `GRANITE_VULKAN_SPIRV_CROSS` and
   `GRANITE_VULKAN_SHADER_MANAGER_RUNTIME_COMPILER` options on, and put it in
   `PATH`. Neither CI nor a normal build needs the tool.
4. Regenerate the headers in a copy, so that Granite stays out of the tree:

   ```sh
   copy="$(mktemp -d)"
   cp -a vendor/pyrowave/. "$copy/"
   (cd "$copy" && ./checkout_granite.sh && ./slangmosh.sh)
   cp "$copy"/shaders/slangmosh.hpp "$copy"/shaders/slangmosh_scaler.hpp vendor/pyrowave/shaders/
   ```

5. Record the result with `scripts/vendor-pyrowave.sh --update-generated`, then
   run `--check`. Never record a header that was not regenerated: the manifest
   is the only evidence that it belongs to the shaders.

## Updating

Review upstream changes and obtain owner approval before applying an upstream
update, following [the repository policy](../AGENTS.md#upstream-synchronization).
An update is a reviewed change, never an automatic tracking-branch build.

The daily [Vendor upstream workflow](../.github/workflows/vendor-upstream.yaml)
proposes updates: when PyroWave's default branch or a newer
Pixelforge release tag moves past the pin, it regenerates the tree with the existing patches,
moves the Cargo pins, runs `--check` and opens a `vendor-update/<dependency>`
pull request against `dev`. If that fails, usually because a patch no longer
applies or upstream changed a shader, it opens an issue instead. Merging that pull request is the approval;
the checklist in its description covers the steps below that it cannot run.
CI runs on these pull requests only when the `VENDOR_UPDATE_TOKEN` secret is set.

```sh
# After editing a patch, regenerate at the existing pin.
scripts/vendor-pixelforge.sh
scripts/vendor-pyrowave.sh

# Verify source reconstruction and pins.
scripts/vendor-pixelforge.sh --check
scripts/vendor-pyrowave.sh --check

# Run each dependency's hardware-independent regression suite.
scripts/vendor-pixelforge.sh --test
scripts/vendor-pyrowave.sh --test
```

To use an existing upstream Git checkout or mirror, add `--source /path/to/repo`
to regeneration or `--check`. The repository must contain the pinned commit and,
for Pixelforge, its release tag. This supports offline verification; it does not
change the upstream source recorded in Cargo or the pin.

For an approved base update, pass the exact upstream ref to the corresponding
script. Rebase each patch in order, dropping it only when upstream provides the
same behavior. Update the dependency's Cargo `rev` or `tag` and refresh
Cargo.lock, or for PyroWave `SOURCE_REVISION`, Nix's `upstreamRevision` and the
base in `docs/PYROWAVE.md`, and update its notes. Run the `--check` commands,
dependency tests and relevant workspace, Nix and hardware checks before
committing. If no patches remain,
review removal of the vendor override and return to the pinned upstream source.

## Validation

CI verifies reconstruction and pin consistency for every dependency and
runs the Pixelforge and tokio-enet tests explicitly. Both dependencies are
excluded from the workspace test suite. Maintenance-tool regression tests run with:

```sh
python3 -m unittest discover -s scripts -p 'test_vendor_dependency.py'
```

Dependency tests do not replace the GPU encode/decode and reconnect acceptance
checks documented in the local notes. `CARGO_TARGET_DIR`
can select the build-output directory for either `--test` command.
