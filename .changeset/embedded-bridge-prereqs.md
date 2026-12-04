---
"jazz-tools": patch
---

Fix authority-side serializable read validation (`ReadRecord`) to re-evaluate reads under the recording `AuthorSubject`, expose reusable RAII `Db::with_scoped_claims` and authority-side `Db::advise_for_view` APIs, and allow `explainReadClauses` to return a `Promise<ExplainedRows>`.
