---
"jazz-tools": patch
---

Preserve the active transaction savepoint overlay across cached `Db::pinned_view` lookups (preventing O(N²) overlay replays on large server/embedded transactions) and skip redundant `Owner::tick` cycles on pure read and staged embedded bridge operations.
