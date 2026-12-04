---
"jazz-tools": patch
---

Run deferred per-table SQLite `ANALYZE` during write-triggered `Db::tick()` calls (at most one table per tick, never on open or read-only ticks) so SQLite picks selective range/order indexes over low-cardinality equality indexes, and report `vm_steps` in `SlowQuery` with composite-index hints when a secondary index search checks far more entries than it returns.
