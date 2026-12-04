---
"jazz-tools": patch
---

Speed up fresh store initialization for multi-version deployments by planning
the physical schema union across genesis and admitted versions into a single
`CREATE TABLE` pass (eliminating per-column `ALTER TABLE ADD COLUMN` schema
re-parses in SQLite), batching `sqlite_master` collision checks and enum tag
minting, and skipping empty-table `commit_seq.v1` scans on brand-new stores.
