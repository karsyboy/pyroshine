// The browser's PyroWave block layout and frame parsing (public/stream/pyrowave.js), from upstream
// Moonshine's ui/tests/pyrowave.mjs: the layout against the bitstream specification's block index
// loop, and a frame as Pyroshine's encoder writes it (a start-of-frame header, then blocks). The
// decoding itself needs WebGPU and is checked by streaming in a browser.
import { describe, expect, it } from "vitest";
import { Layout, frameHeader, scanFrame } from "../../public/stream/pyrowave.js";

/** The block index loop of the specification, written out as it is there. */
function specBlockCount(width, height, yuv420) {
  const align = (v) => Math.max(Math.ceil(v / 32) * 32, 128);
  const [aw, ah] = [align(width), align(height)];
  let count = 0;
  for (let level = 4; level >= 0; level--) {
    for (let component = 0; component < 3; component++) {
      if (level === 0 && component !== 0 && yuv420) continue;
      for (let band = level === 4 ? 0 : 1; band < 4; band++) {
        count += Math.ceil((aw >> (level + 1)) / 32) * Math.ceil((ah >> (level + 1)) / 32);
      }
    }
  }
  return count;
}

/** A start-of-frame header: 8 bytes, the size, sequence and block count, chroma and colour. */
function sequenceHeader(view, offset, { width, height, sequence, blocks, yuv444, hdr, limited }) {
  view.setUint32(offset, ((width - 1) | ((height - 1) << 14) | (sequence << 28) | (1 << 31)) >>> 0, true);
  const colour = hdr ? (1 << 27) | (1 << 28) | (1 << 29) : 0;
  view.setUint32(offset + 4, (blocks | (yuv444 ? 1 << 26 : 0) | colour | (limited ? 1 << 30 : 0)) >>> 0, true);
}

/** A block of `words` 32-bit words with index `index`. */
function block(view, offset, index, words) {
  view.setUint32(offset, (words << 16) >>> 0, true);
  view.setUint32(offset + 4, (index << 8) >>> 0, true);
}

describe("PyroWave layout", () => {
  it("counts the specification's blocks", () => {
    for (const [w, h] of [[1920, 1080], [2, 2], [334, 218], [3840, 2160], [16384, 16]]) {
      for (const yuv444 of [false, true]) {
        expect(new Layout(w, h, yuv444).count, `${w}x${h} ${yuv444 ? "4:4:4" : "4:2:0"}`).toBe(specBlockCount(w, h, !yuv444));
      }
    }
  });

  it("orders bands from the smallest level, luma first", () => {
    const layout = new Layout(1920, 1080, false);
    expect([layout.alignedWidth, layout.alignedHeight]).toEqual([1920, 1088]);
    expect(layout.bands[0][4][0].offset).toBe(0);
    expect(layout.bands[0][4][1].offset).toBe(4);
    expect(layout.bands[1][4][0].offset).toBe(16);
    const last = layout.bands[0][0][3];
    expect(last.offset + last.stride * last.rows).toBe(layout.count);
    expect(layout.bands[1][0]).toHaveLength(0);
    expect(layout.planeSize(1)).toEqual([960, 540]);
  });
});

describe("PyroWave frames", () => {
  it("read the start-of-frame header", () => {
    const bytes = new Uint8Array(8);
    sequenceHeader(new DataView(bytes.buffer), 0, { width: 1920, height: 1080, sequence: 3, blocks: 5, yuv444: true, hdr: true, limited: true });
    const header = frameHeader(bytes);
    expect([header.width, header.height, header.sequence, header.totalBlocks, header.code]).toEqual([1920, 1080, 3, 5, 0]);
    expect(header.yuv444).toBe(true);
    expect(header.color).toEqual({ bt2020Primaries: true, pq: true, bt2020Matrix: true, limitedRange: true, chromaSitingLeft: false });
  });

  it("find each block of a frame by its index, and refuse a torn one", () => {
    const layout = new Layout(256, 256, false);
    const bytes = new Uint8Array(8 + 12 + 8);
    const view = new DataView(bytes.buffer);
    sequenceHeader(view, 0, { width: 256, height: 256, sequence: 0, blocks: 2, yuv444: false, hdr: false, limited: true });
    block(view, 8, 7, 3);
    block(view, 20, 2, 2);
    const { offsets, header } = scanFrame(bytes, layout);
    expect(header.width).toBe(256);
    expect(offsets[7]).toBe(2);
    expect(offsets[2]).toBe(5);
    expect(offsets[0]).toBe(0xffffffff);
    expect(() => scanFrame(bytes.subarray(0, 24), layout)).toThrow();
  });
});
