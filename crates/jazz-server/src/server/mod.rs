use std::sync::{Arc, RwLock as StdRwLock};
use std::thread;

use crate::middleware::AuthConfig;
use jazz::tools::AppId;

pub(crate) mod account_store;
mod accounts;
mod builder;
mod catalogue;
mod catalogue_storage;
#[cfg(test)]
mod data_dir_corpus;
#[cfg(feature = "embedded-server")]
mod embedded;
mod identity;
pub use crate::runtime::{ServerRuntimeActivity, ServerRuntimeFrameStream, ServerRuntimeHandle};
pub(crate) mod deployment;
pub mod routes;
#[cfg(any(test, feature = "embedded-server"))]
pub(crate) mod runtime_catalogue;
mod shutdown;
#[cfg(feature = "embedded-server")]
mod testing;

pub use crate::runtime::StorageBackend;
pub use builder::{BlobStore, BuiltServer, PreparedServer, ServerBuilder};
pub(crate) use catalogue::{ServerCatalogue, StoredCatalogue};
pub(crate) use catalogue_storage::CatalogueStorage;
#[cfg(feature = "embedded-server")]
pub use embedded::{
    EmbeddedOutgoing, EmbeddedServer, EmbeddedSocketPeer, EmbeddedSocketSender, OpenSocketRefused,
};
pub use identity::{
    IdentityOpen, RecordedIdentity, StoreIdentity, detach_store_identity, open_store_identity,
    read_store_identity, set_store_app_id,
};
pub use shutdown::{ShutdownController, ShutdownPhase, WebSocketEntryRefused};
#[cfg(feature = "embedded-server")]
pub use testing::{JazzServer, JazzServerBuilder, ServerDataDir, TEST_JWT_ISSUER};

/// Publish catalogue inputs directly into an in-process test server.
#[cfg(feature = "embedded-server")]
pub async fn push_catalogue_in_memory(
    state: Arc<ServerState>,
    _app_id: AppId,
    _env: &str,
    schemas: &[jazz::tools::Schema],
    lenses: &[jazz::tools::Lens],
) -> Result<(), Box<dyn std::error::Error>> {
    let _publication = state.runtime_catalogue_publication.lock().await;
    for schema in schemas {
        state
            .catalogue
            .publish_schema(&state.catalogue_store, schema.clone())
            .map_err(|error| format!("publish schema to server catalogue: {error}"))?;
    }
    for lens in lenses {
        state
            .catalogue
            .publish_lens(&state.catalogue_store, lens)
            .map_err(|error| format!("publish lens to server catalogue: {error}"))?;
    }
    runtime_catalogue::publish_runtime_catalogue_locked(&state, schemas, lenses)
        .await
        .map_err(|error| format!("bridge catalogue into server runtime: {error}"))?;
    Ok(())
}

/// Default cap on live public-session WebSocket connections sharing one
/// authenticated identity (one user).
///
/// Connections are bounded mostly by backpressure: each holds at most its
/// per-session ingress and egress budgets, and `DEFAULT_MAX_WEBSOCKET_CONNECTIONS`
/// bounds the process. This cap only stops a pathological number of sockets
/// for one user (the fan-out memory of jaz0-a803), so it sits far above any
/// real multi-tab, multi-device use: a thin-client tab holds one socket, and a
/// browser profile or device running the local-first client holds one for all
/// its tabs. Past the cap a connection silent for longer than a keepalive (a
/// zombie) is evicted to make room; live connections never are, and with none
/// to evict the newcomer is refused with a retryable `backpressure` error.
pub const DEFAULT_MAX_WEBSOCKET_CONNECTIONS_PER_IDENTITY: usize = 128;
/// Default cap on live WebSocket connections per server process.
///
/// Every connection may hold up to its per-session ingress and egress
/// budgets, so an uncapped listener lets connection count alone exhaust the
/// process. Upgrades beyond the cap get `503 Service Unavailable` with
/// `Retry-After`, and clients reconnect with backoff.
pub const DEFAULT_MAX_WEBSOCKET_CONNECTIONS: usize = 1024;
pub(crate) const MAX_CATALOGUE_REQUEST_BODY_BYTES: usize = 8 << 20;
/// Server state shared across request handlers.
pub struct ServerState {
    pub(crate) accounts: Option<accounts::AccountRegistryOwner>,
    /// Direct, storage-backed admin catalogue store.
    pub(crate) catalogue_store: StoredCatalogue,
    pub(crate) catalogue: ServerCatalogue,
    #[allow(dead_code)]
    pub app_id: AppId,
    /// Authentication configuration.
    pub auth_config: AuthConfig,
    /// How backend credentials are checked (see `middleware::workload`): a
    /// trusted workload's token, or the admin secret.
    pub(crate) backend_credential: Option<Arc<crate::middleware::workload::BackendCredential>>,
    pub(crate) workload_secrets: Option<crate::middleware::workload::InternalSecrets>,
    /// The configured admin secret the app's backend signing key derives
    /// from (`crate::portable::backend_signing_key`); `None` on a core that
    /// trusts a workload or has no admin secret, which keeps a generated key
    /// in its store instead.
    pub(crate) backend_signing_secret: Option<String>,
    /// Sendable handle to the local-owner server shell for the websocket route.
    pub(crate) core_server_shell: StdRwLock<Option<ServerRuntimeHandle>>,
    /// Per-state admission owner for policy-scoped WebSocket connections.
    ///
    /// The owner is shared by every router and connection task that clones
    /// this `ServerState`, while independently built states remain isolated.
    pub(crate) websocket_admissions: Arc<routes::WebSocketAdmissionState>,
    /// Live WebSocket connections this process admits before refusing
    /// upgrades with `503`.
    pub(crate) max_websocket_connections: usize,
    /// The app's store: the one file (and thread) the catalogue, the account
    /// registry and, once started, the runtime share.
    pub(crate) store: Option<crate::runtime::AppStore>,
    /// Serializes catalogue changes (deployments and in-process bridges)
    /// into the local runtime shell, so they reach it in commit order.
    pub(crate) runtime_catalogue_publication: tokio::sync::Mutex<()>,
    /// The `catalogue_store.generation()` last confirmed loaded by the active
    /// runtime shell (0 while no runtime has synced yet, or stale if an apply
    /// committed to storage and then failed `reload_catalogue`).
    pub(crate) runtime_catalogue_generation: std::sync::atomic::AtomicU64,
    /// Tests: the shutdown finalizer panics.
    #[cfg(test)]
    panic_during_shutdown_for_test: std::sync::atomic::AtomicBool,
    /// Tests: where the next deployment waits for its test.
    #[cfg(any(test, feature = "test"))]
    pub(crate) deploy_hooks: deployment::DeployHooks,
    pub shutdown: ShutdownController,
}

impl ServerState {
    /// Test-only observation of whether Core has installed a runtime shell.
    #[cfg(feature = "test")]
    #[doc(hidden)]
    pub fn has_core_server_shell_for_test(&self) -> bool {
        self.runtime().is_some()
    }

    /// Test-only observation of whether Core is ready for downstream clients.
    #[cfg(feature = "test")]
    #[doc(hidden)]
    pub fn has_core_server_shell_for_client_for_test(&self) -> bool {
        self.runtime_for_client().is_some()
    }

    /// Test-only readback of the store's catalogue.
    #[cfg(feature = "test")]
    #[doc(hidden)]
    pub async fn catalogue_for_test(&self) -> Result<jazz::catalogue::CatalogueRows, String> {
        self.runtime()
            .ok_or_else(|| "server has no runtime shell".to_owned())?
            .catalogue()
            .await
    }

    /// Return the installed semantic runtime, including bootstrap-only access.
    pub fn runtime(&self) -> Option<ServerRuntimeHandle> {
        self.core_server_shell.read().unwrap().clone()
    }

    /// Return the Core runtime eligible for a client session.
    pub fn runtime_for_client(&self) -> Option<ServerRuntimeHandle> {
        self.runtime()
    }

    /// Whether the active runtime shell is known to have loaded the current
    /// `catalogue_store` generation.
    pub(crate) fn runtime_catalogue_is_synced(&self) -> bool {
        let runtime_gen = self
            .runtime_catalogue_generation
            .load(std::sync::atomic::Ordering::Acquire);
        runtime_gen != 0 && runtime_gen == self.catalogue_store.generation()
    }

    /// Record that the active runtime shell has loaded `generation`.
    pub(crate) fn mark_runtime_catalogue_synced(&self, generation: u64) {
        self.runtime_catalogue_generation
            .store(generation, std::sync::atomic::Ordering::Release);
    }

    #[cfg(any(test, feature = "embedded-server"))]
    pub(crate) fn start_core_server_shell(
        &self,
        schema: jazz::schema::JazzSchema,
    ) -> Result<ServerRuntimeHandle, String> {
        if let Some(core_server_shell) = self.runtime() {
            return Ok(core_server_shell);
        }

        let store = self
            .store
            .as_ref()
            .ok_or_else(|| "server shell storage is not configured".to_owned())?;
        let mut core_server_shell = self.core_server_shell.write().unwrap();
        if let Some(existing) = core_server_shell.clone() {
            return Ok(existing);
        }
        let started = store.start_runtime(schema, crate::runtime::NodeRole::Core, false)?;
        *core_server_shell = Some(started.clone());
        Ok(started)
    }

    /// Start (once) and await the server-wide teardown barrier.
    ///
    /// The first caller only launches the owned finalizer; it does not own the
    /// finalizer future. The finalizer runs on a dedicated lifecycle thread
    /// with its own Tokio runtime, so HTTP request cancellation, test-task
    /// abortion, and shutdown of the initiating runtime cannot strand another
    /// lifecycle caller in a transient phase while the same durable storage
    /// path is reopened.
    pub async fn run_shutdown_finalization(self: &Arc<Self>) -> ShutdownPhase {
        if self.shutdown.try_begin_finalization() {
            self.shutdown.set_phase(ShutdownPhase::ShuttingDown);
            let state = Arc::clone(self);
            if let Err(error) = thread::Builder::new()
                .name("jazz-server-finalizer".to_owned())
                .spawn(move || run_shutdown_finalizer(state))
            {
                tracing::error!(%error, "failed to start shutdown finalizer thread");
                // The finalizer never started, so `Failed` is the only
                // truthful terminal result. It must not be mistaken for a
                // storage-close/reopen barrier.
                self.shutdown.set_phase(ShutdownPhase::Failed);
            }
        }
        self.shutdown.wait_for_finalization().await
    }

    async fn finalize_shutdown(&self) -> ShutdownPhase {
        self.shutdown.set_phase(ShutdownPhase::DrainingConnections);
        let mut failed = false;
        let websockets_drained = self.shutdown.wait_for_websocket_drain().await;
        if !websockets_drained {
            tracing::warn!(
                active_websockets = self.shutdown.active_websockets(),
                "shutdown websocket drain timed out"
            );
            failed = true;
        }

        let app_requests_drained = self.shutdown.wait_for_app_request_drain().await;
        if !app_requests_drained {
            tracing::warn!(
                active_app_requests = self.shutdown.active_app_requests(),
                "shutdown app request drain timed out"
            );
            failed = true;
        }

        if failed {
            self.shutdown.set_phase(ShutdownPhase::Failed);
            return ShutdownPhase::Failed;
        }

        self.shutdown.set_phase(ShutdownPhase::FlushingRuntime);
        #[cfg(test)]
        if self
            .panic_during_shutdown_for_test
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            panic!("test finalizer panic");
        }

        self.shutdown.set_phase(ShutdownPhase::ClosingStorage);
        // All websocket work has drained, so no route may still be using the
        // shell. Join its dedicated owner thread before exposing this server's
        // durable paths to a reopen or allowing process teardown to proceed.
        // When `self.store` owns `shell`, closing `self.store` directly tears
        // down the running `Owner` on the store thread without calling
        // `stop_runtime()` (which would reopen SQLite for host tables only to
        // close it again immediately below).
        let shell = self.core_server_shell.write().unwrap().take();
        let shell_owned_by_store = shell
            .as_ref()
            .zip(self.store.as_ref())
            .is_some_and(|(shell, store)| shell.same_store(store));
        if !shell_owned_by_store
            && let Some(shell) = shell
            && let Err(error) = shell.shutdown().await
        {
            tracing::error!(%error, "shutdown server shell storage failed");
            failed = true;
        }
        if let Some(accounts) = &self.accounts
            && let Err(error) = accounts.close()
        {
            tracing::error!(%error, "shutdown account registry close failed");
            failed = true;
        }
        // The store outlives the shell's sessions but not the server: join
        // its thread (closing any running runtime in place without reopening
        // SQLite) so the file is closed before the data dir can be reopened.
        if let Some(store) = &self.store {
            let store = store.clone();
            let closed = tokio::task::spawn_blocking(move || store.close())
                .await
                .map_err(|error| error.to_string())
                .and_then(|closed| closed);
            if let Err(error) = closed {
                tracing::error!(%error, "shutdown store close failed");
                failed = true;
            }
        }

        if failed {
            self.shutdown.set_phase(ShutdownPhase::Failed);
            ShutdownPhase::Failed
        } else {
            self.shutdown.set_phase(ShutdownPhase::StorageClosed);
            ShutdownPhase::StorageClosed
        }
    }
}

fn run_shutdown_finalizer(state: Arc<ServerState>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("failed to create shutdown runtime: {error}"))?;
        Ok::<_, String>(runtime.block_on(state.finalize_shutdown()))
    }));

    match result {
        Ok(Ok(_terminal)) => {}
        Ok(Err(error)) => {
            tracing::error!(%error, "shutdown finalizer setup failed");
            state.shutdown.set_phase(ShutdownPhase::Failed);
        }
        Err(_) => {
            tracing::error!("shutdown finalizer panicked");
            // A panic may leave resources live. Do not publish
            // `StorageClosed`; callers must treat Failed as unsafe to reopen.
            state.shutdown.set_phase(ShutdownPhase::Failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use crate::server::{ServerBuilder, StorageBackend};
    use jazz::tools::AppId;

    async fn build_test_state_with_shutdown_timeout(timeout: Duration) -> Arc<ServerState> {
        let app_id = AppId::from_name("lifecycle-test");
        let built = ServerBuilder::new(app_id)
            .with_storage(StorageBackend::InMemory)
            .with_shutdown_timeout(timeout)
            .build()
            .await
            .expect("build test server");
        built.state
    }

    /// Whether the server's store still takes writes.
    fn store_open(state: &ServerState) -> bool {
        state
            .store
            .as_ref()
            .expect("store")
            .kv(jazz::host::HostTable::new("probe"))
            .and_then(|kv| kv.write_many(&[]))
            .is_ok()
    }

    #[tokio::test]
    async fn shutdown_finalization_marks_failed_after_app_request_drain_timeout() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_millis(10)).await;
        let _request_guard = state
            .shutdown
            .try_enter_app_request()
            .expect("running server accepts request");

        state.shutdown.request_shutdown();
        let phase = state.run_shutdown_finalization().await;

        assert_eq!(phase, ShutdownPhase::Failed);
        assert_eq!(state.shutdown.phase(), ShutdownPhase::Failed);
    }

    #[tokio::test]
    async fn shutdown_finalization_does_not_close_storage_when_app_requests_remain_active() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_millis(10)).await;
        let _request_guard = state
            .shutdown
            .try_enter_app_request()
            .expect("running server accepts request");

        state.shutdown.request_shutdown();
        let phase = state.run_shutdown_finalization().await;

        assert_eq!(phase, ShutdownPhase::Failed);
        assert!(
            store_open(&state),
            "storage must not be closed while app request guards are still active"
        );
    }

    #[tokio::test]
    async fn shutdown_finalization_closes_storage_after_drain() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_millis(10)).await;

        state.shutdown.request_shutdown();
        let phase = state.run_shutdown_finalization().await;

        assert_eq!(phase, ShutdownPhase::StorageClosed);
        assert_eq!(state.shutdown.phase(), ShutdownPhase::StorageClosed);
        assert!(
            !store_open(&state),
            "drained shutdown must explicitly close the store"
        );
    }

    #[tokio::test]
    async fn concurrent_shutdown_finalizers_wait_for_the_same_storage_close() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_secs(1)).await;
        let request = state
            .shutdown
            .try_enter_app_request()
            .expect("running server accepts request");
        state.shutdown.request_shutdown();

        let first_state = Arc::clone(&state);
        let first = tokio::spawn(async move { first_state.run_shutdown_finalization().await });

        let mut phases = state.shutdown.subscribe();
        while *phases.borrow_and_update() != ShutdownPhase::DrainingConnections {
            phases
                .changed()
                .await
                .expect("first finalizer remains alive");
        }

        let second_state = Arc::clone(&state);
        let second = tokio::spawn(async move { second_state.run_shutdown_finalization().await });
        tokio::task::yield_now().await;
        assert!(
            !second.is_finished(),
            "a reentrant finalizer must wait for the durable-close barrier"
        );

        drop(request);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), first)
                .await
                .expect("first finalizer completes")
                .expect("first finalizer task"),
            ShutdownPhase::StorageClosed
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), second)
                .await
                .expect("second finalizer completes")
                .expect("second finalizer task"),
            ShutdownPhase::StorageClosed
        );
    }

    #[tokio::test]
    async fn concurrent_shutdown_finalizers_share_failed_result() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_millis(10)).await;
        let _request = state
            .shutdown
            .try_enter_app_request()
            .expect("running server accepts request");
        state.shutdown.request_shutdown();

        let first_state = Arc::clone(&state);
        let first = tokio::spawn(async move { first_state.run_shutdown_finalization().await });
        let second_state = Arc::clone(&state);
        let second = tokio::spawn(async move { second_state.run_shutdown_finalization().await });

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), first)
                .await
                .expect("first failed finalizer completes")
                .expect("first finalizer task"),
            ShutdownPhase::Failed
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), second)
                .await
                .expect("second failed finalizer completes")
                .expect("second finalizer task"),
            ShutdownPhase::Failed
        );
    }

    #[tokio::test]
    async fn aborting_first_shutdown_waiter_does_not_strand_finalization() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_secs(1)).await;
        let request = state
            .shutdown
            .try_enter_app_request()
            .expect("running server accepts request");
        state.shutdown.request_shutdown();

        let first_state = Arc::clone(&state);
        let first = tokio::spawn(async move { first_state.run_shutdown_finalization().await });
        let mut phases = state.shutdown.subscribe();
        while *phases.borrow_and_update() != ShutdownPhase::DrainingConnections {
            phases
                .changed()
                .await
                .expect("detached finalizer remains alive");
        }

        first.abort();
        let _ = first.await;
        drop(request);

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), state.run_shutdown_finalization())
                .await
                .expect("later shutdown caller reaches terminal result"),
            ShutdownPhase::StorageClosed
        );
    }

    #[tokio::test]
    async fn panicked_shutdown_finalizer_publishes_failed_to_later_callers() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_secs(1)).await;
        state
            .panic_during_shutdown_for_test
            .store(true, Ordering::SeqCst);
        state.shutdown.request_shutdown();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), state.run_shutdown_finalization())
                .await
                .expect("initial waiter receives panic result"),
            ShutdownPhase::Failed
        );
        assert_eq!(
            state.run_shutdown_finalization().await,
            ShutdownPhase::Failed,
            "later callers share Failed rather than a transient phase"
        );
    }

    #[tokio::test]
    async fn foreign_executor_shutdown_uses_dedicated_lifecycle_thread() {
        let state = build_test_state_with_shutdown_timeout(Duration::from_secs(1)).await;
        // The caller's executor is irrelevant: the finalizer has its own
        // current-thread Tokio runtime.
        state.shutdown.request_shutdown();
        let foreign_state = Arc::clone(&state);
        assert_eq!(
            std::thread::spawn(move || {
                futures::executor::block_on(foreign_state.run_shutdown_finalization())
            })
            .join()
            .expect("foreign executor thread"),
            ShutdownPhase::StorageClosed,
            "foreign executor waits for the real durable-close barrier"
        );
    }

    /// Opening a server with a running runtime and shutting it down opens
    /// SQLite only once for the writer and once for the committed reader
    /// (neither a throwaway reader probe in `open_runtime` nor a writer
    /// reopen during `shutdown`), and a reopened server observes the
    /// previously deployed bundle cleanly.
    #[tokio::test]
    async fn runtime_open_and_shutdown_do_not_reopen_storage_connections() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("jazz.sqlite");
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_for_provider = Arc::clone(&opens);
        let path_for_provider = db_path.clone();
        let provider = move || {
            opens_for_provider.fetch_add(1, Ordering::SeqCst);
            jazz::storage::Storage::open(&path_for_provider).expect("open sqlite")
        };

        let schema = jazz::tools::public_schema::SchemaBuilder::new()
            .table(
                jazz::tools::public_schema::TableSchema::builder("notes")
                    .column("body", jazz::tools::public_schema::ColumnType::Text),
            )
            .build();
        let hash = jazz::tools::public_schema::SchemaHash::compute(&schema).to_string();

        let built = ServerBuilder::new(AppId::from_name("shutdown-open-count"))
            .with_storage(StorageBackend::managed(provider.clone()))
            .build()
            .await
            .expect("build server");
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "AppStore::open opens exactly one writer and one committed reader"
        );

        let body = crate::portable::deployment::DeployRequest {
            target_schema_hash: hash.clone(),
            schemas: vec![crate::portable::deployment::DeploySchema {
                hash: hash.clone(),
                schema: schema.clone(),
            }],
            migrations: Vec::new(),
            permissions: Default::default(),
            allow_dropping_history: false,
        };
        let response =
            crate::server::deployment::deploy_body(Arc::clone(&built.state), body.into())
                .await
                .expect("deploy schema");
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "deploying and opening the runtime must not open a throwaway reader connection"
        );
        assert!(
            built
                .state
                .catalogue_store
                .recent_bundle_hexes(4)
                .contains(&response.bundle),
            "catalogue_store index reflects the committed deployment without HostReader re-read"
        );

        assert_eq!(built.shutdown().await, ShutdownPhase::StorageClosed);
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "shutdown must close the running runtime in place without reopening the SQLite writer"
        );

        // Reopen on the same SQLite file and verify the deployed bundle and
        // runtime are immediately live.
        let reopened = ServerBuilder::new(AppId::from_name("shutdown-open-count"))
            .with_storage(StorageBackend::managed(provider))
            .build()
            .await
            .expect("reopen server");
        assert!(reopened.state.runtime().is_some());
        assert!(
            reopened
                .state
                .catalogue_store
                .recent_bundle_hexes(4)
                .contains(&response.bundle)
        );
        assert_eq!(reopened.shutdown().await, ShutdownPhase::StorageClosed);
        assert_eq!(
            opens.load(Ordering::SeqCst),
            4,
            "reopen + shutdown adds only one writer and one reader open"
        );
    }
}
