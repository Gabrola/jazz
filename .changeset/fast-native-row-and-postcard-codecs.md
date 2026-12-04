---
"jazz-tools": patch
---

Avoid per-cell `DataView` / `Uint8Array.buffer` materializations, per-varint `BigInt` allocations, and per-string `TextEncoder` allocations in the native row and postcard codecs.
