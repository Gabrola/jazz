/**
 * Direct in-process backend runtime for an embedded `JazzCore` (`sqlite()` /
 * `memory()`).
 *
 * Executes every read, write, subscription, transaction, streaming upload,
 * snapshot capture, permission advice, and `explainReadClauses` directly on
 * the embedded core's authoritative `Owner.db` via {@link JazzCoreBackendBridge}
 * — eliminating the duplicate in-memory replica `NapiDb` and synthetic
 * in-process WebSocket loop while preserving every sync, permission,
 * transaction, keyless E2EE, and chunk-deferral invariant.
 */
import type {
  JazzCoreBackendAuth,
  JazzCoreBackendBridge,
  JazzCoreBackendResult,
  JazzCoreBackendSubEvent,
} from "jazz-napi";
import type {
  InsertValues,
  RuntimeSubscriptionDelta,
  Value,
  WasmSchema,
} from "../drivers/types.js";
import { plainSchema, type PlainEntries } from "../encryption/plain-schema.js";
import type { UnreadableRow } from "../encryption/unreadable.js";
import { authorBytesForSession, parseCanonicalAuthorSubject } from "../runtime/author-id.js";
import type {
  ExplainedRows,
  InsertResult,
  MutationErrorEvent,
  MutationResult,
  OpenTransactionId,
  PermissionAdvice,
  Row,
  Runtime,
  RuntimeWriteWaitOptions,
  StreamingInsertResult,
  StreamingMutationKind,
  StreamingValueSource,
  TransactionKind,
  TxId,
} from "../runtime/client.js";
import {
  isTrustedReservedSession,
  LOCAL_FIRST_JWT_ISSUER,
  SYSTEM_SESSION_ISSUER,
  trustedReservedSessionToken,
} from "../runtime/client-session.js";
import type { Session } from "../runtime/context.js";
import { formatUuid } from "../runtime/hex.js";
import {
  PostcardReader,
  readNativeSubscriptionDelta,
} from "../runtime/native-runtime/native-codec.js";
import { unreadableTargetError } from "../runtime/native-runtime/native-error-code.js";
import {
  addNestedOuterColumnsInPlace,
  assertNoUnsupportedPermissionIntrospectionFromParsed,
  assertSupportedReadOptions,
  branchViewFromWriteContext,
  decodeSubscriptionDelta,
  effectiveUpdatedAtMs,
  encodeCellsForPatch,
  encodeCellsForRow,
  encodeCellsForStreamingPatch,
  encodeCellsForStreamingRow,
  encodeParsedQuery,
  openTransactionIdFromOptions,
  parseRuntimeQuery,
  parseUuid,
  queryHasArraySubqueriesFromParsed,
  queryIncludesDeletedFromParsed,
  readOptions,
  readRelationSnapshot,
  readRowBatches,
  readSession,
  rejectAttributedBranchWrite,
  rowsFromBatches,
  rowsFromRelationSnapshot,
  sessionFromWriteContext,
  subscriptionOutputColumnsFromParsed,
  txIdFromContext,
  type EncodedBranchView,
  type ParsedRuntimeQuery,
  type RuntimeSession,
  type SubscriptionOutputColumns,
} from "../runtime/native-runtime/native-runtime-adapter.js";
import { RuntimeClosedError } from "../runtime/runtime-closed-error.js";
import { runtimeRandomBytes } from "../runtime/runtime-entropy.js";
import { parseSnapshotRef, type SnapshotRef } from "../runtime/snapshot-ref.js";
import { streamingChunks } from "../runtime/streaming-source.js";
import {
  CONNECTED,
  offlineLink,
  type LinkFailure,
  type LinkStatus,
  type UploadStatus,
} from "../runtime/sync-status.js";
import { SYSTEM_AUTHOR_ID } from "../runtime/system-identity.js";
import { writeRow } from "../runtime/write-row.js";

const RETAINED_WRITES = 4_096;
const utf8Decoder = new TextDecoder();
const utf8Encoder = new TextEncoder();

export class EmbeddedBackendError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly reason?: string,
  ) {
    super(message);
    this.name = "EmbeddedBackendError";
  }
}

interface PendingWrite {
  observed: boolean;
  answered: boolean;
  committed: boolean;
  madeAt: number;
  writerKey: string;
  done: Promise<void>;
}

interface LiveSubscription {
  queryBytes: Uint8Array;
  optionsJson: string;
  auth: JazzCoreBackendAuth;
  outputColumns: SubscriptionOutputColumns;
  callback?: (result: RuntimeSubscriptionDelta | Error) => void;
  active: boolean;
}

interface OpenTransactionState {
  kind: TransactionKind;
  auth: JazzCoreBackendAuth;
  writerKey: string;
  requests: Promise<void>[];
  staged: boolean;
  refused?: Error;
}

interface WriteContextInfo {
  auth: JazzCoreBackendAuth;
  writerKey: string;
  transaction?: OpenTransactionId;
  branchView?: EncodedBranchView;
  updatedAtMs?: number;
  addCreatorAsMember?: boolean;
}

function encodeJsonWithBytes(value: unknown): string {
  return JSON.stringify(value, (_key, inner: unknown) =>
    inner instanceof Uint8Array ? Array.from(inner) : inner,
  );
}

let lastUuidv7Ms = -1;
let lastUuidv7Seq = 0;

/**
 * RFC 9562 §6.2 monotonic UUIDv7 (Method 1: 12-bit `rand_a` counter).
 *
 * Matches Rust's `uuid::Uuid::now_v7()` so rapid same-millisecond inserts
 * (including multiple inserts in a single transaction) receive strictly
 * increasing UUIDs and preserve insertion order under Jazz's default
 * `ORDER BY id ASC`.
 *
 * @internal
 */
export function generateMonotonicUuidv7(now: number = Date.now()): Uint8Array {
  const bytes = runtimeRandomBytes(16);
  if (now > lastUuidv7Ms) {
    lastUuidv7Ms = now;
    // Seed from the lower 11 random bits so at least 2,048 IDs fit in the same
    // millisecond before carrying into `lastUuidv7Ms + 1`.
    lastUuidv7Seq = ((bytes[6]! & 0x07) << 8) | bytes[7]!;
  } else {
    lastUuidv7Seq += 1;
    if (lastUuidv7Seq > 0x0fff) {
      lastUuidv7Ms += 1;
      lastUuidv7Seq = 0;
    }
  }
  const ts = lastUuidv7Ms;
  bytes[0] = Math.floor(ts / 2 ** 40) & 0xff;
  bytes[1] = Math.floor(ts / 2 ** 32) & 0xff;
  bytes[2] = Math.floor(ts / 2 ** 24) & 0xff;
  bytes[3] = Math.floor(ts / 2 ** 16) & 0xff;
  bytes[4] = Math.floor(ts / 2 ** 8) & 0xff;
  bytes[5] = ts & 0xff;
  bytes[6] = 0x70 | ((lastUuidv7Seq >>> 8) & 0x0f);
  bytes[7] = lastUuidv7Seq & 0xff;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  return bytes;
}

function uuidv7(): Uint8Array {
  return generateMonotonicUuidv7();
}

function checkReply(
  reply: JazzCoreBackendResult,
  missingUpdateTable?: string,
): JazzCoreBackendResult {
  if (reply.errorCode !== undefined) {
    const message = reply.errorMessage ?? reply.errorCode;
    if (
      missingUpdateTable !== undefined &&
      reply.errorCode === "write_rejected" &&
      message.startsWith("UPDATE target ") &&
      message.includes(" does not exist in ")
    ) {
      throw unreadableTargetError("Update", missingUpdateTable);
    }
    throw new EmbeddedBackendError(reply.errorCode, message, reply.errorReason);
  }
  return reply;
}

function publicRejectionCode(failure: Error): string {
  if (failure instanceof EmbeddedBackendError) {
    if (failure.code === "transaction_conflict") return "transaction_conflict";
    if (failure.reason === "authorization_denied") return "permission_denied";
    if (failure.reason === "serialization_conflict") return "serialization_conflict";
    if (failure.reason === "client_clock_too_far_ahead") return "client_clock_too_far_ahead";
    return failure.code;
  }
  const code = (failure as { code?: unknown }).code;
  return typeof code === "string" ? code : "unknown";
}

function structuredWaitRejection(
  transactionId: TxId,
  failure: Error,
  code: string,
): { kind: "rejected"; transactionId: TxId; code: string; reason: string; message: string } | null {
  const isRejection =
    code === "permission_denied" ||
    code === "serialization_conflict" ||
    code === "transaction_conflict" ||
    code === "client_clock_too_far_ahead" ||
    (failure instanceof EmbeddedBackendError && failure.code === "write_rejected");
  if (!isRejection) return null;
  const rejection = {
    kind: "rejected" as const,
    transactionId,
    code,
    reason: failure.message,
    message: failure.message,
  };
  Object.defineProperty(rejection, "message", { enumerable: false });
  return rejection;
}

function authWriterKey(auth: JazzCoreBackendAuth): string {
  if (auth.kind === "system" || !auth.author) return "system";
  return `${auth.kind}:${utf8Decoder.decode(auth.author)}`;
}

function readAuthFromSession(session: RuntimeSession | null): JazzCoreBackendAuth {
  if (!session || session.backendAuthority) return { kind: "system" };
  return { kind: "session", author: session.identity, claims: session.claims };
}

function parseWriteAuth(
  writeContext: string | null | undefined,
  branchView?: EncodedBranchView,
): { auth: JazzCoreBackendAuth; writerKey: string } {
  if (!writeContext) return { auth: { kind: "system" }, writerKey: "system" };
  let attributionRaw: unknown;
  try {
    attributionRaw = (JSON.parse(writeContext) as { attribution?: unknown }).attribution;
  } catch {
    attributionRaw = undefined;
  }
  if (attributionRaw !== undefined) {
    if (typeof attributionRaw !== "string" || !parseCanonicalAuthorSubject(attributionRaw)) {
      throw new Error("backend attribution must be a canonical author subject string");
    }
    const session = sessionFromWriteContext(writeContext);
    if (!session) throw new Error("backend attribution requires a valid author");
    rejectAttributedBranchWrite(session.identity, branchView);
    const auth: JazzCoreBackendAuth = { kind: "attribution", author: session.identity };
    return { auth, writerKey: authWriterKey(auth) };
  }
  const session = sessionFromWriteContext(writeContext);
  if (!session || session.backendAuthority) {
    return { auth: { kind: "system" }, writerKey: "system" };
  }
  const auth: JazzCoreBackendAuth = {
    kind: "session",
    author: session.identity,
    claims: session.claims,
  };
  return { auth, writerKey: authWriterKey(auth) };
}

function addCreatorAsMemberOption(writeContext?: string | null): boolean | undefined {
  if (!writeContext) return undefined;
  try {
    const value = (JSON.parse(writeContext) as { addCreatorAsMember?: unknown }).addCreatorAsMember;
    return typeof value === "boolean" ? value : undefined;
  } catch {
    return undefined;
  }
}

export class EmbeddedBackendRuntime implements Runtime {
  private readonly writes = new Map<TxId, PendingWrite>();
  private readonly pendingWrites = new Set<PendingWrite>();
  private readonly pendingReplies = new Map<number, (reply: JazzCoreBackendResult) => void>();
  private readonly liveQueries = new Map<number, LiveSubscription>();
  private readonly transactions = new Map<OpenTransactionId, OpenTransactionState>();
  private readonly streamsInFlight = new Set<Promise<void>>();
  private readonly committing = new Set<Promise<void>>();
  private readonly syncStatusListeners = new Set<() => void>();
  private mutationErrorCallback?: (event: MutationErrorEvent) => void;
  private nextReqId = 1;
  private nextWriteId = 1;
  private nextHandle = 1;
  private nextStreamId = 1;
  private unanswered = 0;
  private rejectedCount = 0;
  private prunedCommitted = false;
  private lastRejection: { code: string; message: string; at: number } | null = null;
  private closed = false;
  private closePromise?: Promise<void>;

  private readonly schema: WasmSchema;

  constructor(
    private readonly bridge: JazzCoreBackendBridge,
    schema: WasmSchema,
    private readonly plainEntries?: PlainEntries,
  ) {
    this.schema = plainSchema(schema, plainEntries, {
      keyless: plainEntries !== undefined && Object.keys(plainEntries).length > 0,
    });
  }

  private assertNoKeylessWrite(
    table: string,
    values: Record<string, unknown>,
    extraColumns?: readonly string[],
  ): void {
    const columns = this.plainEntries?.[table]?.columns;
    if (!columns) return;
    if (extraColumns) {
      for (const column of extraColumns) {
        if (Object.prototype.hasOwnProperty.call(columns, column)) {
          throw new EmbeddedBackendError(
            "write_rejected",
            `the backend holds no encryption keys; encrypted columns are written by clients (\`${table}.${column}\`)`,
          );
        }
      }
    }
    for (const key of Object.keys(values).sort()) {
      if (Object.prototype.hasOwnProperty.call(columns, key)) {
        throw new EmbeddedBackendError(
          "write_rejected",
          `the backend holds no encryption keys; encrypted columns are written by clients (\`${table}.${key}\`)`,
        );
      }
    }
  }

  /** Route one direct reply delivered from the store thread over the persistent TSFN. */
  handleReply(reply: JazzCoreBackendResult): void {
    const reqId = reply.reqId;
    if (reqId === undefined) return;
    const resolve = this.pendingReplies.get(reqId);
    if (!resolve) return;
    this.pendingReplies.delete(reqId);
    resolve(reply);
  }

  private callBridge(dispatch: (reqId: number) => void): Promise<JazzCoreBackendResult> {
    const reqId = this.nextReqId++;
    return new Promise<JazzCoreBackendResult>((resolve, reject) => {
      this.pendingReplies.set(reqId, resolve);
      try {
        dispatch(reqId);
      } catch (error) {
        this.pendingReplies.delete(reqId);
        reject(error);
      }
    });
  }

  /** Route one multiplexed subscription event delivered by the native bridge. */
  handleSubscriptionEvent(event: JazzCoreBackendSubEvent): void {
    const handle = event.subscription;
    const live = this.liveQueries.get(handle);
    if (!live?.callback) return;
    if (event.kind === "delta" && event.delta) {
      const reset = event.reset === true;
      const coalesced = event.coalesced === true;
      const delta = decodeSubscriptionDelta(
        readNativeSubscriptionDelta(new PostcardReader(event.delta)),
        this.schema,
        reset,
        live.outputColumns,
        coalesced,
      );
      if (typeof event.unreadable === "string") {
        try {
          delta.unreadable = JSON.parse(event.unreadable) as UnreadableRow[];
        } catch {
          // Ignore malformed unreadable sidecars.
        }
      }
      live.callback(delta);
      return;
    }
    const callback = live.callback;
    this.liveQueries.delete(handle);
    live.callback = undefined;
    live.active = false;
    callback(
      event.kind === "rejected"
        ? new EmbeddedBackendError(event.code ?? "Rejected", event.detail ?? "subscription failed")
        : new EmbeddedBackendError("Closed", "the Jazz core ended this live query"),
    );
  }

  /** Admit a verified device-account proof for `forReqUser` / `withAttribution`. */
  admitLocalFirstSession(session: Session, token: string, appId: string): void {
    if (
      session.issuer !== LOCAL_FIRST_JWT_ISSUER ||
      !session.account_id ||
      !isTrustedReservedSession(session, trustedReservedSessionToken(session))
    ) {
      throw new Error("Device account native admission requires a verified account session");
    }
    this.bridge.admitLocalFirstSession(
      token,
      appId,
      utf8Decoder.decode(authorBytesForSession(session)),
    );
  }

  /** Resolve `table`'s immutable catalogue UUID on the core (powers `db.encryption.members`). */
  tableIdentity(table: string): string {
    this.assertOpen("Table identity");
    return this.bridge.tableIdentity(table);
  }

  flush(): void {
    // Every op is already synchronously enqueued on the store thread; nothing is buffered in JS.
  }

  connect(_url: string, _authJson: string): void {
    // Direct in-process bridge: already connected to the authority core.
  }

  updateAuth(_authJson: string): void {
    // Direct in-process bridge carries auth per operation.
  }

  onAuthFailure(_callback: (reason: string) => void): void {
    // Direct in-process bridge carries auth per operation.
  }

  async disconnect(): Promise<void> {
    // Direct in-process bridge has no external transport to disconnect.
  }

  upstreamLinkStatus(): LinkStatus {
    return this.closed ? offlineLink("stopped") : CONNECTED;
  }

  uploadStatus(): UploadStatus {
    let oldestPendingAt: number | null = null;
    for (const write of this.pendingWrites) {
      if (write.answered) continue;
      if (oldestPendingAt === null || write.madeAt < oldestPendingAt) {
        oldestPendingAt = write.madeAt;
      }
    }
    return {
      pending: this.unanswered,
      oldestPendingAt,
      rejected: this.rejectedCount,
      lastRejection: this.lastRejection,
      pendingRevision: 0,
    };
  }

  lastLinkFailure(): LinkFailure | null {
    return null;
  }

  onSyncStatusChange(listener: () => void, signal: AbortSignal): void {
    if (signal.aborted) return;
    this.syncStatusListeners.add(listener);
    signal.addEventListener("abort", () => this.syncStatusListeners.delete(listener), {
      once: true,
    });
  }

  private notifySyncStatus(): void {
    for (const listener of [...this.syncStatusListeners]) listener();
  }

  onMutationError(callback: (event: MutationErrorEvent) => void): void {
    this.mutationErrorCallback = callback;
  }

  // ---- reads ------------------------------------------------------------

  async query(
    queryJson: string,
    sessionJson?: string | null,
    tier?: string | null,
    optionsJson?: string | null,
  ): Promise<unknown> {
    this.assertOpen("Query");
    assertSupportedReadOptions(tier, optionsJson);
    const parsed = parseRuntimeQuery(queryJson);
    return this.queryFromParsed(parsed, queryJson, sessionJson, tier, optionsJson);
  }

  async queryParsed(
    parsed: ParsedRuntimeQuery,
    sessionJson?: string | null,
    tier?: string | null,
    optionsJson?: string | null,
  ): Promise<unknown> {
    this.assertOpen("Query");
    assertSupportedReadOptions(tier, optionsJson);
    const rawQueryJson = parsed.relation_ir != null ? JSON.stringify(parsed) : "";
    return this.queryFromParsed(parsed, rawQueryJson, sessionJson, tier, optionsJson);
  }

  private async queryFromParsed(
    parsed: ParsedRuntimeQuery,
    rawQueryJson: string,
    sessionJson?: string | null,
    tier?: string | null,
    optionsJson?: string | null,
  ): Promise<unknown> {
    assertNoUnsupportedPermissionIntrospectionFromParsed(parsed);
    addNestedOuterColumnsInPlace(parsed);
    const queryBytes = encodeParsedQuery(parsed, this.schema, rawQueryJson);
    const transaction = openTransactionIdFromOptions(optionsJson);
    if (transaction) this.openTransaction(transaction, "Query setup");
    const auth = readAuthFromSession(readSession(sessionJson));
    const includesDeleted = queryIncludesDeletedFromParsed(parsed);
    const opts = encodeReadOptionsJson(tier, includesDeleted, optionsJson);
    const reply = checkReply(
      await this.callBridge((reqId) =>
        this.bridge.query(reqId, queryBytes, opts, transaction, auth),
      ),
    );
    const rowsBytes = reply.rows ?? new Uint8Array(0);
    const projected = subscriptionOutputColumnsFromParsed(parsed, this.schema).rootColumns;
    return queryHasArraySubqueriesFromParsed(parsed) || reply.relation === true
      ? rowsFromRelationSnapshot(readRelationSnapshot(rowsBytes), this.schema, projected)
      : rowsFromBatches(readRowBatches(rowsBytes), this.schema, projected);
  }

  createSubscription(
    queryJson: string,
    sessionJson?: string | null,
    tier?: string | null,
    optionsJson?: string | null,
  ): number {
    this.assertOpen("Subscription");
    assertSupportedReadOptions(tier, optionsJson);
    const parsed = parseRuntimeQuery(queryJson);
    assertNoUnsupportedPermissionIntrospectionFromParsed(parsed);
    addNestedOuterColumnsInPlace(parsed);
    const queryBytes = encodeParsedQuery(parsed, this.schema, queryJson);
    const auth = readAuthFromSession(readSession(sessionJson));
    const includesDeleted = queryIncludesDeletedFromParsed(parsed);
    const opts = encodeReadOptionsJson(tier, includesDeleted, optionsJson);
    const handle = this.nextHandle++;
    this.liveQueries.set(handle, {
      queryBytes,
      optionsJson: opts,
      auth,
      outputColumns: subscriptionOutputColumnsFromParsed(parsed, this.schema),
      active: false,
    });
    return handle;
  }

  executeSubscription(
    handle: number,
    onUpdate: (result: RuntimeSubscriptionDelta | Error) => void,
  ): void {
    const live = this.liveQueries.get(handle);
    if (!live) return;
    if (live.callback) throw new Error("Subscription has already been activated");
    live.callback = onUpdate;
    if (this.closed) {
      this.liveQueries.delete(handle);
      live.callback = undefined;
      onUpdate(new RuntimeClosedError("Embedded backend runtime is closed"));
      return;
    }
    live.active = true;
    void this.callBridge((reqId) =>
      this.bridge.subscribe(reqId, handle, live.queryBytes, live.optionsJson, live.auth),
    )
      .then((reply) => {
        checkReply(reply);
      })
      .catch((error: unknown) => {
        const current = this.liveQueries.get(handle);
        if (!current?.callback) return;
        const cb = current.callback;
        this.liveQueries.delete(handle);
        current.callback = undefined;
        current.active = false;
        cb(error instanceof Error ? error : new Error(String(error)));
      });
  }

  unsubscribe(handle: number): void {
    const live = this.liveQueries.get(handle);
    if (!live) return;
    this.liveQueries.delete(handle);
    live.callback = undefined;
    if (!live.active || this.closed) return;
    live.active = false;
    void this.callBridge((reqId) => this.bridge.unsubscribe(reqId, handle)).catch(() => undefined);
  }

  // ---- writes -----------------------------------------------------------

  previewInsert(table: string, values: InsertValues, objectId?: string): Row {
    const definition = this.definition(table);
    const id = objectId ?? formatUuid(uuidv7());
    const row = writeRow(table, id, definition.columns, values);
    return { id: row.id, values: row.values };
  }

  insert(
    table: string,
    values: InsertValues,
    writeContext?: string | null,
    objectId?: string | null,
  ): InsertResult {
    this.assertOpen("Insert");
    this.assertNoKeylessWrite(table, values);
    const definition = this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Insert");
    const id = objectId ?? formatUuid(uuidv7());
    const cells = encodeCellsForRow(definition, values, table);
    const opts = encodeJsonWithBytes({
      rowId: parseUuid(id),
      ...(ctx.branchView?.head ? { branch: ctx.branchView.head } : {}),
      ...(ctx.updatedAtMs !== undefined ? { updatedAtMs: ctx.updatedAtMs } : {}),
      ...(ctx.addCreatorAsMember !== undefined
        ? { addCreatorAsMember: ctx.addCreatorAsMember }
        : {}),
    });
    const receipt = this.dispatchMutation(ctx, () =>
      this.callBridge((reqId) =>
        this.bridge.insert(reqId, table, cells, opts, ctx.transaction, ctx.auth),
      ),
    );
    const row = writeRow(table, id, definition.columns, values);
    return { id: row.id, values: row.values, ...receipt };
  }

  update(
    table: string,
    objectId: string,
    values: Record<string, Value>,
    writeContext?: string | null,
  ): MutationResult {
    this.assertOpen("Update");
    this.assertNoKeylessWrite(table, values);
    const definition = this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Update");
    const row = parseUuid(objectId);
    const patch = encodeCellsForPatch(definition, values);
    const opts = encodeViewOptions(ctx);
    return this.dispatchMutation(
      ctx,
      () =>
        this.callBridge((reqId) =>
          this.bridge.update(reqId, table, row, patch, opts, ctx.transaction, ctx.auth),
        ),
      table,
    );
  }

  upsert(
    table: string,
    objectId: string,
    values: InsertValues,
    writeContext?: string | null,
  ): MutationResult {
    this.assertOpen("Upsert");
    this.assertNoKeylessWrite(table, values);
    const definition = this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Upsert");
    const row = parseUuid(objectId);
    const cells = encodeCellsForRow(definition, values, table);
    const opts = encodeViewOptions(ctx);
    return this.dispatchMutation(ctx, () =>
      this.callBridge((reqId) =>
        this.bridge.upsert(reqId, table, row, cells, opts, ctx.transaction, ctx.auth),
      ),
    );
  }

  delete(table: string, objectId: string, writeContext?: string | null): MutationResult {
    this.assertOpen("Delete");
    this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Delete");
    const row = parseUuid(objectId);
    const opts = encodeViewOptions(ctx);
    return this.dispatchMutation(ctx, () =>
      this.callBridge((reqId) =>
        this.bridge.deleteRow(reqId, table, row, opts, ctx.transaction, ctx.auth),
      ),
    );
  }

  restore(
    table: string,
    objectId: string,
    values: InsertValues,
    writeContext?: string | null,
  ): InsertResult {
    this.assertOpen("Restore");
    this.assertNoKeylessWrite(table, values);
    const definition = this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Restore");
    const row = parseUuid(objectId);
    const hasValues = Object.keys(values).length > 0;
    const cells = hasValues ? encodeCellsForRow(definition, values, table) : undefined;
    const opts =
      ctx.branchView?.head === undefined && ctx.updatedAtMs === undefined
        ? "{}"
        : encodeJsonWithBytes({
            ...(ctx.branchView?.head ? { branch: ctx.branchView.head } : {}),
            ...(ctx.updatedAtMs !== undefined ? { updatedAtMs: ctx.updatedAtMs } : {}),
          });
    const receipt = this.dispatchMutation(ctx, () =>
      this.callBridge((reqId) =>
        this.bridge.restore(reqId, table, row, cells, opts, ctx.transaction, ctx.auth),
      ),
    );
    const materialized = writeRow(table, objectId, definition.columns, values);
    return { id: materialized.id, values: materialized.values, ...receipt };
  }

  updateLargeValues(
    table: string,
    objectId: string,
    values: Record<string, Value>,
    descriptors: readonly unknown[],
    writeContext?: string | null,
  ): MutationResult {
    this.assertOpen("Update");
    const extraColumns = descriptors
      .map((entry) =>
        entry && typeof entry === "object" && "column" in entry && typeof entry.column === "string"
          ? entry.column
          : undefined,
      )
      .filter((name): name is string => name !== undefined);
    this.assertNoKeylessWrite(table, values, extraColumns);
    const definition = this.definition(table);
    const ctx = this.writeContextInfo(writeContext, "Update");
    const row = parseUuid(objectId);
    const patch = encodeCellsForPatch(definition, values);
    const mutationsJson = encodeJsonWithBytes(descriptors);
    const opts = encodeViewOptions(ctx);
    return this.dispatchMutation(
      ctx,
      () =>
        this.callBridge((reqId) =>
          this.bridge.updateLargeValues(
            reqId,
            table,
            row,
            patch,
            mutationsJson,
            opts,
            ctx.transaction,
            ctx.auth,
          ),
        ),
      table,
    );
  }

  async streamingMutation(
    mutation: StreamingMutationKind,
    table: string,
    values: InsertValues,
    column: string,
    source: StreamingValueSource,
    writeContext?: string | null,
    objectId?: string | null,
  ): Promise<StreamingInsertResult> {
    const running = this.runStreamingMutation(
      mutation,
      table,
      values,
      column,
      source,
      writeContext,
      objectId,
    );
    const settled = running.then(
      () => undefined,
      () => undefined,
    );
    this.streamsInFlight.add(settled);
    void settled.then(() => this.streamsInFlight.delete(settled));
    return running;
  }

  private async runStreamingMutation(
    mutation: StreamingMutationKind,
    table: string,
    values: InsertValues,
    column: string,
    source: StreamingValueSource,
    writeContext?: string | null,
    objectId?: string | null,
  ): Promise<StreamingInsertResult> {
    const operation =
      mutation === "insert" ? "Insert" : mutation === "update" ? "Update" : "Upsert";
    this.assertOpen(operation);
    this.assertNoKeylessWrite(table, values, [column]);
    const ctx = this.writeContextInfo(writeContext, operation);
    const transaction = ctx.transaction
      ? this.openTransaction(ctx.transaction, operation)
      : undefined;
    const definition = this.definition(table);
    const kind = definition.columns.find((candidate) => candidate.name === column)?.column_type
      .type;
    if (kind !== "Text" && kind !== "Json" && kind !== "Bytea") {
      throw new Error(
        `Streaming insert requires a Text, Json, or Bytea column: ${table}.${column}`,
      );
    }
    const row = objectId ? parseUuid(objectId) : uuidv7();
    const cells =
      mutation === "update"
        ? encodeCellsForStreamingPatch(definition, values, column)
        : encodeCellsForStreamingRow(definition, values, column, table);
    const stream = this.nextStreamId++;
    const opts = encodeViewOptions(ctx);
    const begun = this.callBridge((reqId) =>
      this.bridge.beginStream(
        reqId,
        stream,
        table,
        row,
        cells,
        column,
        mutation,
        opts,
        ctx.transaction,
        ctx.auth,
      ),
    ).then(checkReply);

    const push = async (bytes: Uint8Array) => {
      const windowBytes = 64 * 1024;
      for (let offset = 0; offset < bytes.byteLength; offset += windowBytes) {
        checkReply(
          await this.callBridge((reqId) =>
            this.bridge.streamChunk(reqId, stream, bytes.subarray(offset, offset + windowBytes)),
          ),
        );
      }
    };

    let pendingHighSurrogate = "";
    try {
      await begun;
      for await (const chunk of streamingChunks(source)) {
        if (typeof chunk === "string") {
          if (kind === "Bytea") throw new Error("Bytea streams require Uint8Array chunks");
          let text = pendingHighSurrogate + chunk;
          pendingHighSurrogate = "";
          const trailing = text.charCodeAt(text.length - 1);
          if (trailing >= 0xd800 && trailing <= 0xdbff) {
            pendingHighSurrogate = text.slice(-1);
            text = text.slice(0, -1);
          }
          if (text.length > 0) await push(utf8Encoder.encode(text));
        } else if (chunk instanceof Uint8Array) {
          if (pendingHighSurrogate) {
            await push(utf8Encoder.encode(pendingHighSurrogate));
            pendingHighSurrogate = "";
          }
          await push(chunk);
        } else {
          throw new Error("Streaming insert chunks must be strings or Uint8Array values");
        }
      }
      if (pendingHighSurrogate) await push(utf8Encoder.encode(pendingHighSurrogate));
    } catch (error) {
      void this.callBridge((reqId) => this.bridge.abortStream(reqId, stream)).catch(
        () => undefined,
      );
      throw error;
    }

    if (transaction) {
      const staged = this.callBridge((reqId) => this.bridge.finishStream(reqId, stream)).then(
        (reply) => {
          checkReply(reply);
        },
      );
      staged.catch(() => undefined);
      transaction.requests.push(staged);
      transaction.staged = true;
      await staged;
      return {
        id: formatUuid(row),
        kind: "staged",
        openTransactionId: ctx.transaction!,
      };
    }

    return {
      id: formatUuid(row),
      kind: "committed",
      txId: this.trackWrite(
        this.callBridge((reqId) => this.bridge.finishStream(reqId, stream)),
        ctx.writerKey,
      ),
    };
  }

  // ---- transactions -----------------------------------------------------

  beginTransaction(
    kind: TransactionKind,
    id: OpenTransactionId,
    sessionJson?: string | null,
  ): OpenTransactionId {
    this.assertOpen("Begin transaction");
    if (this.transactions.has(id)) {
      throw new Error(`Begin transaction failed: transaction ${id} has already been opened`);
    }
    const { auth, writerKey } = parseWriteAuth(sessionJson);
    const begun = this.callBridge((reqId) =>
      this.bridge.beginTransaction(reqId, id, kind, auth),
    ).then((reply) => {
      checkReply(reply);
    });
    begun.catch(() => undefined);
    this.transactions.set(id, {
      kind,
      auth,
      writerKey,
      requests: [begun],
      staged: false,
    });
    return id;
  }

  hasStagedTransactionWrites(id: OpenTransactionId): boolean | undefined {
    const tx = this.transactions.get(id);
    return tx ? tx.staged || tx.refused !== undefined : undefined;
  }

  transactionRefusal(id: OpenTransactionId): Error | undefined {
    return this.transactions.get(id)?.refused;
  }

  commitTransaction(id: OpenTransactionId): Promise<TxId> {
    const tx = this.transactions.get(id);
    if (!tx) {
      throw new Error(
        `Commit transaction failed: Write error: open transaction ${id} has already been completed or was never opened`,
      );
    }
    if (tx.refused) {
      this.transactions.delete(id);
      void this.callBridge((reqId) => this.bridge.rollbackTransaction(reqId, id)).catch(
        () => undefined,
      );
      return Promise.reject(tx.refused);
    }
    if (!tx.staged && tx.kind === "mergeable") {
      throw new Error(
        "Commit transaction failed: empty mergeable transaction has no committed unit; roll it back instead",
      );
    }
    this.transactions.delete(id);
    const committed = Promise.all(tx.requests).then(
      () =>
        this.trackWrite(
          this.callBridge((reqId) => this.bridge.commitTransaction(reqId, id)),
          tx.writerKey,
          { kind: tx.kind },
        ),
      (error: unknown) => {
        void this.callBridge((reqId) => this.bridge.rollbackTransaction(reqId, id)).catch(
          () => undefined,
        );
        throw error;
      },
    );
    const marker = committed.then(
      () => undefined,
      () => undefined,
    );
    this.committing.add(marker);
    void marker.finally(() => this.committing.delete(marker));
    return committed;
  }

  async rollbackTransaction(id: OpenTransactionId): Promise<boolean> {
    const tx = this.transactions.get(id);
    if (!tx) {
      throw new Error(
        `Rollback transaction failed: Write error: open transaction ${id} has already been completed or was never opened`,
      );
    }
    this.transactions.delete(id);
    checkReply(await this.callBridge((reqId) => this.bridge.rollbackTransaction(reqId, id)));
    return true;
  }

  async captureSnapshot(): Promise<SnapshotRef> {
    this.assertOpen("Capture snapshot");
    const reply = checkReply(await this.callBridge((reqId) => this.bridge.captureSnapshot(reqId)));
    return parseSnapshotRef(utf8Decoder.decode(reply.snapshot ?? new Uint8Array(0)));
  }

  // ---- inspect & permission advice --------------------------------------

  async explainReadClauses(
    table: string,
    rows: string[],
    session: Session,
  ): Promise<ExplainedRows> {
    this.assertOpen("Explain");
    const native = readSession(JSON.stringify(session));
    if (!native?.identity) throw new Error("explain needs a user to explain for");
    const rowIds = rows.map((id) => parseUuid(id));
    const reply = checkReply(
      await this.callBridge((reqId) =>
        this.bridge.explainReadClauses(reqId, table, rowIds, native.identity, native.claims),
      ),
    );
    return {
      clauses: reply.explainedClauses ?? 0,
      rows: (reply.explainedRows ?? []).map((row) => ({
        id: row.id,
        holds: [...row.holds],
      })),
    };
  }

  canInsertLocally(): PermissionAdvice {
    return "unknown";
  }
  canReadLocally(): PermissionAdvice {
    return "unknown";
  }
  canUpdateLocally(): PermissionAdvice {
    return "unknown";
  }
  canDeleteLocally(): PermissionAdvice {
    return "unknown";
  }

  requestInsertPermissionAdvice(
    table: string,
    values: InsertValues,
    session?: Session,
  ): Promise<PermissionAdvice> {
    const cells = encodeCellsForRow(this.definition(table), values, table);
    return this.askAdvice("insert", table, undefined, cells, session);
  }

  requestReadPermissionAdvice(
    table: string,
    objectId: string,
    session?: Session,
  ): Promise<PermissionAdvice> {
    return this.askAdvice("read", table, parseUuid(objectId), undefined, session);
  }

  requestUpdatePermissionAdvice(
    table: string,
    objectId: string,
    values: Record<string, Value>,
    session?: Session,
  ): Promise<PermissionAdvice> {
    const patch = encodeCellsForPatch(this.definition(table), values);
    return this.askAdvice("update", table, parseUuid(objectId), patch, session);
  }

  requestDeletePermissionAdvice(
    table: string,
    objectId: string,
    session?: Session,
  ): Promise<PermissionAdvice> {
    return this.askAdvice("delete", table, parseUuid(objectId), undefined, session);
  }

  private async askAdvice(
    kind: "read" | "insert" | "update" | "delete",
    table: string,
    row: Uint8Array | undefined,
    cells: Uint8Array | undefined,
    session?: Session,
  ): Promise<PermissionAdvice> {
    if (this.closed) return "unknown";
    const auth = this.adviceAuth(session);
    if (!auth) return "unknown";
    try {
      const reply = checkReply(
        await this.callBridge((reqId) =>
          this.bridge.permissionAdvice(reqId, kind, table, row, cells, auth),
        ),
      );
      const advice = reply.advice;
      return advice === "allowed" || advice === "denied" ? advice : "unknown";
    } catch {
      return "unknown";
    }
  }

  private adviceAuth(session?: Session): JazzCoreBackendAuth | null {
    if (!session) return { kind: "system" };
    if (
      session.issuer === SYSTEM_SESSION_ISSUER &&
      session.user_id === SYSTEM_AUTHOR_ID &&
      isTrustedReservedSession(session, trustedReservedSessionToken(session))
    ) {
      return { kind: "system" };
    }
    try {
      const parsed = readSession(JSON.stringify(session));
      return parsed ? readAuthFromSession(parsed) : null;
    } catch {
      return null;
    }
  }

  // ---- settlement & lifecycle -------------------------------------------

  async waitForTransaction(
    txId: TxId | Promise<TxId>,
    _tier: string,
    options?: RuntimeWriteWaitOptions,
  ): Promise<void> {
    const id = await txId;
    const write = this.writes.get(id);
    if (!write) {
      if (
        (typeof id === "string" && id.startsWith("embedded:")) ||
        (this.prunedCommitted && typeof id === "string" && /^[0-9a-f]{32}$/.test(id))
      ) {
        return;
      }
      throw new Error(`unknown embedded write ${String(id)}`);
    }
    if (!options?.observeOnly) write.observed = true;
    if (!options?.signal) return write.done;
    const signal = options.signal;
    signal.throwIfAborted();
    return Promise.race([
      write.done,
      new Promise<never>((_, reject) =>
        signal.addEventListener("abort", () => reject(signal.reason), { once: true }),
      ),
    ]);
  }

  async waitForPendingWrites(
    _tier?: string,
    options: {
      throughOutage?: boolean;
      signal?: AbortSignal;
      sync?: { writeContext?: string | null };
    } = {},
  ): Promise<void> {
    const syncScope = options.sync
      ? parseWriteAuth(options.sync.writeContext).writerKey
      : undefined;
    const settled = (async () => {
      if (this.streamsInFlight.size > 0) {
        await Promise.all([...this.streamsInFlight]);
      }
      if (this.committing.size > 0) {
        await Promise.all([...this.committing]);
      }
      const dones = [...this.pendingWrites]
        .filter(
          (write) => !write.answered && (syncScope === undefined || write.writerKey === syncScope),
        )
        .map((write) => write.done);
      if (dones.length === 0) return;
      if (options.throughOutage) {
        await Promise.all(dones);
      } else {
        await Promise.allSettled(dones);
      }
    })();
    const signal = options.signal;
    if (!signal) {
      await settled;
      return;
    }
    signal.throwIfAborted();
    await Promise.race([
      settled,
      new Promise<never>((_, reject) =>
        signal.addEventListener("abort", () => reject(signal.reason), { once: true }),
      ),
    ]);
  }

  close(): Promise<void> {
    if (this.closePromise) return this.closePromise;
    this.closed = true;
    for (const [handle, live] of this.liveQueries) {
      this.liveQueries.delete(handle);
      live.callback = undefined;
      live.active = false;
    }
    this.transactions.clear();
    this.notifySyncStatus();
    this.closePromise = this.bridge
      .close()
      .catch(() => undefined)
      .then(() => {
        if (this.pendingReplies.size > 0) {
          const closed: JazzCoreBackendResult = {
            errorCode: "Closed",
            errorMessage: "Jazz backend bridge is closed",
          };
          for (const resolve of this.pendingReplies.values()) resolve(closed);
          this.pendingReplies.clear();
        }
      });
    return this.closePromise;
  }

  // ---- internals --------------------------------------------------------

  private assertOpen(operation: string): void {
    if (this.closed) {
      throw new Error(`${operation} failed: the embedded backend runtime is closed`, {
        cause: new RuntimeClosedError("the embedded backend runtime is closed"),
      });
    }
  }

  private definition(table: string): WasmSchema[string] {
    const definition = this.schema[table];
    if (!definition) throw new Error(`unknown table ${table}`);
    return definition;
  }

  private openTransaction(id: OpenTransactionId, operation: string): OpenTransactionState {
    const tx = this.transactions.get(id);
    if (!tx) {
      throw new Error(
        `${operation} failed: Write error: open transaction ${id} has already been completed or was never opened`,
      );
    }
    return tx;
  }

  private writeContextInfo(
    writeContext: string | null | undefined,
    operation: string,
  ): WriteContextInfo {
    const branchView = branchViewFromWriteContext(writeContext);
    const { auth, writerKey } = parseWriteAuth(writeContext, branchView);
    const transaction = txIdFromContext(writeContext);
    const updatedAtMs = effectiveUpdatedAtMs(writeContext) ?? undefined;
    const addCreatorAsMember = addCreatorAsMemberOption(writeContext);
    if (transaction) {
      const tx = this.openTransaction(transaction, operation);
      if (tx.writerKey !== writerKey) {
        throw new Error(
          `${operation} failed: staged write identity does not match transaction identity`,
        );
      }
    }
    return {
      auth,
      writerKey,
      transaction,
      branchView,
      updatedAtMs,
      addCreatorAsMember,
    };
  }

  private dispatchMutation(
    ctx: WriteContextInfo,
    invoke: () => Promise<JazzCoreBackendResult>,
    missingUpdateTable?: string,
  ): MutationResult {
    const id = ctx.transaction;
    if (!id) {
      return {
        kind: "committed",
        txId: this.trackWrite(invoke(), ctx.writerKey, { missingUpdateTable }),
      };
    }
    const tx = this.openTransaction(id, "Write");
    const staged = invoke().then((reply) => {
      checkReply(reply, missingUpdateTable);
    });
    staged.catch(() => undefined);
    tx.requests.push(staged);
    tx.staged = true;
    return { kind: "staged", openTransactionId: id };
  }

  private trackWrite(
    promise: Promise<JazzCoreBackendResult>,
    writerKey: string,
    options?: { missingUpdateTable?: string; kind?: TransactionKind },
  ): Promise<TxId> {
    const fallbackId = `embedded:${this.nextWriteId++}` as TxId;
    const txKind = options?.kind ?? "mergeable";
    let resolveTxId!: (id: TxId) => void;
    const txIdPromise = new Promise<TxId>((resolve) => {
      resolveTxId = resolve;
    });
    const write: PendingWrite = {
      observed: false,
      answered: false,
      committed: false,
      madeAt: Date.now(),
      writerKey,
      done: Promise.resolve(),
    };
    this.pendingWrites.add(write);
    write.done = promise
      .then((reply) => {
        checkReply(reply, options?.missingUpdateTable);
        const committedId = (reply.txId ?? fallbackId) as TxId;
        write.committed = true;
        this.writes.set(committedId, write);
        this.pruneWrites();
        resolveTxId(committedId);
      })
      .catch((error: unknown) => {
        const failure = error instanceof Error ? error : new Error(String(error));
        const code = publicRejectionCode(failure);
        this.rejectedCount++;
        this.lastRejection = { code, message: failure.message, at: Date.now() };
        this.writes.set(fallbackId, write);
        this.pruneWrites();
        resolveTxId(fallbackId);
        // Deliver unobserved rejections after the entire microtask queue for
        // `txIdPromise` drains (so chained `commitTransaction` / `WriteHandle` /
        // `waitForTransaction` hops set `write.observed = true` and
        // `observeCommittedWrites` records the writer before delivery).
        const deliverUnobserved = () => {
          if (write.observed) return;
          this.mutationErrorCallback?.({
            code,
            reason: failure.message,
            transaction: {
              transactionId: fallbackId,
              kind: txKind,
              sealed: true,
              latestSettlement: {
                kind: "rejected",
                transactionId: fallbackId,
                code,
                reason: failure.message,
              },
            },
          });
        };
        if (typeof setImmediate === "function") {
          const handle = setImmediate(deliverUnobserved) as unknown as { unref?: () => void };
          handle.unref?.();
        } else {
          const timer = setTimeout(deliverUnobserved, 0);
          (timer as { unref?: () => void }).unref?.();
        }
        throw structuredWaitRejection(fallbackId, failure, code) ?? failure;
      });
    write.done.catch(() => undefined);
    this.unanswered++;
    this.notifySyncStatus();
    void write.done
      .catch(() => undefined)
      .then(() => {
        write.answered = true;
        this.pendingWrites.delete(write);
        this.unanswered--;
        this.notifySyncStatus();
      });
    return txIdPromise;
  }

  private pruneWrites(): void {
    if (this.writes.size <= RETAINED_WRITES) return;
    for (const [txId, write] of this.writes) {
      if (this.writes.size <= RETAINED_WRITES) break;
      if (write.committed && write.answered) {
        this.writes.delete(txId);
        this.prunedCommitted = true;
      }
    }
  }
}

function encodeReadOptionsJson(
  tier: string | null | undefined,
  includesDeleted: boolean,
  optionsJson: string | null | undefined,
): string {
  if (!includesDeleted && optionsJson == null) {
    if (tier == null) return "{}";
    if (tier === "local-first") return '{"tier":"local-first"}';
    if (tier === "remote") return '{"tier":"remote"}';
    if (tier === "local-only") return '{"tier":"local-only"}';
  }
  return encodeJsonWithBytes(readOptions(tier, includesDeleted, optionsJson));
}

function encodeViewOptions(ctx: WriteContextInfo): string {
  if (
    ctx.branchView?.head === undefined &&
    ctx.branchView?.base === undefined &&
    ctx.updatedAtMs === undefined
  ) {
    return "{}";
  }
  return encodeJsonWithBytes({
    ...(ctx.branchView?.head ? { head: ctx.branchView.head } : {}),
    ...(ctx.branchView?.base ? { base: ctx.branchView.base } : {}),
    ...(ctx.updatedAtMs !== undefined ? { updatedAtMs: ctx.updatedAtMs } : {}),
  });
}
