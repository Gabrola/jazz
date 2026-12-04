//! `JazzCore`: a Jazz core served by the host's own HTTP server.
//!
//! The JavaScript handler (`createJazz` in jazz-tools) passes requests to
//! [`JazzCore::handle`] and each socket it upgraded to
//! [`JazzCore::open_socket`]. Nothing listens on a port.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jazz::ids::AuthorSubject;
use jazz::tools::AppId;
use jazz_server::{
    AuthConfig, BackendAdviceAction, BackendAuth, BackendBridgeHandle, BackendError, BackendOp,
    BackendReply, BackendSubEvent, BlobStore, EmbeddedOutgoing, EmbeddedServer, ServerBuilder,
    StorageBackend,
};
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JazzCoreOpenOptions {
    backend_secret: String,
    admin_secret: String,
    telemetry_collector_url: Option<String>,
    storage: CoreStorage,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum CoreStorage {
    Memory {
        app_id: String,
    },
    Sqlite {
        path: PathBuf,
        app_id: Option<String>,
        blobs: jazz_server::BlobDestination,
    },
}

#[napi(object)]
pub struct JazzCoreResponse {
    pub status: u32,
    pub headers: Vec<Vec<String>>,
    pub body: Buffer,
}

#[napi(object)]
pub struct JazzCoreSocketEvent {
    /// `"message"` or `"close"`.
    pub kind: String,
    pub data: Option<Uint8Array>,
    pub code: Option<u32>,
    pub reason: Option<String>,
}

#[napi]
pub struct JazzCore {
    server: Arc<EmbeddedServer>,
    /// The OS lock on `<dataDir>/jazz.lock`, held while the core is open.
    /// The kernel drops it when the process exits, however it exits.
    dir_lock: Mutex<Option<std::fs::File>>,
    app_id: String,
    /// What the backend signs agent tokens with, beside a persistent store.
    token_secret: Option<String>,
}

#[napi]
impl JazzCore {
    /// Open the core's storage and serve it in this process.
    #[napi(
        factory,
        ts_args_type = r#"options: { backendSecret: string; adminSecret: string; telemetryCollectorUrl?: string; storage: { kind: "memory"; appId: string } | { kind: "sqlite"; path: string; appId?: string; blobs: { kind: "sqlite" } | { kind: "files"; dir?: string } | { kind: "s3"; bucket?: string; region?: string; endpoint?: string; prefix?: string; credentials?: { accessKeyId: string; secretAccessKey: string; sessionToken?: string } } | { kind: "vercel-blob"; storeId?: string; prefix?: string; credentials?: { readWriteToken: string } } } }"#,
        ts_return_type = "Promise<JazzCore>"
    )]
    pub async fn open(options: serde_json::Value) -> napi::Result<Self> {
        let opts: JazzCoreOpenOptions = serde_json::from_value(options).map_err(|error| {
            napi::Error::from_reason(format!("Invalid JazzCore options: {error}"))
        })?;
        crate::init_jazz_server_telemetry(opts.telemetry_collector_url.as_deref());
        let auth_config = AuthConfig {
            backend_secret: Some(opts.backend_secret),
            admin_secret: Some(opts.admin_secret),
            ..Default::default()
        };
        let mut dir_lock = None;
        let mut token_secret = None;
        let (storage, app_id_text, blobs) = match opts.storage {
            CoreStorage::Memory { app_id } => (StorageBackend::InMemory, app_id, BlobStore::Sqlite),
            CoreStorage::Sqlite {
                path,
                app_id,
                blobs,
            } => {
                let blobs = blobs.resolve(None).map_err(napi::Error::from_reason)?;
                dir_lock = Some(lock_data_dir(&path)?);
                let identity = jazz_server::open_store_identity(
                    &path,
                    jazz_server::IdentityOpen::Embedded {
                        app_id: app_id.as_deref(),
                    },
                )
                .map_err(|error| napi::Error::from_reason(format!("JazzCore: {error}")))?;
                token_secret = identity.token_secret;
                (StorageBackend::Persistent { path }, identity.app_id, blobs)
            }
        };
        let app_id = AppId::from_text(&app_id_text);
        let built = ServerBuilder::new(app_id)
            .with_auth_config(auth_config)
            .with_storage(storage)
            .with_blob_store(blobs)
            .build()
            .await
            .map_err(napi::Error::from_reason)?;
        Ok(Self {
            server: Arc::new(EmbeddedServer::new(built)),
            dir_lock: Mutex::new(dir_lock),
            app_id: app_id_text,
            token_secret,
        })
    }

    /// The app this core serves: the one its store keeps, or the one it was
    /// opened with in memory.
    #[napi(getter)]
    pub fn app_id(&self) -> String {
        self.app_id.clone()
    }

    /// The secret a backend signs agent tokens with, kept in
    /// `<dataDir>/inspect-token-secret` (`null` in memory).
    #[napi(getter)]
    pub fn token_secret(&self) -> Option<String> {
        self.token_secret.clone()
    }

    /// Route one HTTP request. `url` is the path and query, as the core's
    /// router sees them (`/apps/<appId>/...` or `/health`).
    #[napi]
    pub async fn handle(
        &self,
        method: String,
        url: String,
        headers: Vec<Vec<String>>,
        body: Buffer,
    ) -> napi::Result<JazzCoreResponse> {
        let headers = pairs(&headers);
        let (status, headers, body) = self
            .server
            .handle_parts(&method, &url, &headers, body.to_vec())
            .await
            .map_err(napi::Error::from_reason)?;
        let headers = headers
            .into_iter()
            .map(|(name, value)| vec![name, value])
            .collect();
        Ok(JazzCoreResponse {
            status: u32::from(status),
            headers,
            body: body.into(),
        })
    }

    /// Start a sync session over a socket the host upgraded. `onEvent` gets
    /// each message for the client and, last, the close.
    #[napi(
        js_name = "openSocket",
        ts_args_type = "headers: Array<Array<string>>, onEvent: (err: Error | null, event: JazzCoreSocketEvent) => void"
    )]
    pub fn open_socket(
        &self,
        headers: Vec<Vec<String>>,
        on_event: Function<'_, JazzCoreSocketEvent, ()>,
    ) -> napi::Result<JazzCoreSocket> {
        let peer = self
            .server
            .open_socket_with(&pairs(&headers))
            .map_err(|refused| napi::Error::from_reason(refused.to_string()))?;
        self.carry(peer, on_event)
    }

    /// Start a sync session for a client in this process. Unlike
    /// `openSocket` it has no handshake deadline: the client's Hello waits on
    /// this event loop, which synchronous work can hold for seconds.
    #[napi(
        js_name = "openInProcessSocket",
        ts_args_type = "onEvent: (err: Error | null, event: JazzCoreSocketEvent) => void"
    )]
    pub fn open_in_process_socket(
        &self,
        on_event: Function<'_, JazzCoreSocketEvent, ()>,
    ) -> napi::Result<JazzCoreSocket> {
        let peer = self
            .server
            .open_in_process_socket()
            .map_err(|refused| napi::Error::from_reason(refused.to_string()))?;
        self.carry(peer, on_event)
    }

    /// Hand `peer`'s messages for the client to `on_event`, and, last, its close.
    fn carry(
        &self,
        mut peer: jazz_server::EmbeddedSocketPeer,
        on_event: Function<'_, JazzCoreSocketEvent, ()>,
    ) -> napi::Result<JazzCoreSocket> {
        let callback: ThreadsafeFunction<
            JazzCoreSocketEvent,
            (),
            JazzCoreSocketEvent,
            Status,
            true,
        > = on_event
            .build_threadsafe_function::<JazzCoreSocketEvent>()
            .callee_handled::<true>()
            .build()?;
        let sender = peer.sender();
        self.server.runtime().spawn(async move {
            loop {
                let event = match peer.recv().await {
                    Some(EmbeddedOutgoing::Binary(bytes)) => JazzCoreSocketEvent {
                        kind: "message".to_owned(),
                        data: Some(bytes.into()),
                        code: None,
                        reason: None,
                    },
                    Some(EmbeddedOutgoing::Close { code, reason }) => JazzCoreSocketEvent {
                        kind: "close".to_owned(),
                        data: None,
                        code: Some(u32::from(code)),
                        reason: Some(reason),
                    },
                    None => JazzCoreSocketEvent {
                        kind: "close".to_owned(),
                        data: None,
                        code: Some(1000),
                        reason: Some(String::new()),
                    },
                };
                let last = event.kind == "close";
                callback.call(Ok(event), ThreadsafeFunctionCallMode::NonBlocking);
                if last {
                    break;
                }
            }
        });
        Ok(JazzCoreSocket {
            peer: Mutex::new(Some(sender)),
        })
    }

    /// Open a direct in-process backend bridge pinned to `bundle`, bypassing
    /// the synthetic WebSocket loop and duplicate in-memory replica for
    /// embedded `createJazz({ store: sqlite() | memory() })`.
    #[napi(
        js_name = "openBackendBridge",
        ts_args_type = "bundle: string, onEvent: (err: Error | null, event: JazzCoreBackendSubEvent) => void",
        ts_return_type = "Promise<JazzCoreBackendBridge>"
    )]
    pub fn open_backend_bridge<'env>(
        &self,
        env: &'env Env,
        bundle: String,
        on_event: Function<'_, JazzCoreBackendSubEvent, ()>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendBridge>> {
        let callback: ThreadsafeFunction<
            JazzCoreBackendSubEvent,
            (),
            JazzCoreBackendSubEvent,
            Status,
            true,
        > = on_event
            .build_threadsafe_function::<JazzCoreBackendSubEvent>()
            .callee_handled::<true>()
            .build()?;
        let server = Arc::clone(&self.server);
        env.spawn_future(async move {
            let (handle, mut events_rx) = server
                .open_backend_bridge(&bundle)
                .await
                .map_err(napi::Error::from_reason)?;
            server.runtime().spawn(async move {
                while let Some(event) = events_rx.recv().await {
                    let js_event = match event {
                        BackendSubEvent::Delta {
                            subscription,
                            delta,
                            reset,
                            coalesced,
                            settled,
                            tier,
                            unreadable,
                        } => JazzCoreBackendSubEvent {
                            subscription: subscription as f64,
                            kind: "delta".to_owned(),
                            delta: Some(delta.into()),
                            reset: Some(reset),
                            coalesced: Some(coalesced),
                            settled: Some(settled),
                            tier: Some(tier),
                            unreadable,
                            code: None,
                            detail: None,
                        },
                        BackendSubEvent::Closed { subscription } => JazzCoreBackendSubEvent {
                            subscription: subscription as f64,
                            kind: "closed".to_owned(),
                            delta: None,
                            reset: None,
                            coalesced: None,
                            settled: None,
                            tier: None,
                            unreadable: None,
                            code: None,
                            detail: None,
                        },
                        BackendSubEvent::Rejected {
                            subscription,
                            code,
                            detail,
                        } => JazzCoreBackendSubEvent {
                            subscription: subscription as f64,
                            kind: "rejected".to_owned(),
                            delta: None,
                            reset: None,
                            coalesced: None,
                            settled: None,
                            tier: None,
                            unreadable: None,
                            code: Some(code),
                            detail: Some(detail),
                        },
                    };
                    callback.call(Ok(js_event), ThreadsafeFunctionCallMode::NonBlocking);
                }
            });
            Ok(JazzCoreBackendBridge {
                handle,
                admitted_local_first: Mutex::new(HashMap::new()),
            })
        })
    }

    /// Close every session and the storage.
    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        let phase = self.server.shutdown().await;
        if phase == jazz_server::ShutdownPhase::StorageClosed {
            self.dir_lock.lock().expect("dir lock").take();
            Ok(())
        } else {
            Err(napi::Error::from_reason(format!(
                "JazzCore shutdown ended in {phase:?}"
            )))
        }
    }
}

/// The host's handle on one session.
#[napi]
pub struct JazzCoreSocket {
    peer: Mutex<Option<jazz_server::EmbeddedSocketSender>>,
}

#[napi]
impl JazzCoreSocket {
    /// Pass one binary message from the client. False once the session ended.
    #[napi]
    pub fn send(&self, data: Uint8Array) -> bool {
        let peer = self.peer.lock().expect("socket lock");
        peer.as_ref().is_some_and(|peer| peer.send(data.to_vec()))
    }

    /// `send`, resolving once the session has read enough of the messages
    /// before it. A host that awaits it before reading more from its client
    /// holds a fast client back instead of queueing all it sends.
    #[napi(js_name = "sendWithRoom")]
    pub async fn send_with_room(&self, data: Uint8Array) -> bool {
        let bytes = data.to_vec();
        let peer = self.peer.lock().expect("socket lock").clone();
        match peer {
            Some(peer) => peer.send_with_room(bytes).await,
            None => false,
        }
    }

    /// The client's socket closed.
    #[napi]
    pub fn close(&self) {
        if let Some(peer) = self.peer.lock().expect("socket lock").take() {
            peer.close();
        }
    }
}

/// Identity/claims scope passed from TypeScript to [`JazzCoreBackendBridge`].
#[napi(object)]
pub struct JazzCoreBackendAuth {
    /// `"system"`, `"session"`, or `"attribution"`.
    pub kind: String,
    /// Canonical UTF-8 JSON bytes of the author subject (for `"session"` / `"attribution"`).
    pub author: Option<Uint8Array>,
    /// Provider claims JSON object (for `"session"`).
    pub claims: Option<serde_json::Value>,
}

/// Reply returned by every [`JazzCoreBackendBridge`] operation.
#[napi(object)]
pub struct JazzCoreBackendResult {
    pub error_code: Option<String>,
    pub error_reason: Option<String>,
    pub error_message: Option<String>,
    pub rows: Option<Buffer>,
    pub relation: Option<bool>,
    pub row_id: Option<Buffer>,
    pub seq: Option<f64>,
    pub tx_id: Option<String>,
    pub snapshot: Option<Buffer>,
    pub explained_clauses: Option<u32>,
    pub explained_rows: Option<Vec<crate::ExplainedReadRow>>,
    pub advice: Option<String>,
}

impl JazzCoreBackendResult {
    fn empty() -> Self {
        Self {
            error_code: None,
            error_reason: None,
            error_message: None,
            rows: None,
            relation: None,
            row_id: None,
            seq: None,
            tx_id: None,
            snapshot: None,
            explained_clauses: None,
            explained_rows: None,
            advice: None,
        }
    }

    fn from_outcome(outcome: std::result::Result<BackendReply, BackendError>) -> Self {
        match outcome {
            Ok(BackendReply::Ok) => Self::empty(),
            Ok(BackendReply::Rows { rows, relation }) => Self {
                rows: Some(rows.into()),
                relation: Some(relation),
                ..Self::empty()
            },
            Ok(BackendReply::Written { row, seq, tx_id }) => Self {
                row_id: Some(row.to_vec().into()),
                seq: Some(seq as f64),
                tx_id,
                ..Self::empty()
            },
            Ok(BackendReply::Snapshot { snapshot }) => Self {
                snapshot: Some(snapshot.into()),
                ..Self::empty()
            },
            Ok(BackendReply::Explained { clauses, rows }) => Self {
                explained_clauses: Some(clauses as u32),
                explained_rows: Some(
                    rows.into_iter()
                        .map(|(id, holds)| crate::ExplainedReadRow {
                            id: format_uuid_bytes(&id),
                            holds,
                        })
                        .collect(),
                ),
                ..Self::empty()
            },
            Ok(BackendReply::Advice { advice }) => Self {
                advice: Some(advice.to_owned()),
                ..Self::empty()
            },
            Err(error) => Self {
                error_code: Some(error.code),
                error_reason: error.reason,
                error_message: Some(error.message),
                ..Self::empty()
            },
        }
    }

    fn closed() -> Self {
        Self {
            error_code: Some("Closed".to_owned()),
            error_message: Some("Jazz backend bridge is closed".to_owned()),
            ..Self::empty()
        }
    }
}

/// Subscription event delivered over the single multiplexed callback.
#[napi(object)]
pub struct JazzCoreBackendSubEvent {
    pub subscription: f64,
    /// `"delta"`, `"closed"`, or `"rejected"`.
    pub kind: String,
    pub delta: Option<Buffer>,
    pub reset: Option<bool>,
    pub coalesced: Option<bool>,
    pub settled: Option<bool>,
    pub tier: Option<String>,
    pub unreadable: Option<String>,
    pub code: Option<String>,
    pub detail: Option<String>,
}

/// Direct non-wire in-process handle onto an embedded [`JazzCore`]'s
/// authoritative `Owner.db`. Every method enqueues synchronously onto the
/// store thread's FIFO channel before returning its reply Promise.
#[napi]
pub struct JazzCoreBackendBridge {
    handle: BackendBridgeHandle,
    admitted_local_first: Mutex<HashMap<String, u64>>,
}

#[napi]
impl JazzCoreBackendBridge {
    /// Admit a cryptographically verified device-account proof for `forReqUser`
    /// / `withAttribution` calls on this bridge.
    #[napi(js_name = "admitLocalFirstSession")]
    pub fn admit_local_first_session(
        &self,
        token: String,
        app_id: String,
        claimed_author: String,
        founding: Option<String>,
    ) -> napi::Result<()> {
        let (_, expires_at) = jazz::binding_host::verify_device_account_proof(
            &token,
            &app_id,
            founding.as_deref(),
            &claimed_author,
        )
        .map_err(|error| napi::Error::from_reason(format!("{error:?}")))?;
        let now = now_unix_seconds()?;
        let mut admitted = self
            .admitted_local_first
            .lock()
            .expect("admitted local-first lock");
        admitted.retain(|_, exp| *exp > now);
        match admitted.get(&claimed_author) {
            Some(&held) if held >= expires_at => {}
            _ => {
                admitted.insert(claimed_author, expires_at);
            }
        }
        Ok(())
    }

    #[napi(js_name = "query")]
    pub fn query<'env>(
        &self,
        env: &'env Env,
        query: Uint8Array,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Query {
                query: query.to_vec(),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "subscribe")]
    pub fn subscribe<'env>(
        &self,
        env: &'env Env,
        subscription: f64,
        query: Uint8Array,
        options_json: String,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let subscription = checked_u64_arg(subscription, "subscription")?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Subscribe {
                subscription,
                query: query.to_vec(),
                options_json,
                auth,
            },
        )
    }

    #[napi(js_name = "unsubscribe")]
    pub fn unsubscribe<'env>(
        &self,
        env: &'env Env,
        subscription: f64,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let subscription = checked_u64_arg(subscription, "subscription")?;
        self.dispatch_op(env, BackendOp::Unsubscribe { subscription })
    }

    #[napi(js_name = "insert")]
    pub fn insert<'env>(
        &self,
        env: &'env Env,
        table: String,
        cells: Uint8Array,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Insert {
                table,
                cells: cells.to_vec(),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "update")]
    #[allow(clippy::too_many_arguments)]
    pub fn update<'env>(
        &self,
        env: &'env Env,
        table: String,
        row: Uint8Array,
        patch: Uint8Array,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Update {
                table,
                row,
                patch: patch.to_vec(),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "upsert")]
    #[allow(clippy::too_many_arguments)]
    pub fn upsert<'env>(
        &self,
        env: &'env Env,
        table: String,
        row: Uint8Array,
        cells: Uint8Array,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Upsert {
                table,
                row,
                cells: cells.to_vec(),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "deleteRow")]
    pub fn delete_row<'env>(
        &self,
        env: &'env Env,
        table: String,
        row: Uint8Array,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Delete {
                table,
                row,
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "restore")]
    #[allow(clippy::too_many_arguments)]
    pub fn restore<'env>(
        &self,
        env: &'env Env,
        table: String,
        row: Uint8Array,
        cells: Option<Uint8Array>,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Restore {
                table,
                row,
                cells: cells.map(|bytes| bytes.to_vec()),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "updateLargeValues")]
    #[allow(clippy::too_many_arguments)]
    pub fn update_large_values<'env>(
        &self,
        env: &'env Env,
        table: String,
        row: Uint8Array,
        patch: Uint8Array,
        mutations_json: String,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::UpdateLargeValues {
                table,
                row,
                patch: patch.to_vec(),
                mutations_json: mutations_json.into_bytes(),
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "beginTransaction")]
    pub fn begin_transaction<'env>(
        &self,
        env: &'env Env,
        transaction: String,
        kind: String,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::Begin {
                transaction,
                kind,
                auth,
            },
        )
    }

    #[napi(js_name = "commitTransaction")]
    pub fn commit_transaction<'env>(
        &self,
        env: &'env Env,
        transaction: String,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        self.dispatch_op(env, BackendOp::Commit { transaction })
    }

    #[napi(js_name = "rollbackTransaction")]
    pub fn rollback_transaction<'env>(
        &self,
        env: &'env Env,
        transaction: String,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        self.dispatch_op(env, BackendOp::Rollback { transaction })
    }

    #[napi(js_name = "captureSnapshot")]
    pub fn capture_snapshot<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        self.dispatch_op(env, BackendOp::CaptureSnapshot)
    }

    #[napi(js_name = "beginStream")]
    #[allow(clippy::too_many_arguments)]
    pub fn begin_stream<'env>(
        &self,
        env: &'env Env,
        stream: f64,
        table: String,
        row: Uint8Array,
        cells: Uint8Array,
        column: String,
        mutation: String,
        options_json: String,
        transaction: Option<String>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let stream = checked_u64_arg(stream, "stream")?;
        let row = row_bytes(&row)?;
        let auth = self.parse_auth(auth)?;
        self.dispatch_op(
            env,
            BackendOp::BeginStream {
                stream,
                table,
                row,
                cells: cells.to_vec(),
                column,
                mutation,
                options_json,
                transaction,
                auth,
            },
        )
    }

    #[napi(js_name = "streamChunk")]
    pub fn stream_chunk<'env>(
        &self,
        env: &'env Env,
        stream: f64,
        chunk: Uint8Array,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let stream = checked_u64_arg(stream, "stream")?;
        self.dispatch_op(
            env,
            BackendOp::StreamChunk {
                stream,
                chunk: chunk.to_vec(),
            },
        )
    }

    #[napi(js_name = "finishStream")]
    pub fn finish_stream<'env>(
        &self,
        env: &'env Env,
        stream: f64,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let stream = checked_u64_arg(stream, "stream")?;
        self.dispatch_op(env, BackendOp::FinishStream { stream })
    }

    #[napi(js_name = "abortStream")]
    pub fn abort_stream<'env>(
        &self,
        env: &'env Env,
        stream: f64,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let stream = checked_u64_arg(stream, "stream")?;
        self.dispatch_op(env, BackendOp::AbortStream { stream })
    }

    #[napi(js_name = "explainReadClauses")]
    pub fn explain_read_clauses<'env>(
        &self,
        env: &'env Env,
        table: String,
        rows: Vec<Uint8Array>,
        author: Uint8Array,
        claims: Option<serde_json::Value>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let parsed_rows: Vec<[u8; 16]> = rows
            .iter()
            .map(|r| row_bytes(r))
            .collect::<napi::Result<_>>()?;
        let author = self.parse_author_bytes(&author)?;
        let claims =
            jazz::binding_args::policy_claims(&author, claims.unwrap_or(serde_json::Value::Null))
                .map_err(napi::Error::from_reason)?;
        self.dispatch_op(
            env,
            BackendOp::ExplainReadClauses {
                table,
                rows: parsed_rows,
                author,
                claims,
            },
        )
    }

    #[napi(js_name = "permissionAdvice")]
    pub fn permission_advice<'env>(
        &self,
        env: &'env Env,
        kind: String,
        table: String,
        row: Option<Uint8Array>,
        cells: Option<Uint8Array>,
        auth: Option<JazzCoreBackendAuth>,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let auth = self.parse_auth(auth)?;
        let action = match kind.as_str() {
            "read" => BackendAdviceAction::Read {
                table,
                row: row_bytes(
                    row.as_ref()
                        .ok_or_else(|| napi::Error::from_reason("read advice requires row id"))?,
                )?,
            },
            "insert" => BackendAdviceAction::Insert {
                table,
                cells: cells
                    .ok_or_else(|| napi::Error::from_reason("insert advice requires cells"))?
                    .to_vec(),
            },
            "update" => BackendAdviceAction::Update {
                table,
                row: row_bytes(
                    row.as_ref()
                        .ok_or_else(|| napi::Error::from_reason("update advice requires row id"))?,
                )?,
                patch: cells
                    .ok_or_else(|| napi::Error::from_reason("update advice requires patch"))?
                    .to_vec(),
            },
            "delete" => BackendAdviceAction::Delete {
                table,
                row: row_bytes(
                    row.as_ref()
                        .ok_or_else(|| napi::Error::from_reason("delete advice requires row id"))?,
                )?,
            },
            other => {
                return Err(napi::Error::from_reason(format!(
                    "unknown permission advice kind: {other}"
                )));
            }
        };
        self.dispatch_op(env, BackendOp::PermissionAdvice { action, auth })
    }

    #[napi(js_name = "tableIdentity")]
    pub fn table_identity(&self, table: String) -> napi::Result<String> {
        self.handle
            .table_identity(&table)
            .map(str::to_owned)
            .ok_or_else(|| napi::Error::from_reason(format!("no table {table}")))
    }

    /// Close the bridge behind all already-enqueued ops, releasing all open
    /// transactions, streams, and subscriptions on the store thread.
    #[napi(js_name = "close")]
    pub fn close<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, ()>> {
        let rx = self.handle.close_async();
        env.spawn_future(async move {
            let _ = rx.await;
            Ok(())
        })
    }

    fn dispatch_op<'env>(
        &self,
        env: &'env Env,
        op: BackendOp,
    ) -> napi::Result<PromiseRaw<'env, JazzCoreBackendResult>> {
        let rx = self.handle.enqueue(op);
        env.spawn_future(async move {
            Ok(match rx.await {
                Ok(outcome) => JazzCoreBackendResult::from_outcome(outcome),
                Err(_) => JazzCoreBackendResult::closed(),
            })
        })
    }

    fn parse_auth(&self, auth: Option<JazzCoreBackendAuth>) -> napi::Result<BackendAuth> {
        let Some(auth) = auth else {
            return Ok(BackendAuth::System);
        };
        match auth.kind.as_str() {
            "system" => Ok(BackendAuth::System),
            "session" => {
                let bytes = auth
                    .author
                    .ok_or_else(|| napi::Error::from_reason("session auth requires author"))?;
                let author = self.parse_author_bytes(&bytes)?;
                let claims = jazz::binding_args::policy_claims(
                    &author,
                    auth.claims.unwrap_or(serde_json::Value::Null),
                )
                .map_err(napi::Error::from_reason)?;
                Ok(BackendAuth::Session { author, claims })
            }
            "attribution" => {
                let bytes = auth
                    .author
                    .ok_or_else(|| napi::Error::from_reason("attribution auth requires author"))?;
                let author = self.parse_author_bytes(&bytes)?;
                Ok(BackendAuth::Attribution { author })
            }
            other => Err(napi::Error::from_reason(format!(
                "unknown backend auth kind: {other}"
            ))),
        }
    }

    fn parse_author_bytes(&self, bytes: &[u8]) -> napi::Result<AuthorSubject> {
        let canonical = std::str::from_utf8(bytes)
            .map_err(|_| napi::Error::from_reason("author subject must be canonical UTF-8 JSON"))?;
        match AuthorSubject::from_untrusted_canonical(canonical) {
            Ok(author) => Ok(author),
            Err(untrusted_err) => {
                let now = now_unix_seconds()?;
                let admitted = self
                    .admitted_local_first
                    .lock()
                    .expect("admitted local-first lock");
                if admitted
                    .get(canonical)
                    .is_some_and(|&expires_at| expires_at > now)
                {
                    AuthorSubject::from_canonical(canonical)
                        .map_err(|error| napi::Error::from_reason(error.to_string()))
                } else {
                    Err(napi::Error::from_reason(untrusted_err.to_string()))
                }
            }
        }
    }
}

fn row_bytes(bytes: &[u8]) -> napi::Result<[u8; 16]> {
    bytes
        .try_into()
        .map_err(|_| napi::Error::from_reason("row id must be 16 bytes"))
}

fn checked_u64_arg(value: f64, name: &str) -> napi::Result<u64> {
    jazz::binding_args::checked_u64(value, name).map_err(napi::Error::from_reason)
}

fn now_unix_seconds() -> napi::Result<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| napi::Error::from_reason(error.to_string()))
}

fn format_uuid_bytes(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Hold `dir` for this core with an OS file lock: two cores on one sqlite
/// directory (a hot reload without a cached instance, cluster mode, a
/// rolling deploy on one volume) would each believe they own its data. The
/// lock is per open file, so a second core in the same process is refused
/// too, and it goes away with the process, so a crash or `docker stop`
/// never leaves the directory locked.
fn lock_data_dir(dir: &std::path::Path) -> napi::Result<std::fs::File> {
    jazz_server::lock_data_dir(dir).map_err(|error| match error {
        jazz_server::DataDirLockError::Held(holder) => napi::Error::from_reason(format!(
            "sqlite(): {} is already open{}. createJazz shares one core per directory within a process, \
             so another process holds it (a second dev server, a build worker that used Jazz, a replica on \
             the same volume): give each process its own directory, or use remote().",
            dir.display(),
            if holder.is_empty() {
                String::new()
            } else {
                format!(" ({holder})")
            },
        )),
        jazz_server::DataDirLockError::Io(error) => {
            napi::Error::from_reason(format!("sqlite(): {error}"))
        }
    })
}

fn pairs(headers: &[Vec<String>]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|pair| match pair.as_slice() {
            [name, value] => Some((name.clone(), value.clone())),
            _ => None,
        })
        .collect()
}

/// Make the stopped store in `dataDir` a store of its own: it forgets its
/// store id and where its large values live, so its next start claims a
/// chunk directory or bucket prefix of its own instead of the original's,
/// and its agent-token secret, so the original's tokens don't open it. For
/// a copy of a store (a staging copy of a backup) opened next to the
/// original. It keeps the app id: the copy serves the same app.
#[napi(js_name = "detachStore")]
pub fn detach_store(data_dir: String) -> napi::Result<()> {
    let path = std::path::Path::new(&data_dir);
    if !path.join("jazz.sqlite").exists() {
        return Err(napi::Error::from_reason(format!(
            "'{data_dir}' holds no store"
        )));
    }
    let _lock = lock_data_dir(path)?;
    jazz_server::detach_store_identity(path).map_err(napi::Error::from_reason)
}

/// Make the stopped store in `dataDir` serve `appId` from its next start. A
/// store refuses any app but the one it was first opened for; this is the
/// way to change it (a wrong first `--app-id`, or a renamed app).
#[napi(js_name = "setStoreAppId")]
pub fn set_store_app_id(data_dir: String, app_id: String) -> napi::Result<()> {
    let path = std::path::Path::new(&data_dir);
    if !path.join("jazz.sqlite").exists() {
        return Err(napi::Error::from_reason(format!(
            "'{data_dir}' holds no store"
        )));
    }
    let _lock = lock_data_dir(path)?;
    jazz_server::set_store_app_id(path, &app_id).map_err(napi::Error::from_reason)
}
