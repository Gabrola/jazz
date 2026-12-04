---
"jazz-tools": patch
---

Cache compiled `JazzSchema` instances and byte-exact decoded JSON schemas across calls, share compiled JSON Schema validators across native threads, skip redundant query canonicalization and hashing during policy schema validation, fuse deployable-policy AST checks into a single pass, and serialize canonical catalogue JSON directly in one pass.
