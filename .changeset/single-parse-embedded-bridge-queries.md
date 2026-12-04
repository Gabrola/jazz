---
"jazz-tools": patch
---

Parse `queryJson` once per query and subscription in `EmbeddedBackendRuntime` using the shared parsed-query helpers, and fast-path default read options to `"{}"`.
