---
"jazz-tools": patch
---

Memoize per-schema relation analysis (`cachedAnalyzeRelations`) and per-table column lookup maps across query translation and row transformation, avoiding O(tables × columns) schema rescans on every query.
