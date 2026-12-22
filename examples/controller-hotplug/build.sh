#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    printf 'Usage: %s <output-directory>\n' "$0" >&2
    exit 2
fi

source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
mkdir -p -- "$1"
"${MINGW_CC:-x86_64-w64-mingw32-gcc}" \
    -std=c17 -O2 -Wall -Wextra -Werror -mwindows \
    "$source_dir/controller-hotplug.c" -o "$1/controller-hotplug.exe" \
    -ldinput8 -ldxguid -lxinput -lhid -luser32
