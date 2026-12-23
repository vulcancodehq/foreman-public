import assert from "node:assert/strict";
import { crc32, inflateRawSync } from "node:zlib";

const END_SIGNATURE = Buffer.from("PK\x05\x06", "latin1");
const ENTRY_SIGNATURE = 0x02014b50;
const LOCAL_SIGNATURE = 0x04034b50;
const FILE_TYPE_MASK = 0o170000;
const REGULAR_FILE = 0o100000;

function readEntry(zip: Buffer, offset: number) {
  assert.equal(zip.readUInt32LE(offset), ENTRY_SIGNATURE, "Invalid ZIP entry");
  const nameEnd = offset + 46 + zip.readUInt16LE(offset + 28);
  const type = (zip.readUInt32LE(offset + 38) >>> 16) & FILE_TYPE_MASK;

  return {
    name: zip.toString("utf8", offset + 46, nameEnd),
    regular: type === 0 || type === REGULAR_FILE,
    method: zip.readUInt16LE(offset + 10),
    checksum: zip.readUInt32LE(offset + 16),
    compressedSize: zip.readUInt32LE(offset + 20),
    size: zip.readUInt32LE(offset + 24),
    local: zip.readUInt32LE(offset + 42),
    next:
      nameEnd + zip.readUInt16LE(offset + 30) + zip.readUInt16LE(offset + 32),
  };
}

function readContent(zip: Buffer, entry: ReturnType<typeof readEntry>): Buffer {
  const { name, method, local, size } = entry;
  assert.equal(zip.readUInt32LE(local), LOCAL_SIGNATURE, "Invalid ZIP header");
  const start =
    local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
  const data = zip.subarray(start, start + entry.compressedSize);
  assert.ok(method === 0 || method === 8, `Unsupported ZIP method for ${name}`);
  const content =
    method === 0
      ? data
      : inflateRawSync(data, { maxOutputLength: Math.max(size, 1) });
  assert.ok(
    content.length === size && crc32(content) === entry.checksum,
    `Corrupt ZIP entry ${name}`,
  );

  return content;
}

/** Reads a ZIP that holds exactly the expected names as regular files. */
export function readZip(
  zip: Buffer,
  expected: readonly string[],
): Map<string, Buffer> {
  const end = zip.lastIndexOf(END_SIGNATURE);
  assert.ok(end >= 0, "Not a ZIP archive");
  const files = new Map<string, Buffer>();
  let offset = zip.readUInt32LE(end + 16);
  for (let count = zip.readUInt16LE(end + 10); count > 0; count--) {
    const entry = readEntry(zip, offset);
    const { name, regular } = entry;
    assert.ok(
      regular && expected.includes(name) && !files.has(name),
      `Unexpected ZIP entry ${JSON.stringify(name)}`,
    );
    files.set(name, readContent(zip, entry));
    offset = entry.next;
  }
  assert.equal(files.size, expected.length, "ZIP archive is incomplete");

  return files;
}
