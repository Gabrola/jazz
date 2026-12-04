/**
 * Lowercase hex formatting shared by runtime hot paths.
 *
 * `Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")`
 * allocates a string per byte plus an intermediate array; a 256-entry lookup
 * table with string concatenation produces the same text an order of
 * magnitude faster, which matters for per-row result keys and UUID decoding.
 */

const BYTE_HEX: readonly string[] = Array.from({ length: 256 }, (_, byte) =>
  byte.toString(16).padStart(2, "0"),
);

/** Lowercase hex of every byte, without separators. */
export function bytesToHex(bytes: ArrayLike<number>): string {
  let hex = "";
  for (let index = 0; index < bytes.length; index++) {
    hex += BYTE_HEX[bytes[index]! & 0xff]!;
  }
  return hex;
}

/** Canonical lowercase `8-4-4-4-12` UUID text for the 16 bytes at `offset`. */
export function formatUuidAt(bytes: ArrayLike<number>, offset: number): string {
  return (
    BYTE_HEX[bytes[offset]! & 0xff]! +
    BYTE_HEX[bytes[offset + 1]! & 0xff]! +
    BYTE_HEX[bytes[offset + 2]! & 0xff]! +
    BYTE_HEX[bytes[offset + 3]! & 0xff]! +
    "-" +
    BYTE_HEX[bytes[offset + 4]! & 0xff]! +
    BYTE_HEX[bytes[offset + 5]! & 0xff]! +
    "-" +
    BYTE_HEX[bytes[offset + 6]! & 0xff]! +
    BYTE_HEX[bytes[offset + 7]! & 0xff]! +
    "-" +
    BYTE_HEX[bytes[offset + 8]! & 0xff]! +
    BYTE_HEX[bytes[offset + 9]! & 0xff]! +
    "-" +
    BYTE_HEX[bytes[offset + 10]! & 0xff]! +
    BYTE_HEX[bytes[offset + 11]! & 0xff]! +
    BYTE_HEX[bytes[offset + 12]! & 0xff]! +
    BYTE_HEX[bytes[offset + 13]! & 0xff]! +
    BYTE_HEX[bytes[offset + 14]! & 0xff]! +
    BYTE_HEX[bytes[offset + 15]! & 0xff]!
  );
}

const HEX_NIBBLE = new Int8Array(128).fill(-1);
for (let i = 0; i < 10; i += 1) HEX_NIBBLE[48 + i] = i;
for (let i = 0; i < 6; i += 1) {
  HEX_NIBBLE[65 + i] = 10 + i;
  HEX_NIBBLE[97 + i] = 10 + i;
}

/**
 * The 16 bytes of UUID text, or undefined unless it is hyphenated
 * `8-4-4-4-12` or 32 plain hex digits: the forms Rust's `Uuid::parse_str`
 * reads too. Dashes anywhere else are refused.
 */
export function parseUuidBytes(text: string): Uint8Array | undefined {
  const len = text.length;
  let hyphenated: boolean;
  if (len === 36) {
    if (
      text.charCodeAt(8) !== 45 ||
      text.charCodeAt(13) !== 45 ||
      text.charCodeAt(18) !== 45 ||
      text.charCodeAt(23) !== 45
    ) {
      return undefined;
    }
    hyphenated = true;
  } else if (len === 32) {
    hyphenated = false;
  } else {
    return undefined;
  }
  const bytes = new Uint8Array(16);
  let pos = 0;
  for (let i = 0; i < 16; i += 1) {
    if (hyphenated && (i === 4 || i === 6 || i === 8 || i === 10)) pos += 1;
    const c1 = text.charCodeAt(pos);
    const c2 = text.charCodeAt(pos + 1);
    const hi = c1 < 128 ? HEX_NIBBLE[c1]! : -1;
    const lo = c2 < 128 ? HEX_NIBBLE[c2]! : -1;
    if ((hi | lo) < 0) return undefined;
    bytes[i] = (hi << 4) | lo;
    pos += 2;
  }
  return bytes;
}

/** Canonical lowercase `8-4-4-4-12` UUID text for 16 bytes. */
export function formatUuid(bytes: Uint8Array): string {
  return formatUuidAt(bytes, 0);
}
