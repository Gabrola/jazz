import { bytesToHex } from "../hex.js";
import { PostcardWriter, type NativeRowBatch } from "./native-codec.js";
import { writeValueType, type ValueType } from "./native-row-codec.js";

/**
 * An injective structural key for a native ValueType.
 *
 * Scalar, internal, array, and nullable types are encoded directly as compact
 * length-framed strings (zero `PostcardWriter` / `Uint8Array` / hex work on
 * the hot read path); complex enum payloads delegate to the wire codec.
 */
export function valueTypeCacheKey(type: ValueType): string {
  switch (type.tag) {
    case 0:
    case 1:
    case 2:
    case 3:
    case 4:
    case 5:
    case 6:
    case 7:
    case 8:
    case 9:
    case 11:
      return String(type.tag);
    case 10: {
      const internal = type.internal;
      if (!internal) break;
      if (internal.tag === 2) {
        if (internal.kind == null) break;
        return `10:2:${internal.kind}`;
      }
      return `10:${internal.tag}`;
    }
    case 14:
      if (!type.inner) break;
      return `14[${valueTypeCacheKey(type.inner)}]`;
    case 15:
      if (!type.inner) break;
      return `15(${valueTypeCacheKey(type.inner)})`;
    case 13: {
      const members = type.members ?? (type.inner ? [type.inner] : []);
      let out = `13<${members.length}:`;
      for (let i = 0; i < members.length; i += 1) {
        const key = valueTypeCacheKey(members[i]!);
        out += `${key.length}:${key};`;
      }
      return `${out}>`;
    }
    case 16: {
      const fields = type.record;
      if (!fields) break;
      let out = `16{${fields.length}:`;
      for (let i = 0; i < fields.length; i += 1) {
        const field = fields[i]!;
        const name = field.name ?? "";
        const key = valueTypeCacheKey(field.valueType);
        out += `${name.length}:${name}=${key.length}:${key};`;
      }
      return `${out}}`;
    }
    default:
      break;
  }
  const writer = new PostcardWriter();
  writeValueType(writer, type);
  return `w:${bytesToHex(writer.finish())}`;
}

/** An injective cache key for the descriptor that controls row decoding. */
export function nativeRowFieldPlanCacheKey(
  batch: Pick<NativeRowBatch, "table" | "descriptor">,
): string {
  const { table, descriptor } = batch;
  let key = `${table.length}:${table}|${descriptor.length}|`;
  for (let i = 0; i < descriptor.length; i += 1) {
    const field = descriptor[i]!;
    const typeKey = valueTypeCacheKey(field.valueType);
    if (field.kind === "stored-column") {
      key += `0:${field.id}:${field.outputName.length}:${field.outputName}:${typeKey.length}:${typeKey};`;
    } else if (field.kind === "result-field") {
      key += `1:${field.name.length}:${field.name}:${typeKey.length}:${typeKey};`;
    } else {
      key += `2:${field.name.length}:${field.name}:${typeKey.length}:${typeKey};`;
    }
  }
  return key;
}
