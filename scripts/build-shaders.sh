#!/usr/bin/env bash
# Regenerate the precompiled SPIR-V embedded by moonshine-core. Run after
# editing a shader and commit the .spv together with its source.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
shaders="${root}/moonshine-core/src/session/stream/video/pipeline/shaders"
compile() {
  if command -v glslc >/dev/null; then
    glslc --target-env=vulkan1.1 -O "$@"
  else
    glslangValidator -V --target-env vulkan1.1 -Os "$@"
  fi
}
for source in "${shaders}"/*.comp; do
  compile "${source}" -o "${source%.comp}.spv"
done
for name in convert convert_image_10 convert_image_normalized_10; do
  compile -DHDR_LUMINANCE=1 "${shaders}/${name}.comp" -o "${shaders}/${name}_luminance.spv"
done
compile -DPACKED_CHROMA=1 "${shaders}/convert.comp" -o "${shaders}/convert_packed_chroma.spv"
compile -DPACKED_CHROMA=1 -DHDR_LUMINANCE=1 "${shaders}/convert.comp" -o "${shaders}/convert_packed_chroma_luminance.spv"
