---
"jazz-tools": patch
---

Short-circuit unchanged redeployments and streamline store reopens: share `CatalogueIndex` via `Arc` with generation tracking to skip redundant `reload_catalogue()` calls, avoid recompiling already-published non-encrypted bundles on `POST /admin/bundles`, advertise recent synced bundle IDs in `X-Jazz-Bundle-Ids` so `createJazz` skips unchanged `POST /admin/bundles` calls when opted in via `skipIfBundlePresent`, skip dead dynamic-reopen schema compilation and redundant fresh-store genesis self-admission, load existing secondary indexes from `sqlite_master` on reopen, skip `canonical_json` in `record_equivalent` when the schema hash is already recorded, and memoize `loadBackendApp` across fresh `createJazz` options literals sharing `(app, permissions)`.
