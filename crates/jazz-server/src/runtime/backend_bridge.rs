//! Direct in-process backend bridge for an embedded `JazzCore`.
//!
//! Eliminates the duplicate in-memory replica `Db` and synthetic in-process
//! WebSocket loop for `createJazz({ store: sqlite() | memory() })` while
//! preserving every sync, permission, transaction, chunk-deferral, and keyless
//! E2EE invariant:
//!
//! - Every operation executes on the authoritative [`Owner::db`] through a
//!   [`Db::pinned_view`] pinned to the deployment's published bundle, on the
//!   store thread, in strict FIFO order.
//! - Every write commits on [`Owner::db`] and triggers [`Owner::tick`] fanout
//!   immediately so external sync/thin/stream clients and embedded backend
//!   subscriptions all observe the exact same linear history.
//! - Per-request `forReqUser` / `forSession` scopes wrap writes, transactions,
//!   and permission advice in [`Db::with_scoped_claims`] (RAII swap/restore)
//!   and attach fixed claims on reads/subscriptions via
//!   [`PreparedQuery::with_identity_claims`].
//! - Keyless E2EE boundary checks apply outside [`Owner::db`]'s hooks slot
//!   using the deployed version's stored `DECLARATIONS` host table.
//! - Offloaded large-value chunk reads/writes use [`Db::deferring_chunk_fetches`]
//!   and park behind the fetch lane in FIFO order without stalling the store
//!   thread.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jazz::binding_codec;
use jazz::binding_host::{
    EventChunk, TransactionKind, advice_str, decode_cells, delete_options, event_chunk,
    insert_options, open_transaction, read_opts, restore_options, update_options, upsert_options,
};
use jazz::catalogue::BundleId;
use jazz::db::{
    CurrentRow, Db, Error, ErrorCode, LargeValueUpdate, ReadOpts, ReadTier, SerializedReadResult,
    StreamingMutationKind, StreamingValueUpload, SubscriptionEvent, SubscriptionStream,
    WriteHandle, WriteIdentity, block_on,
};
use jazz::host::HostTables as _;
use jazz::ids::{AuthorSubject, RowUuid, SchemaVersionId};
use jazz::model::transaction::OpenTransactionId;
use jazz::protocol::{BranchSelector, BranchViewBase, PermissionAdviceAction};
use jazz::query::{Operand, Predicate, Query, col, eq, lit};
use jazz::records::Value;
use jazz::schema::{JazzSchema, SYSTEM_TABLE_PREFIX, history::history_source_table};
use jazz::tools::deployment::artifact::encryption::{
    EQUALITY_PREFIX, Entries, decode_stored, equality_column,
};
use jazz::tools::public_schema::SchemaHash;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

use super::{Job, Owner, ServerRuntimeHandle};
use crate::portable::deployment::DECLARATIONS;

/// Identifies one open embedded backend bridge on an `Owner`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BackendBridgeId(pub(super) u64);

/// Per-operation identity and claims scope on a direct backend bridge.
#[derive(Clone, Debug, Default)]
pub enum BackendAuth {
    /// Backend authority (`WriteIdentity::Database`, unfiltered reads).
    #[default]
    System,
    /// User session (`WriteIdentity::Session(author)`, full RLS + scoped claims).
    Session {
        author: AuthorSubject,
        claims: BTreeMap<String, Value>,
    },
    /// Backend authority writes stamped with `author`'s provenance.
    Attribution { author: AuthorSubject },
}

impl BackendAuth {
    fn read_identity(&self) -> Option<AuthorSubject> {
        match self {
            Self::Session { author, .. } if *author != AuthorSubject::SYSTEM => Some(*author),
            _ => None,
        }
    }

    fn read_scope(&self) -> Option<(AuthorSubject, BTreeMap<String, Value>)> {
        match self {
            Self::Session { author, claims } if *author != AuthorSubject::SYSTEM => {
                Some((*author, claims.clone()))
            }
            _ => None,
        }
    }

    fn scoped_claims(&self) -> Option<(AuthorSubject, BTreeMap<String, Value>)> {
        self.read_scope()
    }

    fn write_identity(&self) -> WriteIdentity {
        match self {
            Self::System => WriteIdentity::Database,
            Self::Session { author, .. } if *author != AuthorSubject::SYSTEM => {
                WriteIdentity::Session(*author)
            }
            Self::Session { .. } => WriteIdentity::Database,
            Self::Attribution { author } if *author != AuthorSubject::SYSTEM => {
                WriteIdentity::Attribution(*author)
            }
            Self::Attribution { .. } => WriteIdentity::Database,
        }
    }
}

/// Permission advice request payload for the embedded bridge.
#[derive(Debug)]
pub enum BackendAdviceAction {
    Read {
        table: String,
        row: [u8; 16],
    },
    Insert {
        table: String,
        cells: Vec<u8>,
    },
    Update {
        table: String,
        row: [u8; 16],
        patch: Vec<u8>,
    },
    Delete {
        table: String,
        row: [u8; 16],
    },
}

/// One in-process operation dispatched synchronously onto the store thread.
#[derive(Debug)]
pub enum BackendOp {
    Query {
        query: Vec<u8>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Subscribe {
        subscription: u64,
        query: Vec<u8>,
        options_json: String,
        auth: BackendAuth,
    },
    Unsubscribe {
        subscription: u64,
    },
    Insert {
        table: String,
        cells: Vec<u8>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Update {
        table: String,
        row: [u8; 16],
        patch: Vec<u8>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Upsert {
        table: String,
        row: [u8; 16],
        cells: Vec<u8>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Delete {
        table: String,
        row: [u8; 16],
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Restore {
        table: String,
        row: [u8; 16],
        cells: Option<Vec<u8>>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    UpdateLargeValues {
        table: String,
        row: [u8; 16],
        patch: Vec<u8>,
        mutations_json: Vec<u8>,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    Begin {
        transaction: String,
        kind: String,
        auth: BackendAuth,
    },
    Commit {
        transaction: String,
    },
    Rollback {
        transaction: String,
    },
    CaptureSnapshot,
    BeginStream {
        stream: u64,
        table: String,
        row: [u8; 16],
        cells: Vec<u8>,
        column: String,
        mutation: String,
        options_json: String,
        transaction: Option<String>,
        auth: BackendAuth,
    },
    StreamChunk {
        stream: u64,
        chunk: Vec<u8>,
    },
    FinishStream {
        stream: u64,
    },
    AbortStream {
        stream: u64,
    },
    ExplainReadClauses {
        table: String,
        rows: Vec<[u8; 16]>,
        author: AuthorSubject,
        claims: BTreeMap<String, Value>,
    },
    PermissionAdvice {
        action: BackendAdviceAction,
        auth: BackendAuth,
    },
}

/// Reply returned over the per-request `oneshot` channel.
#[derive(Debug)]
pub enum BackendReply {
    Ok,
    Rows {
        rows: Vec<u8>,
        relation: bool,
    },
    Written {
        row: [u8; 16],
        seq: u64,
        /// Public `TransactionId` hex for committed writes (matching `history.$transactionId`);
        /// `None` for staged transaction writes that have not committed yet.
        tx_id: Option<String>,
    },
    Snapshot {
        snapshot: Vec<u8>,
    },
    Explained {
        clauses: usize,
        rows: Vec<([u8; 16], Vec<bool>)>,
    },
    Advice {
        advice: &'static str,
    },
}

/// Structured error returned by the embedded backend bridge.
#[derive(Clone, Debug)]
pub struct BackendError {
    pub code: String,
    pub reason: Option<String>,
    pub message: String,
}

impl BackendError {
    pub fn closed(message: impl Into<String>) -> Self {
        Self {
            code: "Closed".to_owned(),
            reason: None,
            message: message.into(),
        }
    }

    fn argument(message: impl Into<String>) -> Self {
        Self {
            code: "Argument".to_owned(),
            reason: None,
            message: message.into(),
        }
    }

    fn from_db(error: &Error) -> Self {
        Self {
            code: error.code.as_str().to_owned(),
            reason: error.reason.map(|reason| reason.as_str().to_owned()),
            message: error.message.clone(),
        }
    }

    fn from_host(error: jazz::binding_host::HostError) -> Self {
        match error {
            jazz::binding_host::HostError::Engine(error) => Self::from_db(&error),
            jazz::binding_host::HostError::Argument(message) => Self::argument(message),
        }
    }
}

/// Multiplexed subscription event pushed from `Owner::pump_backend`.
#[derive(Debug)]
pub enum BackendSubEvent {
    Delta {
        subscription: u64,
        delta: Vec<u8>,
        reset: bool,
        coalesced: bool,
        settled: bool,
        tier: String,
        unreadable: Option<String>,
    },
    Closed {
        subscription: u64,
    },
    Rejected {
        subscription: u64,
        code: String,
        detail: String,
    },
}

/// Subscription event delivery sink on an embedded backend bridge: either an
/// unbounded Tokio channel (for async Rust callers) or a direct callback
/// invoked on the store thread (for N-API callers sharing a single FIFO
/// `ThreadsafeFunction` with op replies).
pub(super) enum BackendSubSink {
    Channel(tokio_mpsc::UnboundedSender<BackendSubEvent>),
    Callback(Arc<dyn Fn(BackendSubEvent) -> bool + Send + Sync>),
}

impl BackendSubSink {
    fn send(&self, event: BackendSubEvent) -> bool {
        match self {
            Self::Channel(tx) => tx.send(event).is_ok(),
            Self::Callback(cb) => cb(event),
        }
    }
}

/// Reply target for one [`BackendOp`]: either a `oneshot` channel (for Rust
/// async callers) or a direct callback invoked on the store thread (for N-API
/// callers, avoiding per-op Tokio tasks and `ThreadsafeFunction` allocations).
pub(super) enum BackendOpReply {
    Oneshot(oneshot::Sender<Result<BackendReply, BackendError>>),
    Callback(DirectReply),
}

pub(super) type DirectReplyFn = Box<dyn FnOnce(Result<BackendReply, BackendError>) + Send>;

pub(super) struct DirectReply(Option<DirectReplyFn>);

impl DirectReply {
    fn new(f: impl FnOnce(Result<BackendReply, BackendError>) + Send + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    fn send(mut self, outcome: Result<BackendReply, BackendError>) {
        if let Some(f) = self.0.take() {
            f(outcome);
        }
    }
}

impl Drop for DirectReply {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f(Err(BackendError::closed("Jazz backend bridge is closed")));
        }
    }
}

impl BackendOpReply {
    pub(super) fn send(self, outcome: Result<BackendReply, BackendError>) {
        match self {
            Self::Oneshot(tx) => {
                let _ = tx.send(outcome);
            }
            Self::Callback(cb) => cb.send(outcome),
        }
    }
}

/// Sendable handle to one open embedded backend bridge.
///
/// [`Self::enqueue`] pushes directly onto the store thread's `std::sync::mpsc`
/// channel synchronously so JS calls preserve exact FIFO ordering without
/// extra async queue hops.
#[derive(Clone)]
pub struct BackendBridgeHandle {
    id: BackendBridgeId,
    runtime: ServerRuntimeHandle,
    table_identities: Arc<HashMap<String, String>>,
    closed: Arc<AtomicBool>,
}

impl BackendBridgeHandle {
    pub(super) fn new(
        id: BackendBridgeId,
        runtime: ServerRuntimeHandle,
        table_identities: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            id,
            runtime,
            table_identities,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Synchronously resolve a table's immutable catalogue UUID on this
    /// bridge's pinned schema version.
    pub fn table_identity(&self, table: &str) -> Option<&str> {
        self.table_identities.get(table).map(String::as_str)
    }

    /// Synchronously enqueue `op` onto the store thread in FIFO order.
    pub fn enqueue(&self, op: BackendOp) -> oneshot::Receiver<Result<BackendReply, BackendError>> {
        let (tx, rx) = oneshot::channel();
        if self.closed.load(Ordering::Acquire) {
            let _ = tx.send(Err(BackendError::closed("Jazz backend bridge is closed")));
            return rx;
        }
        if let Err(error) =
            self.runtime
                .dispatch(Job::BackendOp(self.id, op, BackendOpReply::Oneshot(tx)))
        {
            // `tx` was moved into `Job::BackendOp` and dropped on send error,
            // so `rx.await` reports the channel closure cleanly.
            let _ = error;
        }
        rx
    }

    /// Synchronously enqueue `op` onto the store thread in FIFO order and
    /// deliver its outcome directly to `on_reply` from the store thread
    /// (bypassing Tokio and per-operation oneshot channels).
    ///
    /// If the bridge or store closes before `op` executes, `on_reply` is
    /// guaranteed to be called once with a `Closed` error.
    pub fn enqueue_with(
        &self,
        op: BackendOp,
        on_reply: impl FnOnce(Result<BackendReply, BackendError>) + Send + 'static,
    ) {
        let reply = DirectReply::new(on_reply);
        if self.closed.load(Ordering::Acquire) {
            reply.send(Err(BackendError::closed("Jazz backend bridge is closed")));
            return;
        }
        let _ = self
            .runtime
            .dispatch(Job::BackendOp(self.id, op, BackendOpReply::Callback(reply)));
    }

    /// Synchronously enqueue bridge closure behind all previously enqueued ops.
    /// Returns a `oneshot` that resolves once the store thread has released
    /// all open transactions, streams, and subscriptions.
    pub fn close_async(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        if self.closed.swap(true, Ordering::AcqRel) {
            let _ = tx.send(());
            return rx;
        }
        let _ = self
            .runtime
            .dispatch(Job::CloseBackendBridge(self.id, Some(tx)));
        rx
    }

    /// Fire-and-forget close for Drop / synchronous teardown.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self
            .runtime
            .dispatch(Job::CloseBackendBridge(self.id, None));
    }
}

impl Drop for BackendBridgeHandle {
    fn drop(&mut self) {
        // Close only when the last clone of this handle is dropped.
        if Arc::strong_count(&self.closed) == 1 {
            self.close();
        }
    }
}

struct BackendTransaction {
    serializable: bool,
    auth: BackendAuth,
    refused: Option<Error>,
}

struct BackendSubscription<C: jazz::storage::SqlConnection + Send> {
    table: String,
    stream: SubscriptionStream<C>,
}

struct BackendStream<C: jazz::storage::SqlConnection + Send> {
    upload: StreamingValueUpload<C>,
    mutation: StreamingMutationKind,
    table: String,
    row: RowUuid,
    cells: BTreeMap<String, Value>,
    column: String,
    updated_at_ms: Option<u64>,
    head: Option<BranchSelector>,
    base: Option<BranchViewBase>,
    transaction: Option<OpenTransactionId>,
    auth: BackendAuth,
}

struct ParkedBackendOp {
    op: BackendOp,
    reply: BackendOpReply,
    ran_at: u64,
}

/// Keyless E2EE boundary guard backed by the deployed version's stored
/// `DECLARATIONS` entries (matching `jazz-e2ee-client`'s `KeylessHooks` plus
/// `e2ee_query` read checks without installing hooks on authority `Owner.db`).
struct KeylessGuard {
    entries: Entries,
}

impl KeylessGuard {
    fn sealed(&self, table: &str) -> BTreeSet<String> {
        let Some(entry) = self.entries.get(table) else {
            return BTreeSet::new();
        };
        entry
            .columns
            .keys()
            .cloned()
            .chain(entry.equality.iter().map(|name| equality_column(name)))
            .collect()
    }

    fn is_encrypted_col(&self, table: &str, column: &str) -> bool {
        self.entries.get(table).is_some_and(|entry| {
            entry.columns.contains_key(column)
                || entry
                    .equality
                    .iter()
                    .any(|eq_col| equality_column(eq_col) == column)
        })
    }

    fn check_query(&self, schema: &JazzSchema, query: &Query) -> Result<(), Error> {
        if self.entries.is_empty() {
            return Ok(());
        }
        refuse_unopened(&self.entries, schema, query)?;
        let is_encrypted = |table: &str, column: &str| self.is_encrypted_col(table, column);
        let is_reserved = |table: &str, column: &str| {
            column.starts_with(SYSTEM_TABLE_PREFIX)
                && schema.tables().iter().any(|candidate| {
                    candidate.name.as_str() == table
                        && candidate.columns.iter().any(|c| c.name.as_str() == column)
                })
        };
        refuse_query_columns(&is_encrypted, query)?;
        refuse_query_columns(&is_reserved, query)?;
        let sealed = self.sealed(&query.table);
        if !sealed.is_empty() {
            if query
                .select
                .as_ref()
                .is_some_and(|select| select.iter().any(|name| sealed.contains(name)))
            {
                return Err(Error::new(
                    ErrorCode::Query,
                    format!(
                        "an encrypted column selected from a backend (it holds no keys) on `{}`",
                        query.table
                    ),
                ));
            }
            for filter in &query.filters {
                let mut hit = false;
                filter.any_operand(&mut |operand| {
                    hit |= matches!(operand, Operand::Column(name) if sealed.contains(name));
                    hit
                });
                if hit {
                    return Err(Error::new(
                        ErrorCode::Query,
                        format!(
                            "an encrypted column filtered on a backend (it holds no keys) on `{}`",
                            query.table
                        ),
                    ));
                }
            }
        }
        for column in query.select.iter().flatten() {
            if is_reserved(&query.table, column) {
                return Err(Error::new(
                    ErrorCode::Query,
                    format!(
                        "Reading reserved column `{}.{column}` is not supported yet",
                        query.table
                    ),
                ));
            }
        }
        Ok(())
    }

    fn strip_rows(&self, table: &str, rows: &mut [CurrentRow]) {
        let sealed = self.sealed(table);
        for row in rows.iter_mut() {
            strip_row(&sealed, row);
        }
    }

    fn strip_subscription_event(&self, table: &str, event: &mut SubscriptionEvent) {
        let SubscriptionEvent::Delta { added, updated, .. } = event else {
            return;
        };
        let sealed = self.sealed(table);
        for item in added.iter_mut().chain(updated.iter_mut()) {
            strip_row(&sealed, &mut item.row);
            if !item.splices.is_empty() {
                item.splices
                    .retain(|(col, _)| !sealed.contains(col) && !col.starts_with(EQUALITY_PREFIX));
            }
        }
    }

    fn check_write_cells(&self, table: &str, cells: &BTreeMap<String, Value>) -> Result<(), Error> {
        let sealed = self.sealed(table);
        if let Some(name) = cells.keys().find(|name| sealed.contains(*name)) {
            return Err(keyless_write_refused(table, name));
        }
        Ok(())
    }

    fn check_space_immutability<C: jazz::storage::SqlConnection + Send>(
        &self,
        db: &Db<C>,
        tx: Option<OpenTransactionId>,
        table: &str,
        row: RowUuid,
        cells: &BTreeMap<String, Value>,
    ) -> Result<(), Error> {
        let Some(entry) = self.entries.get(table) else {
            return Ok(());
        };
        let Some(given) = cells.get(&entry.space) else {
            return Ok(());
        };
        let given_id = parse_space_identifier(given)?;
        let query = Query::from(table)
            .filter(eq(col("id"), lit(Value::Uuid(row.0))))
            .select(vec![entry.space.clone()]);
        let prepared = db.prepare_query(&query)?;
        let existing = match tx {
            Some(open) => block_on(db.tx_ref(open).all_prepared_as(&prepared, false, None))?,
            None => block_on(db.all(&prepared, ReadOpts::for_read_tier(ReadTier::LocalOnly)))?,
        };
        if let Some(stored) = existing.first().and_then(|r| r.cell(&entry.space)) {
            let stored_id = parse_space_identifier(&stored)?;
            if given_id != stored_id {
                return Err(Error::new(
                    ErrorCode::WriteRejected,
                    "an encrypted row cannot change its space through an ordinary write",
                ));
            }
        }
        Ok(())
    }

    fn check_stream(
        &self,
        table: &str,
        cells: &BTreeMap<String, Value>,
        column: &str,
    ) -> Result<(), Error> {
        let sealed = self.sealed(table);
        if sealed.contains(column) {
            return Err(keyless_write_refused(table, column));
        }
        if let Some(name) = cells.keys().find(|name| sealed.contains(*name)) {
            return Err(keyless_write_refused(table, name));
        }
        Ok(())
    }

    fn check_large_value_updates(
        &self,
        table: &str,
        patch: &BTreeMap<String, Value>,
        mutations: &[LargeValueUpdate],
    ) -> Result<(), Error> {
        self.check_write_cells(table, patch)?;
        let sealed = self.sealed(table);
        for mutation in mutations {
            let column = match mutation {
                LargeValueUpdate::Splice { column, .. }
                | LargeValueUpdate::JsonSet { column, .. }
                | LargeValueUpdate::TextEdit { column, .. } => column,
            };
            if sealed.contains(column) {
                return Err(keyless_write_refused(table, column));
            }
        }
        Ok(())
    }
}

fn strip_row(sealed: &BTreeSet<String>, row: &mut CurrentRow) {
    for name in sealed {
        row.remove_cell(name);
    }
    let reserved: Vec<String> = row
        .cells()
        .filter(|(name, _)| name.starts_with(EQUALITY_PREFIX))
        .map(|(name, _)| name.to_owned())
        .collect();
    for name in &reserved {
        row.remove_cell(name);
    }
}

fn keyless_write_refused(table: &str, column: &str) -> Error {
    Error::new(
        ErrorCode::WriteRejected,
        format!(
            "the backend holds no encryption keys; encrypted columns are written by clients \
             (`{table}.{column}`)"
        ),
    )
}

fn parse_space_identifier(value: &Value) -> Result<String, Error> {
    match value {
        Value::Uuid(id) => Ok(id.to_string()),
        Value::String(text) if uuid::Uuid::parse_str(text).is_ok() => {
            Ok(uuid::Uuid::parse_str(text).expect("checked").to_string())
        }
        _ => Err(Error::new(
            ErrorCode::WriteRejected,
            "an encrypted row's space is not a row ID",
        )),
    }
}

fn refuse_unopened(entries: &Entries, schema: &JazzSchema, query: &Query) -> Result<(), Error> {
    if let Some(table) = history_source_table(&query.table)
        && entries.contains_key(table)
    {
        return Err(Error::new(
            ErrorCode::Query,
            format!("Reading the history of encrypted table `{table}` is not supported yet"),
        ));
    }
    let root = query.flat_join.is_some().then_some(query.table.as_str());
    let sources = query.flat_join.iter().flat_map(|join| &join.sources);
    for table in root
        .into_iter()
        .chain(sources.map(|source| source.table.as_str()))
    {
        let table = history_source_table(table).unwrap_or(table);
        if entries.contains_key(table) {
            return Err(Error::new(
                ErrorCode::Query,
                format!("Reading encrypted table `{table}` in a flat join is not supported yet"),
            ));
        }
    }
    for include in &query.includes {
        let mut table = query.table.as_str();
        for column in include.path.split('.') {
            let Some(target) = schema
                .tables()
                .iter()
                .find(|t| t.name.as_str() == table)
                .and_then(|t| t.references.get(column).map(String::as_str))
            else {
                break;
            };
            table = target;
            if entries.contains_key(table) {
                return Err(Error::new(
                    ErrorCode::Query,
                    format!(
                        "Reading encrypted table `{table}` through an include (`{}`) is not supported yet",
                        include.path
                    ),
                ));
            }
        }
    }
    refuse_nested_encrypted(entries, &query.array_subqueries)
}

fn refuse_nested_encrypted(
    entries: &Entries,
    arrays: &[jazz::query::ArraySubquery],
) -> Result<(), Error> {
    for array in arrays {
        if entries.contains_key(&array.table) {
            return Err(Error::new(
                ErrorCode::Query,
                format!(
                    "Reading encrypted table `{}` through relation `{}` is not supported yet",
                    array.table, array.column_name
                ),
            ));
        }
        refuse_nested_encrypted(entries, &array.nested_arrays)?;
    }
    Ok(())
}

fn refuse_query_columns(
    is_refused: &impl Fn(&str, &str) -> bool,
    query: &Query,
) -> Result<(), Error> {
    let table = query.table.as_str();
    let refuse = |column: &str, shape: &str| {
        if is_refused(table, column) {
            Err(Error::new(
                ErrorCode::Query,
                format!("Reading `{table}.{column}` {shape} is not supported yet"),
            ))
        } else {
            Ok(())
        }
    };
    let check_filter = |filter: &Predicate| -> Result<(), Error> {
        let mut hit: Option<String> = None;
        filter.any_operand(&mut |operand| {
            if let Operand::Column(name) = operand
                && is_refused(table, name)
            {
                hit = Some(name.clone());
                return true;
            }
            false
        });
        if let Some(column) = hit {
            return Err(Error::new(
                ErrorCode::Query,
                format!("Reading `{table}.{column}` in a filter is not supported yet"),
            ));
        }
        Ok(())
    };
    for filter in query.filters.iter().chain(
        query
            .policy_branches
            .iter()
            .flat_map(|branch| &branch.filters),
    ) {
        check_filter(filter)?;
    }
    for order in &query.order_by {
        if query
            .aggregate
            .as_ref()
            .is_some_and(|agg| agg.aggregates.iter().any(|a| a.alias == order.column))
        {
            continue;
        }
        refuse(&order.column, "in ORDER BY")?;
    }
    if let Some(aggregate) = &query.aggregate {
        for column in aggregate
            .aggregates
            .iter()
            .filter_map(|a| a.column.as_deref())
            .chain(aggregate.group_by.as_deref())
        {
            refuse(column, "in an aggregate")?;
        }
    }
    for partial in &query.partial {
        refuse(&partial.column, "in part")?;
    }
    for join in &query.joins {
        if let Some(column) = &join.source_column {
            refuse(column, "in a join")?;
        }
    }
    Ok(())
}

/// Per-bridge state kept on [`Owner`].
pub(super) struct BackendBridgeSession<C: jazz::storage::SqlConnection + Send> {
    bundle: BundleId,
    version: SchemaVersionId,
    keyless: Option<KeylessGuard>,
    subscriptions: BTreeMap<u64, BackendSubscription<C>>,
    transactions: BTreeMap<OpenTransactionId, BackendTransaction>,
    streams: BTreeMap<u64, BackendStream<C>>,
    parked: VecDeque<ParkedBackendOp>,
    events: BackendSubSink,
}

impl<C: jazz::storage::SqlConnection + Send> BackendBridgeSession<C> {
    pub(super) fn release(self, db: &Db<C>) {
        for id in self.transactions.into_keys() {
            let _ = db.abandon_transaction_handle(id);
        }
        for stream in self.streams.into_values() {
            let _ = block_on(db.abort_streaming_value_upload(stream.upload));
        }
        for parked in self.parked {
            parked
                .reply
                .send(Err(BackendError::closed("Jazz backend bridge closed")));
        }
    }
}

fn waits_on_nodes(error: &Error) -> bool {
    error.reason == Some(jazz::db::Reason::MissingChunks)
}

fn waits_for_chunks(op: &BackendOp) -> bool {
    matches!(
        op,
        BackendOp::Query { .. }
            | BackendOp::Insert { .. }
            | BackendOp::Update { .. }
            | BackendOp::Upsert { .. }
            | BackendOp::Delete { .. }
            | BackendOp::Restore { .. }
            | BackendOp::UpdateLargeValues { .. }
            | BackendOp::PermissionAdvice { .. }
    )
}

fn parse_options_json(json: &str) -> Result<serde_json::Value, BackendError> {
    if json.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_str(json)
        .map_err(|error| BackendError::argument(format!("invalid options: {error}")))
}

fn streaming_mutation(mutation: &str) -> Result<StreamingMutationKind, BackendError> {
    match mutation {
        "insert" => Ok(StreamingMutationKind::Insert),
        "update" => Ok(StreamingMutationKind::Update),
        "upsert" => Ok(StreamingMutationKind::Upsert),
        _ => Err(BackendError::argument("unknown streaming mutation kind")),
    }
}

type StreamOpts = (Option<u64>, Option<BranchSelector>, Option<BranchViewBase>);

fn stream_options(options: &serde_json::Value) -> Result<StreamOpts, BackendError> {
    let field = |name: &str| options.get(name).filter(|value| !value.is_null()).cloned();
    let updated_at_ms =
        match field("updatedAtMs") {
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                BackendError::argument("updatedAtMs must be a nonnegative integer")
            })?),
            None => None,
        };
    let head = field("head")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| BackendError::argument(format!("invalid head: {error}")))?;
    let base = field("base")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| BackendError::argument(format!("invalid base: {error}")))?;
    if base.is_some() && head.is_none() {
        return Err(BackendError::argument("base requires head"));
    }
    Ok((updated_at_ms, head, base))
}

fn staged(
    tx: &mut BackendTransaction,
    row: RowUuid,
    write: Result<WriteHandle, Error>,
) -> Result<BackendReply, BackendError> {
    match write {
        Ok(_) => Ok(BackendReply::Written {
            row: *row.as_bytes(),
            seq: 0,
            tx_id: None,
        }),
        Err(error)
            if error.is_apply_time_rejection()
                || error.is_authorization_denied()
                || error.code == ErrorCode::TransactionConflict =>
        {
            tx.refused.get_or_insert(error);
            Ok(BackendReply::Written {
                row: *row.as_bytes(),
                seq: 0,
                tx_id: None,
            })
        }
        Err(error) => Err(BackendError::from_db(&error)),
    }
}

fn written<C: jazz::storage::SqlConnection + Send>(
    db: &Db<C>,
    write: Result<WriteHandle, Error>,
) -> Result<BackendReply, BackendError> {
    match write {
        Ok(write) => {
            let seq = write.mergeable_tx_id();
            Ok(BackendReply::Written {
                row: *write.row_uuid().as_bytes(),
                seq,
                tx_id: Some(db.committed_transaction_id(seq).to_string()),
            })
        }
        Err(error) => Err(BackendError::from_db(&error)),
    }
}

/// Resolve the effective auth for an operation inside an open transaction:
/// when the transaction is bound to a session or attribution, staged ops
/// inherit it (when `System`) or must repeat the same principal.
fn tx_auth(bound: &BackendAuth, op: &BackendAuth) -> Result<BackendAuth, BackendError> {
    match (bound, op) {
        (BackendAuth::System, op) => Ok(op.clone()),
        (bound, BackendAuth::System) => Ok(bound.clone()),
        (BackendAuth::Session { author: a, .. }, BackendAuth::Session { author: b, .. })
            if a == b =>
        {
            Ok(bound.clone())
        }
        (BackendAuth::Attribution { author: a }, BackendAuth::Attribution { author: b })
            if a == b =>
        {
            Ok(bound.clone())
        }
        _ => Err(BackendError::argument(
            "a staged operation's identity must match its open transaction's bound identity",
        )),
    }
}

fn resolve_tx<C: jazz::storage::SqlConnection + Send>(
    bridge: &BackendBridgeSession<C>,
    transaction: &Option<String>,
    op_auth: &BackendAuth,
) -> Result<(Option<OpenTransactionId>, BackendAuth), BackendError> {
    let Some(tx) = transaction else {
        return Ok((None, op_auth.clone()));
    };
    let id = open_transaction(tx).map_err(BackendError::from_host)?;
    let Some(open) = bridge.transactions.get(&id) else {
        return Err(BackendError::argument(format!(
            "transaction {tx} is not open in this bridge"
        )));
    };
    let effective = tx_auth(&open.auth, op_auth)?;
    Ok((Some(id), effective))
}

impl<C: jazz::storage::SqlConnection + Send> Owner<C> {
    #[cfg(all(test, feature = "native"))]
    pub(super) fn open_backend_transactions(&self) -> usize {
        self.backend_bridges
            .values()
            .map(|bridge| bridge.transactions.len())
            .sum()
    }

    pub(super) fn open_backend_bridge(
        &mut self,
        id: BackendBridgeId,
        bundle: BundleId,
        schema_hash: SchemaHash,
        events: BackendSubSink,
    ) -> Result<Arc<HashMap<String, String>>, String> {
        let version = self
            .catalogue
            .version_for_hash(&schema_hash)
            .ok_or_else(|| {
                "the backend's schema version is not admitted on this core".to_owned()
            })?;
        let Some(pinned) = block_on(self.db.pinned_view(version, Some(&bundle)))
            .map_err(|error| error.to_string())?
        else {
            return Err("the backend's bundle is not published on this core".to_owned());
        };
        let table_identities: HashMap<String, String> = block_on(pinned.table_names_by_identity())
            .map_err(|error| error.to_string())?
            .unwrap_or_default()
            .into_iter()
            .map(|(table_id, name)| (name, table_id.0.to_string()))
            .collect();
        let keyless = match block_on(self.db.host_get(DECLARATIONS, &schema_hash.0))
            .map_err(|error| error.to_string())?
        {
            Some(bytes) => {
                let entries = decode_stored(&bytes)?;
                Some(KeylessGuard { entries })
            }
            None => None,
        };
        self.backend_bridges.insert(
            id,
            BackendBridgeSession {
                bundle,
                version,
                keyless,
                subscriptions: BTreeMap::new(),
                transactions: BTreeMap::new(),
                streams: BTreeMap::new(),
                parked: VecDeque::new(),
                events,
            },
        );
        Ok(Arc::new(table_identities))
    }

    pub(super) fn close_backend_bridge(&mut self, id: BackendBridgeId) {
        if let Some(bridge) = self.backend_bridges.remove(&id) {
            bridge.release(&self.db);
        }
    }

    pub(super) fn backend_op(
        &mut self,
        id: BackendBridgeId,
        op: BackendOp,
        reply: BackendOpReply,
    ) -> bool {
        let Some(bridge) = self.backend_bridges.get_mut(&id) else {
            reply.send(Err(BackendError::closed("Jazz backend bridge is closed")));
            return false;
        };
        if !bridge.parked.is_empty() {
            bridge.parked.push_back(ParkedBackendOp {
                op,
                reply,
                ran_at: u64::MAX,
            });
            return false;
        }
        let op_needs_tick = backend_op_needs_tick(&op, bridge);
        let parked = self.run_backend_op(id, op, reply);
        op_needs_tick || parked
    }

    fn run_backend_op(
        &mut self,
        id: BackendBridgeId,
        op: BackendOp,
        reply: BackendOpReply,
    ) -> bool {
        let should_pump = self
            .backend_bridges
            .get(&id)
            .is_some_and(|bridge| backend_op_pumps_events(&op, bridge));
        let ran_at = self.db.chunk_fetches_answered();
        let mut missing = false;
        let outcome = self.serve_backend_op(id, &op, &mut missing);
        if missing
            && waits_for_chunks(&op)
            && self.db.awaiting_chunks()
            && let Some(bridge) = self.backend_bridges.get_mut(&id)
        {
            bridge
                .parked
                .push_front(ParkedBackendOp { op, reply, ran_at });
            return true;
        }
        // Pump local subscription deltas strictly before sending the reply so
        // callers sharing one FIFO sink observe subscription updates caused by
        // a commit before its write promise resolves.
        if should_pump && outcome.is_ok() {
            self.pump_backend();
        }
        reply.send(outcome);
        false
    }

    pub(super) fn retry_parked_backend(&mut self) {
        let answered = self.db.chunk_fetches_answered();
        let waiting: Vec<BackendBridgeId> = self
            .backend_bridges
            .iter()
            .filter(|(_, bridge)| {
                bridge
                    .parked
                    .front()
                    .is_some_and(|parked| parked.ran_at != answered)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            while let Some(bridge) = self.backend_bridges.get_mut(&id) {
                let Some(ParkedBackendOp { op, reply, .. }) = bridge.parked.pop_front() else {
                    break;
                };
                if self.run_backend_op(id, op, reply) {
                    break;
                }
            }
        }
    }

    pub(super) fn pump_backend(&mut self) {
        let mut closed_bridges = Vec::new();
        for (&bridge_id, bridge) in &mut self.backend_bridges {
            let mut ended = Vec::new();
            let mut receiver_gone = false;
            for (&sub_id, sub) in &mut bridge.subscriptions {
                while let Some(mut event) = sub.stream.try_next_event() {
                    if let Some(keyless) = &bridge.keyless {
                        keyless.strip_subscription_event(&sub.table, &mut event);
                    }
                    let (msg, last) = sub_event(sub_id, event);
                    if !bridge.events.send(msg) {
                        receiver_gone = true;
                        break;
                    }
                    if last {
                        ended.push(sub_id);
                        break;
                    }
                }
                if receiver_gone {
                    break;
                }
            }
            for sub_id in ended {
                bridge.subscriptions.remove(&sub_id);
            }
            if receiver_gone {
                closed_bridges.push(bridge_id);
            }
        }
        for bridge_id in closed_bridges {
            self.close_backend_bridge(bridge_id);
        }
    }

    fn serve_backend_op(
        &mut self,
        id: BackendBridgeId,
        op: &BackendOp,
        missing: &mut bool,
    ) -> Result<BackendReply, BackendError> {
        let (version, bundle) = {
            let bridge = self
                .backend_bridges
                .get(&id)
                .ok_or_else(|| BackendError::closed("Jazz backend bridge is closed"))?;
            (bridge.version, bridge.bundle)
        };
        if let BackendOp::Unsubscribe { subscription } = op {
            if let Some(bridge) = self.backend_bridges.get_mut(&id) {
                bridge.subscriptions.remove(subscription);
            }
            return Ok(BackendReply::Ok);
        }
        let db = block_on(self.db.pinned_view(version, Some(&bundle)))
            .map_err(|error| BackendError::from_db(&error))?
            .ok_or_else(|| BackendError {
                code: "SchemaNotDeployed".to_owned(),
                reason: Some("schema_version_not_deployed".to_owned()),
                message: "the backend's bundle is no longer deployed".to_owned(),
            })?;
        let db = if waits_for_chunks(op) {
            db.deferring_chunk_fetches()
        } else {
            db
        };
        let schema = self
            .catalogue
            .schemas
            .get(&version)
            .cloned()
            .unwrap_or_else(|| self.db.current_schema());
        let bridge = self
            .backend_bridges
            .get_mut(&id)
            .ok_or_else(|| BackendError::closed("Jazz backend bridge is closed"))?;
        execute_backend_op(&db, &schema, bridge, op, missing)
    }
}

fn sub_event(subscription: u64, event: SubscriptionEvent) -> (BackendSubEvent, bool) {
    match event_chunk(event) {
        Ok(EventChunk::Delta {
            delta,
            reset,
            coalesced,
            settled,
            tier,
            unreadable,
        }) => (
            BackendSubEvent::Delta {
                subscription,
                delta,
                reset,
                coalesced,
                settled,
                tier,
                unreadable,
            },
            false,
        ),
        Ok(EventChunk::Closed) => (BackendSubEvent::Closed { subscription }, true),
        Ok(EventChunk::Rejected { detail, code }) => (
            BackendSubEvent::Rejected {
                subscription,
                code: code.to_owned(),
                detail,
            },
            true,
        ),
        Err(error) => (
            BackendSubEvent::Rejected {
                subscription,
                code: "Argument".to_owned(),
                detail: format!("{error:?}"),
            },
            true,
        ),
    }
}

fn backend_op_pumps_events<C: jazz::storage::SqlConnection + Send>(
    op: &BackendOp,
    bridge: &BackendBridgeSession<C>,
) -> bool {
    !matches!(op, BackendOp::Unsubscribe { .. }) && backend_op_needs_tick(op, bridge)
}

fn backend_op_needs_tick<C: jazz::storage::SqlConnection + Send>(
    op: &BackendOp,
    bridge: &BackendBridgeSession<C>,
) -> bool {
    match op {
        BackendOp::Subscribe { .. } | BackendOp::Unsubscribe { .. } | BackendOp::Commit { .. } => {
            true
        }
        BackendOp::Insert { transaction, .. }
        | BackendOp::Update { transaction, .. }
        | BackendOp::Upsert { transaction, .. }
        | BackendOp::Delete { transaction, .. }
        | BackendOp::Restore { transaction, .. }
        | BackendOp::UpdateLargeValues { transaction, .. } => transaction.is_none(),
        BackendOp::FinishStream { stream } => bridge
            .streams
            .get(stream)
            .is_none_or(|open| open.transaction.is_none()),
        // Pure reads and transaction staging/rollback produce neither committed
        // writes nor subscription deltas; skipping Owner::tick preserves the
        // active savepoint overlay across staged writes and avoids idle ticks.
        BackendOp::Query { .. }
        | BackendOp::Begin { .. }
        | BackendOp::Rollback { .. }
        | BackendOp::CaptureSnapshot
        | BackendOp::BeginStream { .. }
        | BackendOp::StreamChunk { .. }
        | BackendOp::AbortStream { .. }
        | BackendOp::ExplainReadClauses { .. }
        | BackendOp::PermissionAdvice { .. } => false,
    }
}

fn bridge_tx<'a, C: jazz::storage::SqlConnection + Send>(
    bridge: &'a mut BackendBridgeSession<C>,
    transaction: &str,
) -> Result<(OpenTransactionId, &'a mut BackendTransaction), BackendError> {
    let id = open_transaction(transaction).map_err(BackendError::from_host)?;
    match bridge.transactions.get_mut(&id) {
        Some(open) => Ok((id, open)),
        None => Err(BackendError::argument(format!(
            "transaction {transaction} is not open in this bridge"
        ))),
    }
}

fn execute_backend_op<C: jazz::storage::SqlConnection + Send>(
    db: &Db<C>,
    schema: &JazzSchema,
    bridge: &mut BackendBridgeSession<C>,
    op: &BackendOp,
    missing: &mut bool,
) -> Result<BackendReply, BackendError> {
    let mut noted = |result: Result<WriteHandle, Error>| {
        if let Err(error) = &result {
            *missing |= waits_on_nodes(error);
        }
        result
    };
    match op {
        BackendOp::Unsubscribe { .. } => unreachable!("handled above"),
        BackendOp::Query {
            query,
            options_json,
            transaction,
            auth,
        } => {
            let opts =
                read_opts(&parse_options_json(options_json)?).map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            let decoded: Query = jazz::query::decode_client_query_postcard(query)
                .map_err(|error| BackendError::argument(format!("undecodable query: {error}")))?;
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_query(schema, &decoded)
                    .map_err(|error| BackendError::from_db(&error))?;
            }
            let table_name = decoded.table.clone();
            let read = block_on(db.all_serialized_query(
                query,
                opts,
                open,
                effective_auth.read_scope(),
                None,
            ));
            if let Err(error) = &read {
                *missing |= waits_on_nodes(error);
            }
            let mut result = read.map_err(|error| BackendError::from_db(&error))?;
            if let Some(keyless) = &bridge.keyless {
                match &mut result {
                    SerializedReadResult::Rows(rows) => keyless.strip_rows(&table_name, rows),
                    SerializedReadResult::Relation(snapshot) => {
                        keyless.strip_rows(&table_name, &mut snapshot.rows)
                    }
                }
            }
            let encoded = match result {
                SerializedReadResult::Rows(rows) => {
                    binding_codec::encode_rows(&rows).map(|rows| (rows, false))
                }
                SerializedReadResult::Relation(snapshot) => {
                    binding_codec::encode_relation_snapshot(&snapshot).map(|rows| (rows, true))
                }
            };
            let (rows, relation) = encoded
                .map_err(|error| BackendError::argument(format!("encode result: {error}")))?;
            Ok(BackendReply::Rows { rows, relation })
        }
        BackendOp::Subscribe {
            subscription,
            query,
            options_json,
            auth,
        } => {
            if bridge.subscriptions.contains_key(subscription) {
                return Err(BackendError::argument(
                    "a live query with this id is already open",
                ));
            }
            let opts =
                read_opts(&parse_options_json(options_json)?).map_err(BackendError::from_host)?;
            let decoded = jazz::query::decode_client_query_postcard(query)
                .map_err(|error| BackendError::argument(format!("undecodable query: {error}")))?;
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_query(schema, &decoded)
                    .map_err(|error| BackendError::from_db(&error))?;
            }
            let table = decoded.table.clone();
            let mut prepared = db
                .prepare_query(&decoded)
                .map_err(|error| BackendError::from_db(&error))?;
            let stream = match auth.read_scope() {
                Some((author, claims)) => {
                    prepared = prepared.with_identity_claims(author, claims);
                    block_on(db.subscribe_for_identity(&prepared, opts, author))
                }
                None => block_on(db.subscribe(&prepared, opts)),
            }
            .map_err(|error| BackendError::from_db(&error))?;
            bridge
                .subscriptions
                .insert(*subscription, BackendSubscription { table, stream });
            Ok(BackendReply::Ok)
        }
        BackendOp::Insert {
            table,
            cells,
            options_json,
            transaction,
            auth,
        } => {
            let cells = decode_cells(cells).map_err(BackendError::from_host)?;
            let mut options = insert_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_write_cells(table, &cells)
                    .map_err(|error| BackendError::from_db(&error))?;
            }
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let row = *options.row_id.get_or_insert_with(|| db.next_row_id());
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open).insert(table, cells, options).await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.insert(table, cells, options).await
                    }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::Update {
            table,
            row,
            patch,
            options_json,
            transaction,
            auth,
        } => {
            let row = RowUuid::from_bytes(*row);
            let patch = decode_cells(patch).map_err(BackendError::from_host)?;
            let mut options = update_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_write_cells(table, &patch)
                    .map_err(|error| BackendError::from_db(&error))?;
                if let Err(error) = keyless.check_space_immutability(db, open, table, row, &patch) {
                    *missing |= waits_on_nodes(&error);
                    return Err(BackendError::from_db(&error));
                }
            }
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open).update(table, row, patch, options).await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.update(table, row, patch, options).await
                    }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::Upsert {
            table,
            row,
            cells,
            options_json,
            transaction,
            auth,
        } => {
            let row = RowUuid::from_bytes(*row);
            let cells = decode_cells(cells).map_err(BackendError::from_host)?;
            let mut options = upsert_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_write_cells(table, &cells)
                    .map_err(|error| BackendError::from_db(&error))?;
                if let Err(error) = keyless.check_space_immutability(db, open, table, row, &cells) {
                    *missing |= waits_on_nodes(&error);
                    return Err(BackendError::from_db(&error));
                }
            }
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open).upsert(table, row, cells, options).await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.upsert(table, row, cells, options).await
                    }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::Delete {
            table,
            row,
            options_json,
            transaction,
            auth,
        } => {
            let row = RowUuid::from_bytes(*row);
            let mut options = delete_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open).delete(table, row, options).await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res =
                        block_on(db.with_scoped_claims(scoped, async || {
                            db.delete(table, row, options).await
                        }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::Restore {
            table,
            row,
            cells,
            options_json,
            transaction,
            auth,
        } => {
            let row = RowUuid::from_bytes(*row);
            let cells = cells
                .as_ref()
                .map(|bytes| decode_cells(bytes))
                .transpose()
                .map_err(BackendError::from_host)?;
            let mut options = restore_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            if let (Some(keyless), Some(cells)) = (&bridge.keyless, &cells) {
                keyless
                    .check_write_cells(table, cells)
                    .map_err(|error| BackendError::from_db(&error))?;
                if let Err(error) = keyless.check_space_immutability(db, open, table, row, cells) {
                    *missing |= waits_on_nodes(&error);
                    return Err(BackendError::from_db(&error));
                }
            }
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open).restore(table, row, cells, options).await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.restore(table, row, cells, options).await
                    }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::UpdateLargeValues {
            table,
            row,
            patch,
            mutations_json,
            options_json,
            transaction,
            auth,
        } => {
            let row = RowUuid::from_bytes(*row);
            let patch = decode_cells(patch).map_err(BackendError::from_host)?;
            let mutations: Vec<LargeValueUpdate> =
                serde_json::from_slice(mutations_json).map_err(|error| {
                    BackendError::argument(format!(
                        "invalid partial-value update descriptor: {error}"
                    ))
                })?;
            let mut options = update_options(&parse_options_json(options_json)?)
                .map_err(BackendError::from_host)?;
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            options.identity = effective_auth.write_identity();
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_large_value_updates(table, &patch, &mutations)
                    .map_err(|error| BackendError::from_db(&error))?;
                if let Err(error) = keyless.check_space_immutability(db, open, table, row, &patch) {
                    *missing |= waits_on_nodes(&error);
                    return Err(BackendError::from_db(&error));
                }
            }
            let scoped = effective_auth.scoped_claims();
            match open {
                Some(open) => {
                    let state = bridge
                        .transactions
                        .get_mut(&open)
                        .expect("validated by resolve_tx");
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.tx_ref(open)
                            .update_with_large_value_mutations(
                                table, row, patch, mutations, options,
                            )
                            .await
                    }));
                    staged(state, row, noted(res))
                }
                None => {
                    let res = block_on(db.with_scoped_claims(scoped, async || {
                        db.update_with_large_value_mutations(table, row, patch, mutations, options)
                            .await
                    }));
                    written(db, noted(res))
                }
            }
        }
        BackendOp::Begin {
            transaction,
            kind,
            auth,
        } => {
            let open = open_transaction(transaction).map_err(BackendError::from_host)?;
            if bridge.transactions.contains_key(&open) {
                return Err(BackendError::argument(format!(
                    "transaction {transaction} is already open in this bridge"
                )));
            }
            let kind = TransactionKind::parse(kind).map_err(BackendError::from_host)?;
            let serializable = matches!(kind, TransactionKind::Serializable);
            let begun = if serializable {
                block_on(db.begin_serializable(open))
            } else {
                block_on(db.begin_mergeable(open))
            };
            begun.map_err(|error| BackendError::from_db(&error))?;
            bridge.transactions.insert(
                open,
                BackendTransaction {
                    serializable,
                    auth: auth.clone(),
                    refused: None,
                },
            );
            Ok(BackendReply::Ok)
        }
        BackendOp::Commit { transaction } => {
            let open = bridge_tx(bridge, transaction)?.0;
            let state = bridge.transactions.remove(&open).expect("checked above");
            // Abort any unclosed streams attached to this transaction.
            let orphan_streams: Vec<u64> = bridge
                .streams
                .iter()
                .filter(|(_, s)| s.transaction == Some(open))
                .map(|(id, _)| *id)
                .collect();
            for stream_id in orphan_streams {
                if let Some(stream) = bridge.streams.remove(&stream_id) {
                    let _ = block_on(db.abort_streaming_value_upload(stream.upload));
                }
            }
            if let Some(error) = state.refused {
                let _ = db.abandon_transaction_handle(open);
                return Err(BackendError::from_db(&error));
            }
            let scoped = state.auth.scoped_claims();
            let receipt = block_on(db.with_scoped_claims(scoped, async || {
                if state.serializable {
                    db.commit_serializable_handle(open).await
                } else {
                    db.commit_mergeable_handle(open).await
                }
            }))
            .map_err(|error| BackendError::from_db(&error))?;
            Ok(BackendReply::Written {
                row: [0; 16],
                seq: receipt.0,
                tx_id: Some(db.committed_transaction_id(receipt.0).to_string()),
            })
        }
        BackendOp::Rollback { transaction } => {
            let open = bridge_tx(bridge, transaction)?.0;
            bridge.transactions.remove(&open);
            let orphan_streams: Vec<u64> = bridge
                .streams
                .iter()
                .filter(|(_, s)| s.transaction == Some(open))
                .map(|(id, _)| *id)
                .collect();
            for stream_id in orphan_streams {
                if let Some(stream) = bridge.streams.remove(&stream_id) {
                    let _ = block_on(db.abort_streaming_value_upload(stream.upload));
                }
            }
            db.abandon_transaction_handle(open)
                .map_err(|error| BackendError::from_db(&error))?;
            Ok(BackendReply::Ok)
        }
        BackendOp::CaptureSnapshot => {
            let snapshot =
                block_on(db.capture_snapshot()).map_err(|error| BackendError::from_db(&error))?;
            Ok(BackendReply::Snapshot {
                snapshot: snapshot.to_persisted().into_bytes(),
            })
        }
        BackendOp::BeginStream {
            stream,
            table,
            row,
            cells,
            column,
            mutation,
            options_json,
            transaction,
            auth,
        } => {
            if bridge.streams.contains_key(stream) {
                return Err(BackendError::argument(
                    "an upload with this id is already open",
                ));
            }
            let (open, effective_auth) = resolve_tx(bridge, transaction, auth)?;
            let mutation = streaming_mutation(mutation)?;
            let (updated_at_ms, head, base) = stream_options(&parse_options_json(options_json)?)?;
            let cells = decode_cells(cells).map_err(BackendError::from_host)?;
            let row_uuid = RowUuid::from_bytes(*row);
            if let Some(keyless) = &bridge.keyless {
                keyless
                    .check_stream(table, &cells, column)
                    .map_err(|error| BackendError::from_db(&error))?;
                if matches!(
                    mutation,
                    StreamingMutationKind::Update | StreamingMutationKind::Upsert
                ) {
                    keyless
                        .check_space_immutability(db, open, table, row_uuid, &cells)
                        .map_err(|error| BackendError::from_db(&error))?;
                }
            }
            let upload = db
                .begin_streaming_value_upload(table, &cells, column)
                .map_err(|error| BackendError::from_db(&error))?;
            bridge.streams.insert(
                *stream,
                BackendStream {
                    upload,
                    mutation,
                    table: table.clone(),
                    row: row_uuid,
                    cells,
                    column: column.clone(),
                    updated_at_ms,
                    head,
                    base,
                    transaction: open,
                    auth: effective_auth,
                },
            );
            Ok(BackendReply::Ok)
        }
        BackendOp::StreamChunk { stream, chunk } => {
            let Some(open) = bridge.streams.get_mut(stream) else {
                return Err(BackendError::argument("no upload with this id is open"));
            };
            if let Err(error) = block_on(db.push_streaming_value_upload(&mut open.upload, chunk)) {
                let open = bridge.streams.remove(stream).expect("checked above");
                let _ = block_on(db.abort_streaming_value_upload(open.upload));
                return Err(BackendError::from_db(&error));
            }
            Ok(BackendReply::Ok)
        }
        BackendOp::FinishStream { stream } => {
            let Some(open) = bridge.streams.remove(stream) else {
                return Err(BackendError::argument("no upload with this id is open"));
            };
            let scoped = open.auth.scoped_claims();
            let write_identity = open.auth.write_identity();
            if let Some(tx) = open.transaction {
                let Some(state) = bridge.transactions.get_mut(&tx) else {
                    let _ = block_on(db.abort_streaming_value_upload(open.upload));
                    return Err(BackendError::argument(
                        "the upload's transaction is no longer open",
                    ));
                };
                let write = block_on(db.with_scoped_claims(scoped, async || {
                    db.tx_ref(tx)
                        .finish_streaming_value_upload(
                            open.upload,
                            open.mutation,
                            &open.table,
                            open.row,
                            open.cells,
                            &open.column,
                            write_identity,
                            open.updated_at_ms,
                            open.head,
                            open.base,
                        )
                        .await
                }));
                return staged(state, open.row, write);
            }
            let write = block_on(db.with_scoped_claims(scoped, async || {
                db.finish_streaming_value_upload(
                    open.upload,
                    open.mutation,
                    &open.table,
                    open.row,
                    open.cells,
                    &open.column,
                    write_identity,
                    open.updated_at_ms,
                    open.head,
                    open.base,
                )
                .await
            }));
            written(db, write)
        }
        BackendOp::AbortStream { stream } => {
            let Some(open) = bridge.streams.remove(stream) else {
                return Err(BackendError::argument("no upload with this id is open"));
            };
            block_on(db.abort_streaming_value_upload(open.upload))
                .map_err(|error| BackendError::from_db(&error))?;
            Ok(BackendReply::Ok)
        }
        BackendOp::ExplainReadClauses {
            table,
            rows,
            author,
            claims,
        } => {
            let row_uuids: Vec<RowUuid> = rows.iter().copied().map(RowUuid::from_bytes).collect();
            let (clauses, found) =
                block_on(db.explain_read_clauses(table, &row_uuids, *author, claims.clone()))
                    .map_err(|error| BackendError::from_db(&error))?;
            Ok(BackendReply::Explained {
                clauses,
                rows: found
                    .into_iter()
                    .map(|(row, holds)| (*row.as_bytes(), holds))
                    .collect(),
            })
        }
        BackendOp::PermissionAdvice { action, auth } => {
            let proto_action = match action {
                BackendAdviceAction::Read { table, row } => PermissionAdviceAction::Read {
                    table: table.clone(),
                    row: RowUuid::from_bytes(*row),
                },
                BackendAdviceAction::Insert { table, cells } => {
                    let cells = decode_cells(cells).map_err(BackendError::from_host)?;
                    if let Some(keyless) = &bridge.keyless
                        && keyless.check_write_cells(table, &cells).is_err()
                    {
                        return Ok(BackendReply::Advice {
                            advice: advice_str(jazz::protocol::PermissionAdvice::Denied),
                        });
                    }
                    PermissionAdviceAction::Insert {
                        table: table.clone(),
                        cells,
                    }
                }
                BackendAdviceAction::Update { table, row, patch } => {
                    let patch = decode_cells(patch).map_err(BackendError::from_host)?;
                    if let Some(keyless) = &bridge.keyless
                        && keyless.check_write_cells(table, &patch).is_err()
                    {
                        return Ok(BackendReply::Advice {
                            advice: advice_str(jazz::protocol::PermissionAdvice::Denied),
                        });
                    }
                    PermissionAdviceAction::Update {
                        table: table.clone(),
                        row: RowUuid::from_bytes(*row),
                        patch,
                    }
                }
                BackendAdviceAction::Delete { table, row } => PermissionAdviceAction::Delete {
                    table: table.clone(),
                    row: RowUuid::from_bytes(*row),
                },
            };
            let identity = auth.read_identity();
            let claims = auth.scoped_claims().map(|(_, claims)| claims);
            let advised = block_on(db.advise_for_view(identity, claims, proto_action));
            match advised {
                Ok(advice) => Ok(BackendReply::Advice {
                    advice: advice_str(advice),
                }),
                Err(error) => {
                    *missing |= waits_on_nodes(&error);
                    if *missing {
                        Err(BackendError::from_db(&error))
                    } else {
                        Ok(BackendReply::Advice {
                            advice: advice_str(jazz::protocol::PermissionAdvice::Unknown),
                        })
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AppStore, NodeRole};
    use jazz::catalogue::{CatalogueChange, CataloguePut, Permissions, bundle_id};
    use jazz::records::{OwnedRecord, RecordDescriptor, ValueType};
    use jazz::tools::public_schema::{
        CmpOp, ColumnType, PolicyExpr, PolicyValue, Schema as PublicSchema, TablePolicies,
    };
    use jazz::tools::{SchemaBuilder, TableSchemaBuilder};

    fn provider_claim(name: &str) -> String {
        format!("\0claims:{name}")
    }

    fn org_claim(value: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([(provider_claim("org"), Value::String(value.to_owned()))])
    }

    fn notes_schema() -> (PublicSchema, SchemaHash, Permissions) {
        let policy = PolicyExpr::And(vec![
            PolicyExpr::Cmp {
                column: "owner".to_owned(),
                op: CmpOp::Eq,
                value: PolicyValue::SessionRef(vec!["identity".to_owned(), "subject".to_owned()]),
            },
            PolicyExpr::Cmp {
                column: "org".to_owned(),
                op: CmpOp::Eq,
                value: PolicyValue::SessionRef(vec!["claims".to_owned(), "org".to_owned()]),
            },
        ]);
        let policies = TablePolicies::new()
            .with_select(policy.clone())
            .with_insert(policy.clone())
            .with_update(Some(policy.clone()), policy.clone())
            .with_delete(policy);
        let builder = SchemaBuilder::new().table(
            TableSchemaBuilder::new("notes")
                .column("owner", ColumnType::Text)
                .column("org", ColumnType::Text)
                .column("body", ColumnType::Text)
                .policies(policies.clone()),
        );
        let hash = builder.hash();
        let perms = BTreeMap::from([(jazz::tools::TableName::from("notes"), policies)]);
        (builder.build(), hash, perms)
    }

    async fn open_notes_bridge() -> (
        AppStore,
        BackendBridgeHandle,
        tokio_mpsc::UnboundedReceiver<BackendSubEvent>,
    ) {
        let (public, schema_hash, perms) = notes_schema();
        let bundle = bundle_id(&schema_hash, &perms).expect("bundle id");
        let compiled = JazzSchema::new(&public).expect("compile schema");
        let store = AppStore::memory().expect("memory store");
        let runtime = store
            .start_runtime(compiled, NodeRole::Core, false)
            .expect("start runtime");
        let change = CatalogueChange {
            put: CataloguePut {
                schemas: vec![(public, 1)],
                bundles: vec![(schema_hash, perms, 1)],
                ..Default::default()
            },
            ..Default::default()
        };
        runtime
            .apply_catalogue(change, Some(bundle))
            .await
            .expect("apply catalogue");
        let (bridge, events) = runtime
            .open_backend_bridge(bundle, schema_hash)
            .await
            .expect("open bridge");
        (store, bridge, events)
    }

    fn encode_cells(cells: &[(&str, Value)]) -> Vec<u8> {
        let descriptor =
            RecordDescriptor::new(cells.iter().map(|(name, _)| (*name, ValueType::String)));
        let values: Vec<Value> = cells.iter().map(|(_, value)| value.clone()).collect();
        let raw = descriptor.create(&values).expect("pack record");
        let record = OwnedRecord::new(raw, descriptor);
        binding_codec::encode_named_cells(&record).expect("encode named cells")
    }

    fn notes_query_bytes() -> Vec<u8> {
        postcard::to_allocvec(&Query::from("notes")).expect("encode query")
    }

    #[derive(serde::Deserialize)]
    enum DecodedName {
        StoredColumn { _id: u64, _output_name: String },
        ResultField { _name: String },
        HiddenMetadata { _name: String },
    }
    #[derive(serde::Deserialize)]
    struct DecodedRow {
        _row_id: RowUuid,
        _deleted: bool,
        _raw: Vec<u8>,
    }
    #[derive(serde::Deserialize)]
    struct DecodedBatch {
        _table: String,
        _descriptor: Vec<(DecodedName, ValueType)>,
        rows: Vec<DecodedRow>,
    }

    fn decode_row_count(reply: BackendReply) -> usize {
        let BackendReply::Rows { rows, relation } = reply else {
            panic!("expected Rows reply, got {reply:?}");
        };
        assert!(!relation);
        let batches: Vec<DecodedBatch> = postcard::from_bytes(&rows).expect("decode batches");
        batches.into_iter().map(|batch| batch.rows.len()).sum()
    }

    fn row_id_from(reply: BackendReply) -> [u8; 16] {
        let BackendReply::Written { row, .. } = reply else {
            panic!("expected Written reply, got {reply:?}");
        };
        row
    }

    /// Alice issues concurrent requests carrying different `org` claims on the
    /// same bridge (`acme` vs `beta`). Every read, write, advice, and
    /// `explain_read_clauses` call observes only its own scoped claims, and
    /// leaves no residual claims behind for subsequent calls.
    #[tokio::test]
    async fn bridge_isolates_concurrent_session_claims_and_enforces_policies() {
        let (store, bridge, _events) = open_notes_bridge().await;
        let alice = AuthorSubject::authenticated("https://auth.example", "alice").unwrap();
        let alice_sub = Value::String(alice.principal_parts().1);
        let acme_claims = org_claim("acme");
        let beta_claims = org_claim("beta");
        let alice_acme = BackendAuth::Session {
            author: alice,
            claims: acme_claims.clone(),
        };
        let alice_beta = BackendAuth::Session {
            author: alice,
            claims: beta_claims.clone(),
        };

        let acme_cells = encode_cells(&[
            ("owner", alice_sub.clone()),
            ("org", Value::String("acme".to_owned())),
            ("body", Value::String("for acme".to_owned())),
        ]);
        let beta_cells = encode_cells(&[
            ("owner", alice_sub),
            ("org", Value::String("beta".to_owned())),
            ("body", Value::String("for beta".to_owned())),
        ]);

        // Enqueue both inserts back-to-back with different claims; each matches its own org.
        let r1 = bridge.enqueue(BackendOp::Insert {
            table: "notes".to_owned(),
            cells: acme_cells,
            options_json: "{}".to_owned(),
            transaction: None,
            auth: alice_acme.clone(),
        });
        let r2 = bridge.enqueue(BackendOp::Insert {
            table: "notes".to_owned(),
            cells: beta_cells.clone(),
            options_json: "{}".to_owned(),
            transaction: None,
            auth: alice_beta.clone(),
        });
        // Cross-org insert must be rejected with authorization_denied.
        let r_denied = bridge.enqueue(BackendOp::Insert {
            table: "notes".to_owned(),
            cells: beta_cells,
            options_json: "{}".to_owned(),
            transaction: None,
            auth: alice_acme.clone(),
        });
        let acme_row = row_id_from(r1.await.unwrap().expect("acme insert ok"));
        let beta_row = row_id_from(r2.await.unwrap().expect("beta insert ok"));
        let denied = r_denied
            .await
            .unwrap()
            .expect_err("cross-org insert refused");
        assert_eq!(denied.code, "write_rejected");
        assert_eq!(denied.reason.as_deref(), Some("authorization_denied"));

        // Each scoped read sees exactly its own org's row; no-claims sees 0; system sees 2.
        let q = notes_query_bytes();
        let read_acme = bridge.enqueue(BackendOp::Query {
            query: q.clone(),
            options_json: "{}".to_owned(),
            transaction: None,
            auth: alice_acme.clone(),
        });
        let read_beta = bridge.enqueue(BackendOp::Query {
            query: q.clone(),
            options_json: "{}".to_owned(),
            transaction: None,
            auth: alice_beta.clone(),
        });
        let read_empty = bridge.enqueue(BackendOp::Query {
            query: q.clone(),
            options_json: "{}".to_owned(),
            transaction: None,
            auth: BackendAuth::Session {
                author: alice,
                claims: BTreeMap::new(),
            },
        });
        let read_system = bridge.enqueue(BackendOp::Query {
            query: q,
            options_json: "{}".to_owned(),
            transaction: None,
            auth: BackendAuth::System,
        });
        assert_eq!(decode_row_count(read_acme.await.unwrap().unwrap()), 1);
        assert_eq!(decode_row_count(read_beta.await.unwrap().unwrap()), 1);
        assert_eq!(decode_row_count(read_empty.await.unwrap().unwrap()), 0);
        assert_eq!(decode_row_count(read_system.await.unwrap().unwrap()), 2);

        // Advice & explain_read_clauses observe the exact per-op claims too.
        let advice_allow = bridge
            .enqueue(BackendOp::PermissionAdvice {
                action: BackendAdviceAction::Read {
                    table: "notes".to_owned(),
                    row: acme_row,
                },
                auth: alice_acme,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            advice_allow,
            BackendReply::Advice { advice: "allowed" }
        ));
        let advice_deny = bridge
            .enqueue(BackendOp::PermissionAdvice {
                action: BackendAdviceAction::Read {
                    table: "notes".to_owned(),
                    row: acme_row,
                },
                auth: alice_beta,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            advice_deny,
            BackendReply::Advice { advice: "denied" }
        ));

        let explained = bridge
            .enqueue(BackendOp::ExplainReadClauses {
                table: "notes".to_owned(),
                rows: vec![acme_row, beta_row],
                author: alice,
                claims: acme_claims,
            })
            .await
            .unwrap()
            .unwrap();
        let BackendReply::Explained { clauses, rows } = explained else {
            panic!("expected Explained");
        };
        assert_eq!(clauses, 1);
        assert_eq!(rows, vec![(acme_row, vec![true]), (beta_row, vec![false])]);

        bridge.close_async().await.unwrap();
        store.close().unwrap();
    }

    /// Closing a bridge with an open uncommitted transaction unconditionally
    /// rolls it back so no staged row leaks and `Owner::assert_holds_nothing`
    /// succeeds on shutdown; serializable read-set conflicts reject with
    /// `transaction_conflict`.
    #[tokio::test]
    async fn bridge_rolls_back_open_transactions_on_close_and_detects_serializable_conflicts() {
        let (store, bridge, _events) = open_notes_bridge().await;
        let alice = AuthorSubject::authenticated("https://auth.example", "alice").unwrap();
        let alice_sub = Value::String(alice.principal_parts().1);
        let cells = encode_cells(&[
            ("owner", alice_sub.clone()),
            ("org", Value::String("acme".to_owned())),
            ("body", Value::String("v1".to_owned())),
        ]);
        let row_id = row_id_from(
            bridge
                .enqueue(BackendOp::Insert {
                    table: "notes".to_owned(),
                    cells,
                    options_json: "{}".to_owned(),
                    transaction: None,
                    auth: BackendAuth::System,
                })
                .await
                .unwrap()
                .unwrap(),
        );

        // Start a serializable tx that reads `notes`, then mutate `notes` outside the tx.
        let tx_conflict = "11111111111111111111111111111111".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx_conflict.clone(),
                kind: "serializable".to_owned(),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        bridge
            .enqueue(BackendOp::Query {
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                transaction: Some(tx_conflict.clone()),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        bridge
            .enqueue(BackendOp::Update {
                table: "notes".to_owned(),
                row: row_id,
                patch: encode_cells(&[("body", Value::String("concurrent".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        bridge
            .enqueue(BackendOp::Update {
                table: "notes".to_owned(),
                row: row_id,
                patch: encode_cells(&[("body", Value::String("stale".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_conflict.clone()),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        let conflict = bridge
            .enqueue(BackendOp::Commit {
                transaction: tx_conflict,
            })
            .await
            .unwrap()
            .expect_err("serializable tx should conflict");
        assert_eq!(conflict.code, "transaction_conflict");

        // Open a second transaction, stage an insert, and close the bridge without committing.
        let tx_abandoned = "22222222222222222222222222222222".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx_abandoned.clone(),
                kind: "mergeable".to_owned(),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        bridge
            .enqueue(BackendOp::Insert {
                table: "notes".to_owned(),
                cells: encode_cells(&[
                    ("owner", alice_sub),
                    ("org", Value::String("acme".to_owned())),
                    ("body", Value::String("uncommitted".to_owned())),
                ]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_abandoned),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();

        bridge.close_async().await.unwrap();
        // Store close runs Owner::assert_holds_nothing() in tests, proving zero leaked tx/sub state.
        store.close().unwrap();
    }

    /// A bridge caches immutable table identities synchronously at open time
    /// and pumps live subscription initial + incremental deltas on writes.
    #[tokio::test]
    async fn bridge_pumps_live_subscriptions_and_exposes_sync_table_identity() {
        let (store, bridge, mut events) = open_notes_bridge().await;
        assert!(bridge.table_identity("notes").is_some());
        assert!(bridge.table_identity("nonexistent").is_none());

        bridge
            .enqueue(BackendOp::Subscribe {
                subscription: 1,
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();

        // Initial reset delta arrives.
        let initial = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("initial delta timeout")
            .expect("initial delta");
        assert!(matches!(
            initial,
            BackendSubEvent::Delta {
                subscription: 1,
                reset: true,
                ..
            }
        ));

        // Write triggers Owner::tick() fanout and delivers incremental delta.
        let alice = AuthorSubject::authenticated("https://auth.example", "alice").unwrap();
        bridge
            .enqueue(BackendOp::Insert {
                table: "notes".to_owned(),
                cells: encode_cells(&[
                    ("owner", Value::String(alice.principal_parts().1)),
                    ("org", Value::String("acme".to_owned())),
                    ("body", Value::String("live".to_owned())),
                ]),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();

        let update = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("live delta timeout")
            .expect("live delta");
        assert!(matches!(
            update,
            BackendSubEvent::Delta {
                subscription: 1,
                reset: false,
                ..
            }
        ));

        bridge
            .enqueue(BackendOp::Unsubscribe { subscription: 1 })
            .await
            .unwrap()
            .unwrap();
        bridge.close_async().await.unwrap();
        store.close().unwrap();
    }

    /// Committed writes and transactions return canonical 32-hex `TransactionId`s
    /// (matching `history.$transactionId`), staged `AuthorizationDenied` refusals
    /// defer to commit instead of throwing raw `write_rejected` during staging,
    /// and a transaction's bound identity applies to staged ops that omit auth.
    #[tokio::test]
    async fn bridge_returns_canonical_tx_id_defers_staged_auth_denial_and_binds_tx_auth() {
        let (store, bridge, _events) = open_notes_bridge().await;
        let alice = AuthorSubject::authenticated("https://auth.example", "alice").unwrap();
        let bob = AuthorSubject::authenticated("https://auth.example", "bob").unwrap();
        let alice_auth = BackendAuth::Session {
            author: alice,
            claims: org_claim("acme"),
        };
        let bob_auth = BackendAuth::Session {
            author: bob,
            claims: org_claim("acme"),
        };

        // 1. Standalone insert returns canonical 32-hex TransactionId.
        let inserted = bridge
            .enqueue(BackendOp::Insert {
                table: "notes".to_owned(),
                cells: encode_cells(&[
                    ("owner", Value::String(alice.principal_parts().1)),
                    ("org", Value::String("acme".to_owned())),
                    ("body", Value::String("v1".to_owned())),
                ]),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: alice_auth.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        let (row_id, insert_tx_id) = match inserted {
            BackendReply::Written {
                row,
                seq,
                tx_id: Some(tx_id),
            } => {
                assert!(seq > 0);
                assert_eq!(tx_id.len(), 32);
                assert!(tx_id.bytes().all(|b| b.is_ascii_hexdigit()));
                (row, tx_id)
            }
            other => panic!("expected Written with tx_id, got {other:?}"),
        };

        // 2. Serializable transaction bound to Bob inherits Bob's identity on staged
        //    ops with System auth, defers AuthorizationDenied until commit, and
        //    rejects commit with authorization_denied.
        let tx_denied = "33333333333333333333333333333333".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx_denied.clone(),
                kind: "serializable".to_owned(),
                auth: bob_auth.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        let staged_reply = bridge
            .enqueue(BackendOp::Update {
                table: "notes".to_owned(),
                row: row_id,
                patch: encode_cells(&[("body", Value::String("forbidden".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_denied.clone()),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .expect("staged authorization denial must defer to commit");
        assert!(matches!(
            staged_reply,
            BackendReply::Written {
                seq: 0,
                tx_id: None,
                ..
            }
        ));
        let commit_err = bridge
            .enqueue(BackendOp::Commit {
                transaction: tx_denied,
            })
            .await
            .unwrap()
            .expect_err("commit must fail with authorization_denied");
        assert_eq!(commit_err.code, "write_rejected");
        assert_eq!(commit_err.reason.as_deref(), Some("authorization_denied"));

        // 3. Mismatched explicit principal inside a bound transaction is refused.
        let tx_mismatch = "44444444444444444444444444444444".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx_mismatch.clone(),
                kind: "mergeable".to_owned(),
                auth: alice_auth.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        let mismatch = bridge
            .enqueue(BackendOp::Update {
                table: "notes".to_owned(),
                row: row_id,
                patch: encode_cells(&[("body", Value::String("wrong-user".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_mismatch.clone()),
                auth: bob_auth,
            })
            .await
            .unwrap()
            .expect_err("mismatched principal must be refused");
        assert_eq!(mismatch.code, "Argument");
        bridge
            .enqueue(BackendOp::Rollback {
                transaction: tx_mismatch,
            })
            .await
            .unwrap()
            .unwrap();

        // 4. Allowed transaction commit returns a distinct canonical 32-hex TransactionId.
        let tx_ok = "55555555555555555555555555555555".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx_ok.clone(),
                kind: "mergeable".to_owned(),
                auth: alice_auth.clone(),
            })
            .await
            .unwrap()
            .unwrap();
        bridge
            .enqueue(BackendOp::Update {
                table: "notes".to_owned(),
                row: row_id,
                patch: encode_cells(&[("body", Value::String("v2".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_ok.clone()),
                auth: alice_auth,
            })
            .await
            .unwrap()
            .unwrap();
        let committed = bridge
            .enqueue(BackendOp::Commit { transaction: tx_ok })
            .await
            .unwrap()
            .unwrap();
        match committed {
            BackendReply::Written {
                seq,
                tx_id: Some(tx_id),
                ..
            } => {
                assert!(seq > 0);
                assert_eq!(tx_id.len(), 32);
                assert_ne!(tx_id, insert_tx_id);
            }
            other => panic!("expected Written with tx_id, got {other:?}"),
        }

        bridge.close_async().await.unwrap();
        store.close().unwrap();
    }

    /// Staging many writes (interleaved with in-transaction reads) through the
    /// embedded backend bridge keeps the transaction's SQLite savepoint overlay
    /// applied across every stage (zero O(N^2) overlay replays), and read-only
    /// bridge queries do not trigger redundant `Owner::tick` runs.
    #[tokio::test]
    async fn bridge_preserves_transaction_overlay_across_staged_writes_and_skips_read_ticks() {
        let (store, bridge, _events) = open_notes_bridge().await;
        let alice = AuthorSubject::authenticated("https://auth.example", "alice").unwrap();
        let alice_sub = Value::String(alice.principal_parts().1);

        let tx = "66666666666666666666666666666666".to_owned();
        bridge
            .enqueue(BackendOp::Begin {
                transaction: tx.clone(),
                kind: "mergeable".to_owned(),
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();

        // Stage 100 inserts with periodic in-transaction reads: Db::pinned_view
        // (cached bundle) and StoreLoop (needs_tick = false for staged ops)
        // must preserve the active savepoint overlay with zero replays.
        for i in 0..100usize {
            bridge
                .enqueue(BackendOp::Insert {
                    table: "notes".to_owned(),
                    cells: encode_cells(&[
                        ("owner", alice_sub.clone()),
                        ("org", Value::String("acme".to_owned())),
                        ("body", Value::String(format!("row-{i}"))),
                    ]),
                    options_json: "{}".to_owned(),
                    transaction: Some(tx.clone()),
                    auth: BackendAuth::System,
                })
                .await
                .unwrap()
                .unwrap();
            if i % 25 == 24 {
                let visible = bridge
                    .enqueue(BackendOp::Query {
                        query: notes_query_bytes(),
                        options_json: "{}".to_owned(),
                        transaction: Some(tx.clone()),
                        auth: BackendAuth::System,
                    })
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(decode_row_count(visible), i + 1);
            }
        }

        // Verify zero overlay replays occurred across all 100 staged writes + 4 tx reads.
        let (replays_tx, replays_rx) = oneshot::channel();
        bridge
            .runtime
            .dispatch(Job::Test(Box::new(move |owner| {
                let _ = replays_tx.send(owner.db.overlay_replays_for_test());
            })))
            .unwrap();
        assert_eq!(
            replays_rx.await.unwrap(),
            0,
            "cached pinned_view and staged BackendOps must not settle the overlay"
        );

        bridge
            .enqueue(BackendOp::Commit { transaction: tx })
            .await
            .unwrap()
            .unwrap();

        // Fence behind the Commit's own post-slice Owner::tick via one query, then
        // verify 10 subsequent read-only queries trigger zero additional ticks.
        let first = bridge
            .enqueue(BackendOp::Query {
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decode_row_count(first), 100);

        let ticks_before = store.inner.ticks.load(Ordering::Relaxed);
        for _ in 0..10 {
            let reply = bridge
                .enqueue(BackendOp::Query {
                    query: notes_query_bytes(),
                    options_json: "{}".to_owned(),
                    transaction: None,
                    auth: BackendAuth::System,
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(decode_row_count(reply), 100);
        }
        assert_eq!(
            store.inner.ticks.load(Ordering::Relaxed),
            ticks_before,
            "read-only BackendOp::Query calls should not trigger Owner::tick"
        );

        bridge.close_async().await.unwrap();
        store.close().unwrap();
    }

    /// `enqueue_with` invokes the reply callback directly from the store thread
    /// without a Tokio oneshot hop, and delivers a `Closed` error if called
    /// after bridge closure.
    #[tokio::test]
    async fn bridge_enqueue_with_delivers_replies_and_closed_error_after_close() {
        let (store, bridge, _events) = open_notes_bridge().await;
        let (tx, rx) = std::sync::mpsc::channel();
        bridge.enqueue_with(
            BackendOp::Query {
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            },
            move |outcome| {
                let _ = tx.send(outcome);
            },
        );
        let reply = rx.recv().unwrap().expect("direct query reply");
        assert_eq!(decode_row_count(reply), 0);

        bridge.close_async().await.unwrap();

        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        bridge.enqueue_with(
            BackendOp::Query {
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            },
            move |outcome| {
                let _ = closed_tx.send(outcome);
            },
        );
        let err = closed_rx
            .recv()
            .unwrap()
            .expect_err("op after close must report Closed");
        assert_eq!(err.code, "Closed");
        store.close().unwrap();
    }

    /// Subscription deltas caused by a subscribe, direct insert, or committed
    /// transaction are pushed to the bridge's direct event sink strictly before
    /// the corresponding op reply callback fires on the store thread.
    #[tokio::test]
    async fn bridge_pumps_subscription_deltas_before_write_replies() {
        let (public, schema_hash, perms) = notes_schema();
        let bundle = bundle_id(&schema_hash, &perms).expect("bundle id");
        let compiled = JazzSchema::new(&public).expect("compile schema");
        let store = AppStore::memory().expect("memory store");
        let runtime = store
            .start_runtime(compiled, NodeRole::Core, false)
            .expect("start runtime");
        let change = CatalogueChange {
            put: CataloguePut {
                schemas: vec![(public, 1)],
                bundles: vec![(schema_hash, perms, 1)],
                ..Default::default()
            },
            ..Default::default()
        };
        runtime
            .apply_catalogue(change, Some(bundle))
            .await
            .expect("apply catalogue");

        let trace = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let event_trace = Arc::clone(&trace);
        let bridge = runtime
            .open_backend_bridge_with_sink(
                bundle,
                schema_hash,
                Arc::new(move |event| {
                    if let BackendSubEvent::Delta { .. } = event {
                        event_trace.lock().unwrap().push("event:delta");
                    }
                    true
                }),
            )
            .await
            .expect("open bridge with sink");

        let run_sync = |op: BackendOp, label: &'static str| {
            let (tx, rx) = std::sync::mpsc::channel();
            let reply_trace = Arc::clone(&trace);
            bridge.enqueue_with(op, move |outcome| {
                reply_trace.lock().unwrap().push(label);
                let _ = tx.send(outcome);
            });
            rx.recv().unwrap().expect(label)
        };

        // 1. Subscribe emits initial snapshot delta before subscribe reply.
        run_sync(
            BackendOp::Subscribe {
                subscription: 1,
                query: notes_query_bytes(),
                options_json: "{}".to_owned(),
                auth: BackendAuth::System,
            },
            "reply:subscribe",
        );

        // 2. Non-tx insert emits delta before insert reply.
        let inserted = run_sync(
            BackendOp::Insert {
                table: "notes".to_owned(),
                cells: encode_cells(&[
                    ("owner", Value::String("alice".to_owned())),
                    ("org", Value::String("acme".to_owned())),
                    ("body", Value::String("first".to_owned())),
                ]),
                options_json: "{}".to_owned(),
                transaction: None,
                auth: BackendAuth::System,
            },
            "reply:insert",
        );
        let row = match inserted {
            BackendReply::Written { row, .. } => row,
            other => panic!("expected Written, got {other:?}"),
        };

        // 3. Transaction stages an update without firing a delta, then Commit
        //    emits the delta strictly before commit reply.
        let tx_id = "22222222222222222222222222222222".to_owned();
        run_sync(
            BackendOp::Begin {
                transaction: tx_id.clone(),
                kind: "mergeable".to_owned(),
                auth: BackendAuth::System,
            },
            "reply:begin",
        );
        run_sync(
            BackendOp::Update {
                table: "notes".to_owned(),
                row,
                patch: encode_cells(&[("body", Value::String("updated".to_owned()))]),
                options_json: "{}".to_owned(),
                transaction: Some(tx_id.clone()),
                auth: BackendAuth::System,
            },
            "reply:staged_update",
        );
        run_sync(BackendOp::Commit { transaction: tx_id }, "reply:commit");

        assert_eq!(
            *trace.lock().unwrap(),
            vec![
                "event:delta",
                "reply:subscribe",
                "event:delta",
                "reply:insert",
                "reply:begin",
                "reply:staged_update",
                "event:delta",
                "reply:commit",
            ],
            "subscription deltas must always precede the reply of the op that produced them"
        );

        bridge.close_async().await.unwrap();
        store.close().unwrap();
    }
}
