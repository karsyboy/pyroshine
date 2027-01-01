#!/usr/bin/env python3
"""Stage the pinned NVIDIA runtime and notices for a Pyroshine build."""

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import shutil
import tempfile
import urllib.request
import zipfile

DIST = Path(__file__).resolve().parents[1] / "dist"
MODEL_NOTICE = "Licensed by NVIDIA Corporation under the NVIDIA Open Model License\n"


def stage(wheel, output):
    pin = json.loads((DIST / "truehdr-wheel.json").read_text())
    libraries = (DIST / "truehdr-libraries.txt").read_text().splitlines()
    provenance = json.dumps(pin, indent=2) + "\n"
    stamp = output / "runtime-provenance.json"
    if stamp.is_file() and stamp.read_text() == provenance and all(
        (output / name).is_file() for name in libraries
    ) and (output / "licenses").is_dir() and (output / "Notice").is_file():
        return
    if output.exists():
        raise ValueError(f"{output} already exists with a different or incomplete runtime")

    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="truehdr-", dir=output.parent) as temp:
        staging = Path(temp) / "runtime"
        if wheel is None:
            wheel = Path(temp) / "nvidia-vfx.whl"
            with urllib.request.urlopen(pin["url"], timeout=60) as response, wheel.open("wb") as file:
                shutil.copyfileobj(response, file)
        with wheel.open("rb") as file:
            digest = hashlib.file_digest(file, "sha256").hexdigest()
        if digest != pin["sha256"]:
            raise ValueError(f"NVIDIA wheel SHA-256 mismatch: got {digest}")

        with zipfile.ZipFile(wheel) as archive:
            terms_prefix = "nvidia_vfx-0.2.1.0.dist-info/licenses/"
            terms = [PurePosixPath(name) for name in archive.namelist()
                     if name.startswith(terms_prefix) and not name.endswith("/")]
            if not terms:
                raise ValueError("NVIDIA wheel is missing its license files")
            entries = [(name, Path(name)) for name in libraries]
            for name in terms:
                relative = name.relative_to(terms_prefix)
                if ".." in relative.parts:
                    raise ValueError(f"Invalid NVIDIA license path: {name}")
                entries.append((str(name), Path("licenses", relative)))
            for name, relative in entries:
                target = staging / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(name) as source, target.open("xb") as file:
                    shutil.copyfileobj(source, file)
        (staging / "Notice").write_text(MODEL_NOTICE)
        (staging / stamp.name).write_text(provenance)
        staging.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--wheel", type=Path, help="Use a local copy of the pinned NVIDIA archive")
    args = parser.parse_args()
    stage(args.wheel, args.output)


if __name__ == "__main__":
    main()
