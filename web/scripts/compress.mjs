// Stores the built text files as gzip: `app.js` becomes `app.js.gz`. The
// server sends such a file under its own name with `Content-Encoding: gzip`,
// so the files take about a third of the room in the package and on the wire.
// `index.html` and `pyroshine-web.json` stay plain, because the server and
// people look for them by name; licence texts stay readable. Pictures and
// fonts are compressed already.
import { readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { extname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const root = fileURLToPath(new URL("../dist", import.meta.url));
const text = new Set([".html", ".js", ".mjs", ".css", ".json", ".webmanifest", ".svg"]);
const plain = new Set(["index.html", "pyroshine-web.json"]);
// The server compresses nothing smaller either.
const smallest = 1024;

let before = 0;
let after = 0;
let files = 0;
for (const name of readdirSync(root, { recursive: true })) {
  const path = join(root, name);
  if (!statSync(path).isFile() || !text.has(extname(path)) || plain.has(relative(root, path))) {
    continue;
  }
  const content = readFileSync(path);
  if (content.length < smallest) {
    continue;
  }
  const packed = gzipSync(content, { level: 9 });
  if (packed.length >= content.length) {
    continue;
  }
  writeFileSync(`${path}.gz`, packed);
  rmSync(path);
  before += content.length;
  after += packed.length;
  files += 1;
}
console.log(`Stored ${files} files as gzip: ${before} -> ${after} bytes.`);
