#!/usr/bin/env bash
# Rebuild from the exact published crate, without changing the Cargo cache.
set -euo pipefail
cd "$(dirname "$0")/.."
patches=vendor/tokio-enet-patches
dest=vendor/tokio-enet
version=$(awk '$1 == "describe" {print $2}' "$patches/UPSTREAM")
sha=$(awk '$1 == "sha256" {print $2}' "$patches/UPSTREAM")
archive=( "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"tokio-enet-$version.crate" )
archive_file=${TOKIO_ENET_ARCHIVE:-${archive[0]}}
if [[ ! -f "$archive_file" ]]; then
    echo "Missing tokio-enet-$version.crate in Cargo cache. Set TOKIO_ENET_ARCHIVE to the published archive." >&2
    exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
printf '%s  %s\n' "$sha" "$archive_file" | sha256sum --check -
tar -xzf "$archive_file" -C "$tmp" --strip-components=1 "tokio-enet-$version"/{Cargo.toml,README.md,LICENSE,src,tests}
for file in "$patches"/*.patch; do
    patch --batch --fuzz=0 --no-backup-if-mismatch -d "$tmp" -p1 < "$file"
done
case "${1:-}" in
    --check) diff -ru --exclude=LOCAL_CHANGES.md "$tmp" "$dest" ;;
    --test) (cd "$tmp" && cargo test) ;;
    "") mkdir -p "$dest"
        rm -rf "$dest/src" "$dest/tests"
        cp -R "$tmp"/. "$dest/" ;;
    *) echo "usage: $0 [--check|--test]" >&2; exit 2 ;;
esac
