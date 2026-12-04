---
"jazz-tools": patch
---

Fold 0-row session policy predicates (`SessionCmp`, `SessionInList`) at SQL compile time with exact SQLite comparison semantics, simplify constant boolean policy branches while preserving table dependencies and validation checks, propagate pinned filter values through `Predicate::All`, `PolicyExpr::Inherits`, `InheritsReferencing`, union arms, and single-parent child subqueries, and factor shared leaf `EXISTS` subqueries across `OR` policy arms.
