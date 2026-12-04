---
"jazz-tools": patch
---

Lift unpinned 1-FK `PolicyExpr::Exists` and `ExistsRel` read policies to NULL-safe `IN (SELECT ...)` subqueries (preserving Jazz's `IS` NULL-matches-NULL semantics for nullable FKs) so SQLite materializes the allowed key set once per statement instead of executing a correlated subquery per row.
