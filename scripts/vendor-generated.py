#!/usr/bin/env python3
"""Check that a dependency's generated files belong to the sources they were made from.

The patch series does not hold generated files, and the tool that writes them
is not needed to build, so nothing else notices a stale one. The manifest
records the SHA-256 of each generated file and of every input it was made from.

Called by vendor-dependency.sh, which names the generated files:
vendor-generated.py {check|update} DEPENDENCY "FILE INPUT..."...
An input is a path or glob in the vendored tree. The shaders a slangmosh JSON
file names, and the files they include, are added to the inputs automatically.
"""
import hashlib
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
INCLUDE = re.compile(rb'^\s*#\s*include\s+"([^"]+)"', re.MULTILINE)


def references(path):
    """The files that an input makes the generator read."""
    if path.suffix == ".json":
        return [shader["path"] for shader in json.loads(path.read_text())["shaders"]]
    if path.suffix in (".comp", ".vert", ".frag", ".h"):
        return [name.decode() for name in INCLUDE.findall(path.read_bytes())]
    return []


def find_inputs(vendor, patterns):
    pending = []
    for pattern in patterns:
        matches = sorted(vendor.glob(pattern))
        if not matches:
            raise ValueError(f"input {pattern} is missing")
        pending += matches
    found = set()
    while pending:
        path = pending.pop()
        if path in found:
            continue
        found.add(path)
        for name in references(path):
            target = (path.parent / name).resolve()
            if not target.is_file() or not target.is_relative_to(vendor):
                raise ValueError(f"{path.relative_to(vendor)} reads {name}, which is not in the tree")
            pending.append(target)
    return sorted(str(path.relative_to(vendor)) for path in found)


def measure(vendor, specs):
    """Map each generated file to its own hash and the hashes of its inputs."""
    def digest(name):
        return hashlib.sha256((vendor / name).read_bytes()).hexdigest()

    result = {}
    for spec in specs:
        name, *patterns = spec.split()
        result[name] = (digest(name), {path: digest(path) for path in find_inputs(vendor, patterns)})
    return result


def read_manifest(path):
    result = {}
    for line in path.read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        kind, digest, name = line.split(" ", 2)
        if kind == "generated":
            inputs = {}
            result[name] = (digest, inputs)
        elif kind == "input" and result:
            inputs[name] = digest
        else:
            raise ValueError(f"invalid line in {path.name}: {line}")
    return result


def write_manifest(path, dependency, files):
    lines = [f"# Written by scripts/vendor-{dependency}.sh --update-generated; see vendor/README.md."]
    for name, (digest, inputs) in files.items():
        lines += ["", f"generated {digest} {name}"]
        lines += [f"input {digest} {path}" for path, digest in inputs.items()]
    path.write_text("\n".join(lines) + "\n")


def problems(dependency, recorded, current):
    update = f"scripts/vendor-{dependency}.sh --update-generated"
    for name in sorted(recorded.keys() - current.keys()):
        yield f"{name} is in the manifest but is no longer a generated file; run {update}"
    for name, (digest, inputs) in current.items():
        if name not in recorded:
            yield f"{name} is not in the manifest; run {update}"
            continue
        old_digest, old_inputs = recorded[name]
        changed = sorted(path for path in inputs.keys() | old_inputs.keys()
                         if inputs.get(path) != old_inputs.get(path))
        if changed:
            yield (f"{name} may be stale, because its inputs changed: {', '.join(changed)}. "
                   f"Regenerate it with vendor/{dependency}/slangmosh.sh, then run {update} "
                   '(see "Generated files" in vendor/README.md)')
        elif digest != old_digest:
            yield (f"{name} changed, but its inputs did not. Restore it, "
                   f"or run {update} if it was regenerated on purpose")


def main(mode, dependency, *specs):
    vendor = ROOT / "vendor" / dependency
    manifest = ROOT / "vendor" / f"{dependency}-patches" / "GENERATED"
    current = measure(vendor, specs)
    recorded = read_manifest(manifest) if manifest.exists() else {}
    if mode == "update":
        for name, (digest, inputs) in current.items():
            if name in recorded and recorded[name][0] == digest and recorded[name][1] != inputs:
                print(f"note: the inputs of {name} changed, but the file did not. "
                      "That is right only if regenerating it gave the same file.")
        write_manifest(manifest, dependency, current)
        print(f"{manifest.relative_to(ROOT)} written.")
        return
    errors = list(problems(dependency, recorded, current))
    if errors:
        raise ValueError("\nerror: ".join(errors))


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"error: {error}")
