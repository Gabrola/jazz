---
"jazz-tools": patch
---

Deliver embedded `JazzCoreBackendBridge` replies directly from the store thread over a single persistent `ThreadsafeFunction`, eliminating per-operation Tokio task spawns, oneshot channels, and per-call `ThreadsafeFunction` allocations.
