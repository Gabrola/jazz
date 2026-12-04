import { Utf8Decoder } from "../utf8.js";
import { bytesToHex, formatUuidAt, parseUuidBytes } from "../hex.js";
import type { ColumnDescriptor, ColumnType, Value, WasmRow } from "../../drivers/types.js";
import { exactSignedI64 } from "./exact-integer.js";
import { concatBytes, isValidUtf8 } from "../util.js";

const textDecoder = new Utf8Decoder({ fatal: true });
const textEncoder = new TextEncoder();
const scratch8 = new Uint8Array(8);
const scratch8View = new DataView(scratch8.buffer);

/** Decode a little-endian signed 32-bit integer without materializing `bytes.buffer`. */
export function readI32Le(bytes: Uint8Array): number {
  if (bytes.length < 4) throw new RangeError("expected at least 4 bytes for i32");
  return bytes[0]! | (bytes[1]! << 8) | (bytes[2]! << 16) | (bytes[3]! << 24);
}

/** Decode a little-endian unsigned 64-bit integer as a JS number without `DataView` or `BigInt` on the safe-integer path. */
export function readU64LeAsNumber(bytes: Uint8Array): number {
  if (bytes.length < 8) throw new RangeError("expected at least 8 bytes for u64");
  const lo = (bytes[0]! | (bytes[1]! << 8) | (bytes[2]! << 16) | (bytes[3]! << 24)) >>> 0;
  const hi = (bytes[4]! | (bytes[5]! << 8) | (bytes[6]! << 16) | (bytes[7]! << 24)) >>> 0;
  if (hi < 0x200000) return hi * 0x100000000 + lo;
  return Number((BigInt(hi) << 32n) | BigInt(lo));
}

/** Decode a little-endian unsigned 64-bit integer as `bigint` without materializing `bytes.buffer`. */
export function readU64LeBigInt(bytes: Uint8Array): bigint {
  if (bytes.length < 8) throw new RangeError("expected at least 8 bytes for u64");
  const lo = (bytes[0]! | (bytes[1]! << 8) | (bytes[2]! << 16) | (bytes[3]! << 24)) >>> 0;
  const hi = (bytes[4]! | (bytes[5]! << 8) | (bytes[6]! << 16) | (bytes[7]! << 24)) >>> 0;
  return (BigInt(hi) << 32n) | BigInt(lo);
}

/** Decode a little-endian signed 64-bit integer as `bigint` without materializing `bytes.buffer`. */
export function readI64LeBigInt(bytes: Uint8Array): bigint {
  if (bytes.length < 8) throw new RangeError("expected at least 8 bytes for i64");
  const lo = (bytes[0]! | (bytes[1]! << 8) | (bytes[2]! << 16) | (bytes[3]! << 24)) >>> 0;
  const hi = bytes[4]! | (bytes[5]! << 8) | (bytes[6]! << 16) | (bytes[7]! << 24);
  return (BigInt(hi) << 32n) + BigInt(lo);
}

/** Decode a little-endian IEEE-754 float64 without materializing `bytes.buffer`. */
export function readF64Le(bytes: Uint8Array): number {
  if (bytes.length < 8) throw new RangeError("expected at least 8 bytes for f64");
  for (let i = 0; i < 8; i += 1) scratch8[i] = bytes[i]!;
  return scratch8View.getFloat64(0, true);
}

export type ValueType = {
  tag: number;
  internal?: { tag: number; kind?: number };
  inner?: ValueType;
  members?: ValueType[];
  record?: DescriptorField[];
  enumSchema?: EnumSchema;
};
export type DescriptorField = { name?: string; valueType: ValueType };
export type EnumSchema = {
  registryId?: number;
  name: string;
  variants?: string[];
  cases?: { name: string; payload: DescriptorField[] }[];
};
export type NativeRow = { rowId: Uint8Array; deleted: boolean; raw: Uint8Array };
export type NativeStoredColumnDescriptorField = {
  id: number;
  outputName: string;
  valueType: ValueType;
  kind: "stored-column";
};
export type NativeResultFieldDescriptorField = {
  name: string;
  valueType: ValueType;
  kind: "result-field";
};
export type NativeHiddenMetadataDescriptorField = {
  name: string;
  valueType: ValueType;
  kind: "hidden-metadata";
};
/** Explicit Rust-to-JavaScript provenance for one descriptor field. */
export type NativeRowDescriptorField =
  | NativeStoredColumnDescriptorField
  | NativeResultFieldDescriptorField
  | NativeHiddenMetadataDescriptorField;

/**
 * The producer owns a publication field's public identity. Hidden metadata is
 * carried in the same record only for decoding and never has a public binding.
 */
export function nativeRowDescriptorPublicName(field: NativeRowDescriptorField): string | undefined {
  if (field.kind === "hidden-metadata") return undefined;
  return field.kind === "stored-column" ? field.outputName : field.name;
}
export type NativeRowBatch = {
  table: string;
  descriptor: NativeRowDescriptorField[];
  rows: NativeRow[];
};
export type NativeRemovedRow = { table: string; rowId: Uint8Array };
export type NativeSubscriptionDelta = {
  added: NativeRowBatch[];
  updated: NativeRowBatch[];
  removed: NativeRemovedRow[];
  addedOccurrenceKeys: Uint8Array[];
  updatedOccurrenceKeys: Uint8Array[];
  removedOccurrenceKeys: Uint8Array[];
  addedIndices: number[];
  updatedPreviousIndices: number[];
  updatedIndices: number[];
  removedIndices: number[];
  /** Per updated row: each opted-in column's splices from its previous result. */
  updatedSplices: Array<Array<{ column: string; splices: NativeSplice[] }>>;
};
/** One edit of a large value: bytes, and for text the same edit in UTF-16 units. */
export type NativeSplice = {
  at: number;
  delete: number;
  insert: Uint8Array;
  atUtf16: number;
  deleteUtf16: number;
};
export type NativeRelationSubscriptionSnapshot = {
  rootCount: number;
  rows: NativeRowBatch[];
};

type PostcardReaderLike = {
  string(): string;
  u64(): number;
  option<T>(readValue: (reader: PostcardReaderLike) => T): T | undefined;
  bytes(): Uint8Array;
  bool(): boolean;
  readVec<T>(readItem: (reader: PostcardReaderLike) => T): T[];
  done(): boolean;
};

type PostcardWriterLike = {
  u64(value: number): void;
  vec(writeItem: (writer: PostcardWriterLike, index: number) => void, length: number): void;
  some(writeValue: (writer: PostcardWriterLike) => void): void;
  string(value: string): void;
  enumUnit(tag: number): void;
  bytes(value: Uint8Array): void;
  u32Le(value: number): void;
  finish(): Uint8Array;
};

export function readNativeRowBatch(reader: PostcardReaderLike): NativeRowBatch {
  return {
    table: reader.string(),
    descriptor: readNativeRowDescriptor(reader),
    rows: reader.readVec((rowReader) => ({
      rowId: rowReader.bytes(),
      deleted: rowReader.bool(),
      raw: rowReader.bytes(),
    })),
  };
}

export function writeNativeRowDescriptor(
  writer: PostcardWriterLike,
  descriptor: readonly NativeRowDescriptorField[],
): void {
  writer.vec((fieldWriter, index) => {
    const field = descriptor[index]!;
    fieldWriter.u64(field.kind === "stored-column" ? 0 : field.kind === "result-field" ? 1 : 2);
    if (field.kind === "stored-column") {
      fieldWriter.u64(field.id);
      fieldWriter.string(field.outputName);
    } else {
      fieldWriter.string(field.name);
    }
    writeValueType(fieldWriter, field.valueType);
  }, descriptor.length);
}

export function readNativeRowDescriptor(reader: PostcardReaderLike): NativeRowDescriptorField[] {
  return reader.readVec((fieldReader) => {
    const kindTag = fieldReader.u64();
    if (kindTag === 0) {
      return {
        kind: "stored-column",
        id: fieldReader.u64(),
        outputName: fieldReader.string(),
        valueType: readValueType(fieldReader),
      };
    }
    if (kindTag === 1) {
      return {
        kind: "result-field",
        name: fieldReader.string(),
        valueType: readValueType(fieldReader),
      };
    }
    if (kindTag === 2) {
      return {
        kind: "hidden-metadata",
        name: fieldReader.string(),
        valueType: readValueType(fieldReader),
      };
    }
    return invalidNativeRowDescriptorFieldKind(kindTag);
  });
}

function invalidNativeRowDescriptorFieldKind(kindTag: number): never {
  throw new Error(`unknown native row descriptor field kind ${kindTag}`);
}

export function readNativeSubscriptionDelta(reader: PostcardReaderLike): NativeSubscriptionDelta {
  const delta = {
    added: reader.readVec(readNativeRowBatch),
    updated: reader.readVec(readNativeRowBatch),
    removed: reader.readVec(readNativeRemovedRow),
    addedOccurrenceKeys: reader.readVec((keyReader) => readResultKey(keyReader)),
    updatedOccurrenceKeys: reader.readVec((keyReader) => readResultKey(keyReader)),
    removedOccurrenceKeys: reader.readVec((keyReader) => readResultKey(keyReader)),
    addedIndices: reader.readVec((indexReader) => indexReader.u64()),
    updatedPreviousIndices: reader.readVec((indexReader) => indexReader.u64()),
    updatedIndices: reader.readVec((indexReader) => indexReader.u64()),
    removedIndices: reader.readVec((indexReader) => indexReader.u64()),
    updatedSplices: reader.readVec((rowReader) =>
      rowReader.readVec((columnReader) => ({
        column: columnReader.string(),
        splices: columnReader.readVec((spliceReader) => ({
          at: spliceReader.u64(),
          delete: spliceReader.u64(),
          insert: spliceReader.bytes(),
          atUtf16: spliceReader.u64(),
          deleteUtf16: spliceReader.u64(),
        })),
      })),
    ),
  };
  const rowCount = (batches: NativeRowBatch[]) =>
    batches.reduce((count, batch) => count + batch.rows.length, 0);
  if (
    delta.addedOccurrenceKeys.length !== rowCount(delta.added) ||
    delta.updatedOccurrenceKeys.length !== rowCount(delta.updated) ||
    delta.removedOccurrenceKeys.length !== delta.removed.length ||
    delta.addedIndices.length !== rowCount(delta.added) ||
    delta.updatedPreviousIndices.length !== rowCount(delta.updated) ||
    delta.updatedIndices.length !== rowCount(delta.updated) ||
    delta.removedIndices.length !== delta.removed.length ||
    delta.updatedSplices.length !== rowCount(delta.updated)
  ) {
    throw new Error("subscription occurrence sidecar length mismatch");
  }
  assertReaderDone(reader, "subscription delta");
  return delta;
}

function readResultKey(reader: PostcardReaderLike): Uint8Array {
  const key = reader.bytes();
  if (key[0] !== 2 || !validTypedResultKey(key.subarray(1))) {
    throw new Error("malformed ResultKey");
  }
  return key;
}

function validTypedResultKey(bytes: Uint8Array): boolean {
  const readU32 = (offset: number) =>
    ((bytes[offset]! << 24) |
      (bytes[offset + 1]! << 16) |
      (bytes[offset + 2]! << 8) |
      bytes[offset + 3]!) >>>
    0;
  if (bytes.length < 25) return false;
  let cursor = 16;
  const joined = readU32(cursor);
  cursor += 4;
  if (joined > 256 || cursor + joined * 16 + 4 > bytes.length) return false;
  cursor += joined * 16;
  const discriminators = readU32(cursor);
  cursor += 4;
  if (discriminators > joined + 1) return false;
  let previousPosition = -1;
  for (let index = 0; index < discriminators; index++) {
    if (cursor + 8 > bytes.length) return false;
    const position = readU32(cursor);
    const length = readU32(cursor + 4);
    cursor += 8;
    if (
      position > joined ||
      position <= previousPosition ||
      length === 0 ||
      length > 4096 ||
      cursor + length > bytes.length ||
      !isValidUtf8(bytes.subarray(cursor, cursor + length))
    ) {
      return false;
    }
    previousPosition = position;
    cursor += length;
  }
  for (let index = 0; index <= joined; index++) {
    const hasTransaction = bytes[cursor++];
    if (hasTransaction === 1) cursor += 24;
    else if (hasTransaction !== 0) return false;
  }
  return cursor === bytes.length;
}

export function readNativeRelationSubscriptionSnapshot(
  reader: PostcardReaderLike,
): NativeRelationSubscriptionSnapshot {
  const rootCount = reader.u64();
  const rows = reader.readVec(readNativeRowBatch);
  assertReaderDone(reader, "relation snapshot");
  return { rootCount, rows };
}

function assertReaderDone(reader: PostcardReaderLike, payload: string): void {
  if (!reader.done()) throw new Error(`${payload} has trailing postcard bytes`);
}

export function readNativeRemovedRow(reader: PostcardReaderLike): NativeRemovedRow {
  return {
    table: reader.string(),
    rowId: reader.bytes(),
  };
}

export function writeDescriptor(writer: PostcardWriterLike, descriptor: DescriptorField[]): void {
  writer.vec((field, index) => {
    field.some((nameWriter) => nameWriter.string(descriptor[index].name ?? ""));
    writeValueType(field, descriptor[index].valueType);
  }, descriptor.length);
}

export function readDescriptor(reader: PostcardReaderLike): DescriptorField[] {
  return reader.readVec((fieldReader) => ({
    name: fieldReader.option((nameReader) => nameReader.string()),
    valueType: readValueType(fieldReader),
  }));
}

export function writeValueType(writer: PostcardWriterLike, valueType: ValueType): void {
  writer.enumUnit(valueType.tag);
  if (valueType.tag === 10) {
    if (!valueType.internal) throw new Error("missing physical type for ValueType::Internal");
    writer.enumUnit(valueType.internal.tag);
    if (valueType.internal.tag === 2) {
      if (valueType.internal.kind == null) throw new Error("missing stored-scalar kind");
      writer.enumUnit(valueType.internal.kind);
    }
    return;
  }
  if (valueType.tag === 12) {
    const enumSchema = valueType.enumSchema;
    const variants = enumSchema?.variants;
    if (!enumSchema || !variants) throw new Error("missing enum schema for ValueType::Enum");
    writer.u64(enumSchema.registryId ?? 0);
    writer.string(enumSchema.name);
    writer.vec((variantWriter, index) => variantWriter.string(variants[index]!), variants.length);
    return;
  }
  if (valueType.tag === 13) {
    const members = valueType.members ?? (valueType.inner ? [valueType.inner] : []);
    writer.vec(
      (memberWriter, index) => writeValueType(memberWriter, members[index]!),
      members.length,
    );
    return;
  }
  if (valueType.tag === 14 || valueType.tag === 15) {
    if (!valueType.inner) throw new Error(`missing inner value type for tag ${valueType.tag}`);
    writeValueType(writer, valueType.inner);
    return;
  }
  if (valueType.tag === 16) {
    if (!valueType.record) throw new Error("missing inline record descriptor for tag 16");
    writeDescriptor(writer, valueType.record);
    return;
  }
  if (valueType.tag === 17) {
    const enumSchema = valueType.enumSchema;
    const cases = enumSchema?.cases;
    if (!enumSchema || !cases) throw new Error("missing cases for ValueType::Enum");
    writer.u64(enumSchema.registryId ?? 0);
    writer.string(enumSchema.name);
    writer.vec((caseWriter, index) => {
      const enumCase = cases[index]!;
      caseWriter.string(enumCase.name);
      writeDescriptor(caseWriter, enumCase.payload);
    }, cases.length);
  }
}

export function readValueType(reader: PostcardReaderLike): ValueType {
  const tag = reader.u64();
  if (tag === 10) {
    const internalTag = reader.u64();
    return {
      tag,
      internal: { tag: internalTag, kind: internalTag === 2 ? reader.u64() : undefined },
    };
  }
  if (tag === 12) {
    return {
      tag,
      enumSchema: {
        registryId: reader.u64(),
        name: reader.string(),
        variants: reader.readVec((variantReader) => variantReader.string()),
      },
    };
  }
  if (tag === 14 || tag === 15) {
    return { tag, inner: readValueType(reader) };
  }
  if (tag === 13) {
    const members = reader.readVec(readValueType);
    return { tag, members, inner: members[0] };
  }
  if (tag === 16) {
    return { tag, record: readDescriptor(reader) };
  }
  if (tag === 17) {
    return {
      tag,
      enumSchema: {
        registryId: reader.u64(),
        name: reader.string(),
        cases: reader.readVec((caseReader) => ({
          name: caseReader.string(),
          payload: readDescriptor(caseReader),
        })),
      },
    };
  }
  return { tag };
}

export function createRecord(descriptor: DescriptorField[], values: Uint8Array[]): Uint8Array {
  const layout = recordLayout(descriptor);
  const staticChunks = layout.fixed.map((field) => values[field.logicalIndex]);
  const variableChunks = layout.variable.map((field) => values[field.logicalIndex]);
  const fixed = concatBytes(staticChunks);
  const offsets = new OffsetWriter();
  let nextOffset = fixed.length + Math.max(0, variableChunks.length - 1) * 4;
  for (const chunk of variableChunks.slice(0, -1)) {
    nextOffset += chunk.length;
    offsets.u32Le(nextOffset);
  }
  return concatBytes([fixed, offsets.finish(), ...variableChunks]);
}

export function fieldIndex(descriptor: DescriptorField[], name: string): number {
  const index = descriptor.findIndex((field) => field.name === name);
  if (index < 0) {
    throw new Error(
      `missing ${name} field in [${descriptor.map((field) => field.name ?? "<anonymous>").join(", ")}]`,
    );
  }
  return index;
}

export function decodeRecordBytes(
  descriptor: DescriptorField[],
  raw: Uint8Array,
  logicalIndex: number,
): Uint8Array {
  const value = decodeRecordValue(descriptor, raw, logicalIndex);
  if (value == null) return new Uint8Array();
  return value;
}

export function decodeNativeRowValues(
  columns: readonly ColumnDescriptor[],
  raw: Uint8Array,
): Value[] {
  const decodeField = createRecordValueDecoder(descriptorFromColumns(columns));
  return columns.map((column, index) => {
    const bytes = decodeField(raw, index);
    if (bytes == null) return { type: "Null" };
    return decodeBytes(column.column_type, bytes);
  });
}

/**
 * Attach `valuesByColumn` to a decoded row as a hidden (non-enumerable)
 * companion of its positional `values`.
 */
export function withValuesByColumn<Row extends { values: Value[] }>(
  row: Row,
  valuesByColumn: Map<string, Value>,
): Row {
  Object.defineProperty(row, "valuesByColumn", {
    value: valuesByColumn,
    enumerable: false,
    configurable: true,
  });
  return row;
}

/**
 * Name the positional values decoded for `columns`. The map shares each Value
 * object with the positional array, as terminal rows already do, instead of
 * decoding the record a second time.
 */
export function namedValues(
  columns: readonly ColumnDescriptor[],
  values: Value[],
): Map<string, Value> {
  const valuesByColumn = new Map<string, Value>();
  for (let i = 0; i < columns.length; i++) {
    const column = columns[i];
    if (!column) continue;
    valuesByColumn.set(column.name, values[i]!);
  }
  return valuesByColumn;
}

const terminalRowKeyColumn: ColumnDescriptor = {
  name: "__jazz_terminal_row_key",
  column_type: { type: "Uuid" },
  nullable: false,
};

/** Decode a terminal record, whose first physical field is its row key. */
export function decodeNativeTerminalRow(
  id: string,
  columns: readonly ColumnDescriptor[],
  raw: Uint8Array,
): WasmRow {
  const terminalColumns = [terminalRowKeyColumn, ...columns];
  const decoded = decodeNativeTerminalRowValues(terminalColumns, raw);
  const embeddedKey = decoded[0];
  if (embeddedKey?.type !== "Uuid" || embeddedKey.value !== id) {
    throw new Error(
      `terminal record key ${embeddedKey?.type === "Uuid" ? embeddedKey.value : "<non-uuid>"} does not match addressed key ${id}`,
    );
  }
  const values = decoded.slice(1);
  return withValuesByColumn({ id, values }, namedValues(columns, values));
}

/**
 * Terminal payloads retain `Record` values for nested relation rows.
 * Ordinary packed transport deliberately represents those rows as byte arrays
 * with an id/length envelope instead. Both outer records have the same layout,
 * but decoding a terminal tree through the ordinary path makes the first UUID
 * of a child look like that envelope's flag and length.
 */
function decodeNativeTerminalRowValues(
  columns: readonly ColumnDescriptor[],
  raw: Uint8Array,
): Value[] {
  const decodeField = createRecordValueDecoder(descriptorFromColumns(columns));
  return columns.map((column, index) => {
    const bytes = decodeField(raw, index);
    if (bytes == null) return { type: "Null" };
    return decodeTerminalBytes(column.column_type, bytes, column.name);
  });
}

function decodeTerminalBytes(type: ColumnType, bytes: Uint8Array, columnName?: string): Value {
  switch (type.type) {
    case "Timestamp":
      return { type: "Timestamp", value: decodeNativeTimestamp(bytes, columnName) };
    case "Array":
      return { type: "Array", value: decodeTerminalArray(type.element, bytes) };
    case "Row": {
      if (bytes.byteLength < 16) throw new Error("terminal nested row is missing its physical key");
      const id = formatUuid(bytes.subarray(0, 16));
      return { type: "Row", value: decodeNativeTerminalRow(id, type.columns, bytes) };
    }
    default:
      return decodeBytes(type, bytes);
  }
}

function decodeTerminalArray(elementType: ColumnType, bytes: Uint8Array): Value[] {
  return decodeArrayElements(elementType, bytes, (element) =>
    decodeTerminalBytes(elementType, element),
  );
}

export function encodeNativeRowValues(
  columns: readonly ColumnDescriptor[],
  values: readonly Value[],
): Uint8Array {
  return createRecord(
    descriptorFromColumns(columns),
    columns.map((column, index) => encodeNativeColumnValue(column, values[index])),
  );
}

export function decodeRecordValue(
  descriptor: DescriptorField[],
  raw: Uint8Array,
  logicalIndex: number,
): Uint8Array | null {
  const layout = recordLayout(descriptor);
  return decodeRecordValueWithLayout(descriptor, layout, raw, logicalIndex);
}

export function createRecordValueDecoder(
  descriptor: DescriptorField[],
): (raw: Uint8Array, logicalIndex: number) => Uint8Array | null {
  const layout = recordLayout(descriptor);
  return (raw, logicalIndex) => decodeRecordValueWithLayout(descriptor, layout, raw, logicalIndex);
}

function decodeRecordValueWithLayout(
  descriptor: DescriptorField[],
  layout: {
    fields: FieldLayout[];
    fixed: Extract<FieldLayout, { kind: "fixed" }>[];
    variable: Extract<FieldLayout, { kind: "variable" }>[];
    fixedSize: number;
  },
  raw: Uint8Array,
  logicalIndex: number,
): Uint8Array | null {
  const target = layout.fields[logicalIndex];
  if (!target) throw new Error("field is not present");
  const valueType = descriptor[logicalIndex].valueType;
  if (target.kind === "fixed") {
    const end = target.offset + target.size;
    if (end > raw.length) throw new Error("unexpected end of record");
    const value = raw.subarray(target.offset, target.offset + target.size);
    return unwrapValue(value, valueType);
  }
  const offsetTableStart = layout.fixedSize;
  const variableStart = layout.fixedSize + Math.max(0, layout.variable.length - 1) * 4;
  const start =
    target.variableIndex === 0
      ? variableStart
      : readU32Le(raw, offsetTableStart + (target.variableIndex - 1) * 4);
  const end =
    target.variableIndex === layout.variable.length - 1
      ? raw.length
      : readU32Le(raw, offsetTableStart + target.variableIndex * 4);
  if (start > end || end > raw.length) {
    const field = descriptor[logicalIndex];
    const claimedWidth = end - start;
    const remaining = Math.max(0, raw.length - start);
    throw new Error(
      `invalid offset for ${field?.name ?? `<field ${logicalIndex}>`}: declared type ${formatValueType(valueType)}, tag ${valueType.tag}, claimed width ${claimedWidth}, remaining buffer ${remaining}, current offset ${start}, end offset ${end}, record length ${raw.length}`,
    );
  }
  const value = raw.subarray(start, end);
  return unwrapValue(value, valueType);
}

function unwrapValue(value: Uint8Array, valueType: ValueType): Uint8Array | null {
  if (valueType.tag !== 15) return value;
  const unwrapped = unwrapNullable(value);
  if (unwrapped == null) return null;
  return valueType.inner ? unwrapValue(unwrapped, valueType.inner) : unwrapped;
}

function formatValueType(valueType: ValueType): string {
  if (valueType.tag === 14 || valueType.tag === 15) {
    return `${valueType.tag === 14 ? "Array" : "Nullable"}<${valueType.inner ? formatValueType(valueType.inner) : "?"}>`;
  }
  return valueTypeName(valueType.tag);
}

function valueTypeName(tag: number): string {
  switch (tag) {
    case 0:
      return "U8";
    case 1:
      return "U16";
    case 2:
      return "U32";
    case 3:
      return "U64";
    case 4:
      return "I32";
    case 5:
      return "I64";
    case 6:
      return "F64";
    case 7:
      return "Bool";
    case 8:
      return "String";
    case 9:
      return "Bytes";
    case 10:
      return "Internal";
    case 11:
      return "Uuid";
    case 12:
      return "EnumTag";
    case 13:
      return "Tuple";
    case 14:
      return "Array";
    case 15:
      return "Nullable";
    case 16:
      return "Record";
    case 17:
      return "Enum";
    default:
      return `unknown(${tag})`;
  }
}

function unwrapNullable(value: Uint8Array): Uint8Array | null {
  if (value[0] === 0) return null;
  if (value[0] !== 1) return value;
  return value.subarray(1);
}

function descriptorFromColumns(columns: readonly ColumnDescriptor[]): DescriptorField[] {
  return columns.map((column) => ({
    name: column.name,
    valueType: storageColumnValueType(column),
  }));
}

/**
 * Encode a physical storage value for a declared column.
 *
 * This is the single authority for the value bytes shared by packed rows and
 * mutation-cell records. Callers retain responsibility for their distinct
 * omission/default policies, but a present value must always use this path so
 * nullable and sparse carrier layers remain part of the descriptor contract.
 */
export function encodeNativeColumnValue(
  column: ColumnDescriptor,
  value: Value | undefined,
): Uint8Array {
  const logicalType = storageColumnTypeToValueType(column.column_type);
  const nullableType: ValueType = column.nullable ? { tag: 15, inner: logicalType } : logicalType;

  if (!value) {
    if (column.sparse) return encodeNativeNullValue({ tag: 15, inner: nullableType });
    if (!column.nullable) {
      throw new Error(`missing non-nullable value for ${column.name}`);
    }
    return encodeNativeNullValue(nullableType);
  }
  if (value.type === "Null") {
    if (!column.nullable) {
      throw new Error(`missing non-nullable value for ${column.name}`);
    }
    const encodedNull = encodeNativeNullValue(nullableType);
    return column.sparse ? encodeNativePresentValue(encodedNull) : encodedNull;
  }
  let encoded = encodeNativeNonNullValue(column.column_type, value);
  if (column.nullable) encoded = encodeNativePresentValue(encoded);
  return column.sparse ? encodeNativePresentValue(encoded) : encoded;
}

function encodeNativePresentValue(encoded: Uint8Array): Uint8Array {
  const output = new Uint8Array(1 + encoded.length);
  output[0] = 1;
  output.set(encoded, 1);
  return output;
}

export function encodeNativeNullValue(valueType: ValueType): Uint8Array {
  const width = nativeFixedValueSize(valueType);
  return width == null ? Uint8Array.of(0) : new Uint8Array(width);
}

function encodeNativeNonNullValue(type: ColumnType, value: Value): Uint8Array {
  switch (type.type) {
    case "Boolean":
      if (value.type !== "Boolean") throw new Error("expected Boolean value");
      return Uint8Array.of(value.value ? 1 : 0);
    case "Integer": {
      const integer = expectSignedI32(value);
      const bytes = new Uint8Array(4);
      bytes[0] = integer & 0xff;
      bytes[1] = (integer >>> 8) & 0xff;
      bytes[2] = (integer >>> 16) & 0xff;
      bytes[3] = (integer >>> 24) & 0xff;
      return bytes;
    }
    case "Timestamp": {
      if (value.type !== "Timestamp" || !Number.isSafeInteger(value.value)) {
        throw new Error(`expected ${type.type} value`);
      }
      // Stored as u64 Unix milliseconds, as Rust's `Value::Timestamp`: a
      // pre-1970 date would wrap around to a far-future one (#5928).
      if (value.value < 0) {
        throw new Error(
          `Timestamp value must be a non-negative safe integer (dates before 1970 are not supported), got ${value.value}`,
        );
      }
      const lo = value.value >>> 0;
      const hi = Math.floor(value.value / 0x100000000) >>> 0;
      const bytes = new Uint8Array(8);
      bytes[0] = lo & 0xff;
      bytes[1] = (lo >>> 8) & 0xff;
      bytes[2] = (lo >>> 16) & 0xff;
      bytes[3] = (lo >>> 24) & 0xff;
      bytes[4] = hi & 0xff;
      bytes[5] = (hi >>> 8) & 0xff;
      bytes[6] = (hi >>> 16) & 0xff;
      bytes[7] = (hi >>> 24) & 0xff;
      return bytes;
    }
    case "BigInt": {
      const integer = expectSignedI64(value);
      scratch8View.setBigInt64(0, integer, true);
      return scratch8.slice();
    }
    case "Double": {
      if (value.type !== "Double") throw new Error("expected Double value");
      scratch8View.setFloat64(0, value.value, true);
      return scratch8.slice();
    }
    case "Text":
    case "Json":
    case "Enum": {
      if (value.type !== "Text") throw new Error(`expected ${type.type} value`);
      const encoded = textEncoder.encode(value.value);
      const bytes = new Uint8Array(1 + encoded.length);
      bytes[0] = 0;
      bytes.set(encoded, 1);
      return bytes;
    }
    case "Uuid":
      if (value.type !== "Uuid") throw new Error("expected Uuid value");
      return parseUuid(value.value);
    case "Bytea": {
      if (value.type !== "Bytea") throw new Error("expected Bytea value");
      const bytes = new Uint8Array(1 + value.value.length);
      bytes[0] = 0;
      bytes.set(value.value, 1);
      return bytes;
    }
    case "Array":
      if (value.type !== "Array") throw new Error("expected Array value");
      return encodeNativeArrayValue(type.element, value.value);
    case "Row":
      if (value.type !== "Row") throw new Error("expected Row value");
      return encodeNativeRowValue(type.columns, value.value);
  }
}

function encodeNativeRowValue(
  columns: readonly ColumnDescriptor[],
  value: { id?: string; values: Value[]; valuesByColumn?: Map<string, Value> },
): Uint8Array {
  const values = value.valuesByColumn
    ? columns.map(
        (column) =>
          value.valuesByColumn?.get(column.name) ??
          (column.column_type.type === "Array"
            ? ({ type: "Array", value: [] } satisfies Value)
            : ({ type: "Null" } satisfies Value)),
      )
    : value.values;
  const encodedValues = encodeNativeRowValues(columns, values);
  const idBytes = value.id ? parseUuid(value.id) : new Uint8Array();
  return concatBytes([
    Uint8Array.of(value.id ? 1 : 0),
    idBytes,
    encodeU32Le(encodedValues.byteLength),
    encodedValues,
  ]);
}

function encodeNativeArrayValue(elementType: ColumnType, values: readonly Value[]): Uint8Array {
  const encoded = values.map((value) => encodeNativeNonNullValue(elementType, value));
  const elementWidth = nativeFixedValueSize(storageColumnTypeToValueType(elementType));
  if (elementWidth != null) return concatBytes(encoded);

  const offsets = new Uint8Array(Math.max(0, values.length - 1) * 4);
  const view = new DataView(offsets.buffer);
  let nextOffset = 4 + offsets.byteLength;
  encoded.slice(0, -1).forEach((chunk, index) => {
    nextOffset += chunk.length;
    view.setUint32(index * 4, nextOffset, true);
  });
  return concatBytes([encodeU32Le(values.length), offsets, ...encoded]);
}

export function encodeU32Le(value: number): Uint8Array {
  const bytes = new Uint8Array(4);
  bytes[0] = value & 0xff;
  bytes[1] = (value >>> 8) & 0xff;
  bytes[2] = (value >>> 16) & 0xff;
  bytes[3] = (value >>> 24) & 0xff;
  return bytes;
}

function parseUuid(value: string): Uint8Array {
  const bytes = parseUuidBytes(value);
  if (!bytes) throw new Error(`invalid UUID value ${value}`);
  return bytes;
}

export function storageColumnValueType(column: ColumnDescriptor): ValueType {
  let valueType = storageColumnTypeToValueType(column.column_type);
  if (column.nullable) valueType = { tag: 15, inner: valueType };
  return column.sparse ? { tag: 15, inner: valueType } : valueType;
}

/** Strip physical sparse-carrier metadata for public packed row transport. */
export function logicalStorageColumns(
  columns: readonly ColumnDescriptor[],
): readonly ColumnDescriptor[] {
  return columns.map((column) => ({
    ...column,
    sparse: undefined,
    column_type:
      column.column_type.type === "Row"
        ? {
            ...column.column_type,
            columns: [...logicalStorageColumns(column.column_type.columns)],
          }
        : column.column_type.type === "Array" && column.column_type.element.type === "Row"
          ? {
              ...column.column_type,
              element: {
                ...column.column_type.element,
                columns: [...logicalStorageColumns(column.column_type.element.columns)],
              },
            }
          : column.column_type,
  }));
}

export function storageColumnTypeToValueType(type: ColumnType): ValueType {
  switch (type.type) {
    case "Boolean":
      return { tag: 7 };
    case "Integer":
      return { tag: 4 };
    case "BigInt":
      return { tag: 5 };
    case "Timestamp":
      return { tag: 3 };
    case "Double":
      return { tag: 6 };
    case "Text":
    case "Json":
    case "Enum":
      return { tag: 8 };
    case "Bytea":
      return { tag: 9 };
    case "Uuid":
      return { tag: 11 };
    case "Array":
      return { tag: 14, inner: storageColumnTypeToValueType(type.element) };
    case "Row":
      return { tag: 9 };
  }
}

function decodeBytes(type: ColumnType, bytes: Uint8Array): Value {
  switch (type.type) {
    case "Boolean":
      return { type: "Boolean", value: bytes[0] !== 0 };
    case "Integer":
      return { type: "Integer", value: readI32Le(bytes) };
    case "BigInt":
      return { type: "BigInt", value: readI64LeBigInt(bytes) };
    case "Double":
      return { type: "Double", value: readF64Le(bytes) };
    case "Timestamp":
      return { type: "Timestamp", value: readU64LeAsNumber(bytes) };
    case "Text":
    case "Json":
    case "Enum":
      return { type: "Text", value: textDecoder.decode(decodeInlineScalar(bytes)) };
    case "Uuid":
      return { type: "Uuid", value: formatUuid(bytes) };
    case "Bytea":
      return { type: "Bytea", value: decodeInlineScalar(bytes).slice() };
    case "Array":
      return { type: "Array", value: decodeArray(type.element, bytes) };
    case "Row":
      return { type: "Row", value: decodeRowValue(type.columns, bytes) };
  }
}

function decodeInlineScalar(bytes: Uint8Array): Uint8Array {
  if (bytes[0] !== 0) {
    throw new Error("indirect scalar crossed a logical binding boundary");
  }
  return bytes.subarray(1);
}

function decodeRowValue(
  columns: readonly ColumnDescriptor[],
  bytes: Uint8Array,
): { id?: string; values: Value[]; valuesByColumn?: Map<string, Value> } {
  if (bytes.byteLength < 5) throw new Error("invalid nested row value");
  const hasId = bytes[0] === 1;
  let offset = 1;
  let id: string | undefined;
  if (hasId) {
    id = formatUuid(bytes.subarray(offset, offset + 16));
    offset += 16;
  }
  if (offset + 4 > bytes.byteLength) throw new RangeError("invalid nested row length offset");
  const len = readU32Le(bytes, offset);
  offset += 4;
  const raw = bytes.subarray(offset, offset + len);
  if (raw.byteLength !== len) throw new Error("invalid nested row value length");
  const values = decodeNativeRowValues(columns, raw);
  return withValuesByColumn({ id, values }, namedValues(columns, values));
}

function decodeArray(elementType: ColumnType, bytes: Uint8Array): Value[] {
  return decodeArrayElements(elementType, bytes, (element) => decodeBytes(elementType, element));
}

function decodeArrayElements<T>(
  elementType: ColumnType,
  bytes: Uint8Array,
  decodeElement: (bytes: Uint8Array) => T,
): T[] {
  const elementWidth = nativeFixedValueSize(storageColumnTypeToValueType(elementType));
  if (elementWidth != null) {
    if (elementWidth === 0) return [];
    if (bytes.length % elementWidth !== 0) {
      throw new Error(`invalid fixed-width array byte length ${bytes.length}`);
    }
    const values: T[] = [];
    for (let offset = 0; offset < bytes.length; offset += elementWidth) {
      values.push(decodeElement(bytes.subarray(offset, offset + elementWidth)));
    }
    return values;
  }

  if (bytes.length < 4) {
    throw new Error("invalid variable-width array byte length");
  }

  const length = readU32Le(bytes, 0);
  const offsetTableEnd = 4 + Math.max(0, length - 1) * 4;
  if (offsetTableEnd > bytes.length) {
    throw new Error("invalid variable-width array offset table");
  }

  const values: T[] = [];
  for (let index = 0; index < length; index += 1) {
    const start = index === 0 ? offsetTableEnd : readU32Le(bytes, 4 + (index - 1) * 4);
    const end = index === length - 1 ? bytes.length : readU32Le(bytes, 4 + index * 4);
    if (start > end || end > bytes.length) {
      throw new Error("invalid variable-width array element offset");
    }
    values.push(decodeElement(bytes.subarray(start, end)));
  }
  return values;
}

export function decodeNativeTimestamp(bytes: Uint8Array, _columnName?: string): number {
  // All public timestamps use Unix milliseconds. Packed HLCs stay in internal
  // version and transaction-ordering state and never cross this boundary.
  return readU64LeAsNumber(bytes);
}

function formatUuid(bytes: Uint8Array): string {
  if (bytes.length >= 16) return formatUuidAt(bytes, 0);
  // Truncated input keeps the text the per-byte formatter produced.
  const hex = bytesToHex(bytes);
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(
    16,
    20,
  )}-${hex.slice(20)}`;
}

export function nativeFixedValueSize(valueType: ValueType): number | undefined {
  switch (valueType.tag) {
    case 0:
    case 7:
    case 12:
      return 1;
    case 1:
      return 2;
    case 2:
    case 4:
      return 4;
    case 3:
    case 5:
    case 6:
      return 8;
    case 11:
      return 16;
    case 13: {
      const members = valueType.members ?? (valueType.inner ? [valueType.inner] : []);
      return members.reduce<number | undefined>((total, member) => {
        if (total == null) return undefined;
        const memberSize = nativeFixedValueSize(member);
        return memberSize == null ? undefined : total + memberSize;
      }, 0);
    }
    case 10:
    case 14:
      return undefined;
    case 15: {
      const innerSize = valueType.inner ? nativeFixedValueSize(valueType.inner) : undefined;
      return innerSize == null ? undefined : innerSize + 1;
    }
    default:
      return undefined;
  }
}

type FieldLayout =
  | {
      kind: "fixed";
      logicalIndex: number;
      offset: number;
      size: number;
    }
  | {
      kind: "variable";
      logicalIndex: number;
      variableIndex: number;
    };

function recordLayout(descriptor: DescriptorField[]): {
  fields: FieldLayout[];
  fixed: Extract<FieldLayout, { kind: "fixed" }>[];
  variable: Extract<FieldLayout, { kind: "variable" }>[];
  fixedSize: number;
} {
  const fields: FieldLayout[] = [];
  fields.length = descriptor.length;
  const fixed: Extract<FieldLayout, { kind: "fixed" }>[] = [];
  const variable: Extract<FieldLayout, { kind: "variable" }>[] = [];
  let fixedOffset = 0;

  for (let logicalIndex = 0; logicalIndex < descriptor.length; logicalIndex += 1) {
    const size = nativeFixedValueSize(descriptor[logicalIndex].valueType);
    if (size == null) continue;
    const layout = { kind: "fixed" as const, logicalIndex, offset: fixedOffset, size };
    fields[logicalIndex] = layout;
    fixed.push(layout);
    fixedOffset += size;
  }

  for (let logicalIndex = 0; logicalIndex < descriptor.length; logicalIndex += 1) {
    if (nativeFixedValueSize(descriptor[logicalIndex].valueType) != null) continue;
    const layout = {
      kind: "variable" as const,
      logicalIndex,
      variableIndex: variable.length,
    };
    fields[logicalIndex] = layout;
    variable.push(layout);
  }

  return { fields, fixed, variable, fixedSize: fixedOffset };
}

function readU32Le(bytes: Uint8Array, offset: number): number {
  return (
    (bytes[offset]! |
      (bytes[offset + 1]! << 8) |
      (bytes[offset + 2]! << 16) |
      (bytes[offset + 3]! << 24)) >>>
    0
  );
}

function expectSignedI32(value: Value): number {
  if (
    value.type !== "Integer" ||
    !Number.isSafeInteger(value.value) ||
    value.value < -0x80000000 ||
    value.value > 0x7fffffff
  ) {
    throw new Error("Integer value must be a signed 32-bit integer");
  }
  return value.value;
}

function expectSignedI64(value: Value): bigint {
  if (value.type !== "BigInt") throw new Error("expected BigInt value");
  return exactSignedI64(value.value, "BigInt value");
}

class OffsetWriter {
  readonly #bytes: number[] = [];

  u32Le(value: number): void {
    if (!Number.isInteger(value) || value < 0 || value > 0xffff_ffff) {
      throw new Error(`offset must be an unsigned 32-bit integer, got ${value}`);
    }
    this.#bytes.push(
      value & 0xff,
      (value >>> 8) & 0xff,
      (value >>> 16) & 0xff,
      (value >>> 24) & 0xff,
    );
  }

  finish(): Uint8Array {
    return new Uint8Array(this.#bytes);
  }
}
