---
"jazz-tools": patch
---

Execute embedded `createJazz({ store: sqlite() | memory() })` backend operations directly against the in-process core's authoritative `Db` via `JazzCoreBackendBridge`, eliminating the duplicate in-memory replica and synthetic in-process WebSocket loop while preserving sync fanout, per-request claims isolation, serializable transactions, and keyless E2EE enforcement.
