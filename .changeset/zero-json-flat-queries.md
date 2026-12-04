---
"jazz-tools": patch
---

Eliminate intermediate `JSON.stringify` / `JSON.parse` round-trips between `QueryBuilder`, `Db`, `translateQuery`, and native/embedded runtimes for flat reads (`db.one`, `db.all`, and in-transaction reads).
