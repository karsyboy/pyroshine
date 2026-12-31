#!/usr/bin/env bash
# Shared implementation for vendor-pixelforge.sh and vendor-pyrowave.sh.
# See vendor/README.md. Do not invoke this helper directly.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dependency="${1:?missing dependency}"
shift
# Files a tool generates from other files of the tree: "FILE INPUT...". They are
# kept as committed instead of being patched, and vendor-generated.py checks
# them against their inputs (vendor/README.md, "Generated files").
generated=()
case "${dependency}" in
  pixelforge)
    upstream="https://github.com/hgaiser/pixelforge"
    files=(Cargo.toml LICENSE README.md CHANGELOG.md benches src shader tests)
    ;;
  pyrowave)
    # The library build and its tests; Metal, Android, evaluation data and
    # development tools are left out. Entries may be shell globs.
    upstream="https://github.com/Themaister/pyrowave"
    files=(CMakeLists.txt LICENSE README.md bitstream checkout_granite.sh com_ptr.hpp
      encode_desktop.cpp link.T patches pkg-config pyrowave-shared.def pyrowave.h
      'pyrowave_*.cpp' 'pyrowave_*.hpp' shaders slangmosh.sh tests yuv4mpeg.cpp yuv4mpeg.hpp)
    # The scaler shader is in Granite, so its inputs are Granite's pin and the
    # patches to it.
    generated=(
      'shaders/slangmosh.hpp slangmosh.sh shaders/slangmosh.json'
      'shaders/slangmosh_scaler.hpp slangmosh.sh checkout_granite.sh patches/*.patch'
    )
    ;;
  *) echo "error: unknown dependency ${dependency}" >&2; exit 1 ;;
esac
vendor="${root}/vendor/${dependency}"
patches="${root}/vendor/${dependency}-patches"
base_file="${patches}/UPSTREAM"
mode=regenerate
ref=""
source="${upstream}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --check|--test|--update-generated)
      [[ "${mode}" == regenerate && -z "${ref}" ]] || { echo "error: choose one operation" >&2; exit 1; }
      mode="${1#--}"
      ;;
    --source)
      [[ $# -ge 2 && -d "$2" ]] || { echo "error: --source requires a local Git repository" >&2; exit 1; }
      source="$2"
      shift
      ;;
    -*) echo "error: unknown option $1" >&2; exit 1 ;;
    *)
      [[ "${mode}" == regenerate && -z "${ref}" ]] || { echo "error: choose one operation" >&2; exit 1; }
      ref="$1"
      ;;
  esac
  shift
done

if [[ "${mode}" == test ]]; then
  if [[ "${dependency}" == pixelforge ]]; then
    copy="$(mktemp -d)"
    trap 'rm -rf "${copy}"' EXIT
    cp -a "${vendor}/." "${copy}/"
    # A standalone workspace for the copy. Upstream's own `[workspace]` names
    # its `tools` crate, which is not vendored, so keep only the root package.
    if grep -q '^\[workspace\]' "${copy}/Cargo.toml"; then
      sed -i '/^\[workspace\]/,/^\[/{/^members = /d}' "${copy}/Cargo.toml"
    else
      printf '\n[workspace]\n' >> "${copy}/Cargo.toml"
    fi
    cargo test --manifest-path "${copy}/Cargo.toml" \
      --target-dir "${CARGO_TARGET_DIR:-${root}/target}/vendor-pixelforge" --lib
  else
    # CPU-only checks; the GPU tests are in vendor/pyrowave/LOCAL_CHANGES.md.
    build="${CARGO_TARGET_DIR:-${root}/target}/vendor-pyrowave"
    "${root}/scripts/build-pyrowave.sh" "${build}" "${build}/install"
  fi
  exit 0
fi

if [[ "${mode}" == update-generated ]]; then
  [[ ${#generated[@]} -gt 0 ]] || { echo "error: ${dependency} has no generated files" >&2; exit 1; }
  python3 "${root}/scripts/vendor-generated.py" update "${dependency}" "${generated[@]}"
  exit 0
fi

for entry in "${generated[@]}"; do
  [[ -f "${vendor}/${entry%% *}" ]] || {
    echo "error: vendor/${dependency}/${entry%% *} is missing. It is not in the patches; restore it from Git." >&2
    exit 1
  }
done
pinned="$(sed -n 's/^commit //p' "${base_file}")"
[[ "${pinned}" =~ ^[0-9a-f]{40}$ ]] || { echo "error: invalid commit in ${base_file}" >&2; exit 1; }
[[ -n "${ref}" ]] || ref="${pinned}"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
git clone --quiet --no-hardlinks "${source}" "${work}/src"
git -C "${work}/src" checkout --quiet --detach "${ref}"
commit="$(git -C "${work}/src" rev-parse HEAD)"
describe="$(git -C "${work}/src" describe --tags --always)"
# A Pixelforge release published to crates.io without its Git tag is named by
# its manifest version; Cargo then pins the commit instead of the tag.
if [[ "${dependency}" == pixelforge ]] && ! git -C "${work}/src" describe --tags --exact-match >/dev/null 2>&1; then
  version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "${work}/src/Cargo.toml" | head -n1)"
  [[ -n "${version}" ]] && describe="v${version}"
fi

count=0
for patch in "${patches}"/[0-9][0-9][0-9][0-9]-*.patch; do
  [[ -e "${patch}" ]] || continue
  if ! git -C "${work}/src" apply --check "${patch}" 2>"${work}/apply.log"; then
    echo "error: $(basename "${patch}") no longer applies to ${describe} (${commit}):" >&2
    cat "${work}/apply.log" >&2
    echo "Rebase the patch onto the new upstream, or drop it if upstream fixed the issue." >&2
    exit 1
  fi
  touched="$(git -C "${work}/src" apply --numstat "${patch}" | cut -f3)"
  for entry in "${generated[@]}"; do
    if grep -qxF -- "${entry%% *}" <<<"${touched}"; then
      echo "error: $(basename "${patch}") changes the generated file ${entry%% *}." >&2
      echo "Write the patch again without it; see \"Generated files\" in vendor/README.md." >&2
      exit 1
    fi
  done
  git -C "${work}/src" apply "${patch}"
  count=$((count + 1))
done
mkdir "${work}/out"
for file in "${files[@]}"; do
  # Unquoted so that glob entries expand; a pattern matching nothing stays
  # literal and fails the existence check.
  matches=("${work}/src/"${file})
  [[ -e "${matches[0]}" ]] || { echo "error: ${file} is missing upstream" >&2; exit 1; }
  cp -a "${matches[@]}" "${work}/out/"
done
# Keep the committed content of generated files, with upstream's file mode.
for entry in "${generated[@]}"; do
  cat "${vendor}/${entry%% *}" > "${work}/out/${entry%% *}"
done

if [[ "${mode}" == check ]]; then
  cp -a "${vendor}/LOCAL_CHANGES.md" "${work}/out/"
  if ! git diff --no-index --exit-code -- "${work}/out" "${vendor}"; then
    echo "error: vendor/${dependency} differs from upstream ${describe} plus the patches." >&2
    echo "Move local edits into vendor/${dependency}-patches/ and regenerate." >&2
    exit 1
  fi
  if [[ "${dependency}" == pixelforge ]]; then
    tag="$(sed -n 's/^describe //p' "${base_file}")"
    # An untagged release (see above) is checked by its manifest version.
    if git -C "${work}/src" rev-parse --verify --quiet "refs/tags/${tag}" >/dev/null; then
      [[ "$(git -C "${work}/src" rev-parse "${tag}^{commit}")" == "${commit}" ]] || {
        echo "error: Pixelforge tag does not resolve to the pinned commit" >&2; exit 1;
      }
    elif [[ "${tag}" != "${describe}" ]]; then
      echo "error: untagged Pixelforge ${commit} is ${describe}, not ${tag}" >&2; exit 1
    fi
  fi
  python3 "${root}/scripts/check-vendor-pins.py" "${dependency}"
  if [[ ${#generated[@]} -gt 0 ]]; then
    python3 "${root}/scripts/vendor-generated.py" check "${dependency}" "${generated[@]}"
  fi
  echo "vendor/${dependency} matches ${commit} plus ${count} patch(es); pins agree."
  exit 0
fi

# Finish reconstruction before replacing files; preserve the maintained notes.
mkdir -p "${vendor}"
find "${vendor}" -mindepth 1 -maxdepth 1 ! -name LOCAL_CHANGES.md -exec rm -rf {} +
cp -a "${work}/out/." "${vendor}/"
printf 'commit %s\ndescribe %s\n' "${commit}" "${describe}" > "${base_file}"
echo "vendor/${dependency} regenerated from ${describe} (${commit}), ${count} patch(es)."
if [[ ${#generated[@]} -gt 0 ]]; then
  # Not a failure: the new inputs must be in place before the file is regenerated.
  python3 "${root}/scripts/vendor-generated.py" check "${dependency}" "${generated[@]}" \
    || echo "warning: --check fails until this is resolved." >&2
fi
echo "When changing the base, update Cargo pins and LOCAL_CHANGES.md, then run --check and --test."
