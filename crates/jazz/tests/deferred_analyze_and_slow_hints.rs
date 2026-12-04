//! Deferred per-table `ANALYZE` on write-triggered ticks and low-selectivity
//! index hints in `SlowQuery::hint()`.

use crate::common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{allow_all_policies, compile_schema};
use jazz::db::{
    Db, DbConfig, DbIdentity, FileOptions, InsertOptions, ReadOpts, block_on,
    take_vm_steps_for_test,
};
use jazz::ids::{AuthorSubject, NodeUuid, RowUuid};
use jazz::query::{
    ArraySubquery, ArraySubqueryRequirement, OrderDirection, Query, col, eq, gte, lit, lte,
};
use jazz::records::Value;
use jazz::tools::{ColumnType, OpenTransactionId, SchemaBuilder, TableSchemaBuilder};

fn row_id(n: u32) -> RowUuid {
    let mut bytes = [0x42; 16];
    bytes[12..].copy_from_slice(&n.to_be_bytes());
    RowUuid::from_bytes(bytes)
}

fn docs_schema(composite: bool) -> jazz::schema::JazzSchema {
    let mut builder = TableSchemaBuilder::new("docs")
        .column("status", ColumnType::Text)
        .column("createdAt", ColumnType::Timestamp)
        .index_only(["status", "createdAt"])
        .policies(allow_all_policies());
    if composite {
        builder = builder.composite_index(["status", "createdAt"]);
    }
    compile_schema(&SchemaBuilder::new().table(builder).build())
}

fn seed_low_cardinality(db: &Db, active_rows: u32, archived_rows: u32) {
    let tx = OpenTransactionId::new();
    block_on(db.begin_mergeable(tx)).unwrap();
    for i in 0..active_rows {
        block_on(db.tx_ref(tx).insert(
            "docs",
            BTreeMap::from([
                ("status".to_owned(), Value::String("active".into())),
                ("createdAt".to_owned(), Value::U64(1_000 + u64::from(i))),
            ]),
            InsertOptions {
                row_id: Some(row_id(i + 1)),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    for j in 0..archived_rows {
        let idx = active_rows + j;
        block_on(db.tx_ref(tx).insert(
            "docs",
            BTreeMap::from([
                ("status".to_owned(), Value::String("archived".into())),
                ("createdAt".to_owned(), Value::U64(1_000 + u64::from(idx))),
            ]),
            InsertOptions {
                row_id: Some(row_id(idx + 1)),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    block_on(db.commit_mergeable_handle(tx)).unwrap();
}

/// On a table with a low-cardinality equality column (`status`: 6,000 `'active'`
/// + 100 `'archived'`) and a narrow range (`createdAt` matching 20 rows), SQLite
/// initially picks `docs__ix(status)` and scans all 6,000 entries (causing
/// `SlowQuery::hint()` to advise a composite index). After one write-triggered
/// `db.tick()` runs `ANALYZE "docs"`, the exact same cached prepared queries
/// (both default `ORDER BY id` and `ORDER BY createdAt DESC LIMIT 20`) switch
/// to `docs__ix(createdAt)` and drop SQLite VM steps by >25×.
///
/// ```text
/// 6,100 rows ──commit──► query (no stat1) ──► docs__ix(status) (high vm_steps, hint!)
///                          │
///                        tick() ──► ANALYZE "docs"
///                          │
///                        same cached query ──► docs__ix(createdAt) (>25× fewer vm_steps)
/// ```
#[test]
fn deferred_analyze_switches_low_cardinality_equality_plus_range_to_range_index() {
    let db = block_on(Db::open(DbConfig::new(
        docs_schema(false),
        DbIdentity {
            node: NodeUuid::from_bytes([0x71; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    seed_low_cardinality(&db, 6_000, 100);
    db.set_slow_query_threshold(Some(Duration::ZERO));

    let range_by_id = db
        .prepare_query(
            &Query::from("docs")
                .filter(eq(col("status"), lit(Value::String("active".into()))))
                .filter(gte(col("createdAt"), lit(Value::U64(4_000))))
                .filter(lte(col("createdAt"), lit(Value::U64(4_019)))),
        )
        .unwrap();
    let range_ordered_limit = db
        .prepare_query(
            &Query::from("docs")
                .filter(eq(col("status"), lit(Value::String("active".into()))))
                .filter(gte(col("createdAt"), lit(Value::U64(4_000))))
                .filter(lte(col("createdAt"), lit(Value::U64(4_019))))
                .order_by("createdAt", OrderDirection::Desc)
                .limit(20),
        )
        .unwrap();

    // Before tick() / ANALYZE: both queries pick docs__ix(status) and scan 6,000 entries.
    let _ = take_vm_steps_for_test();
    let rows_before_id = block_on(db.all(&range_by_id, ReadOpts::default())).unwrap();
    let steps_before_id = take_vm_steps_for_test();
    assert_eq!(rows_before_id.len(), 20);

    let rows_before_ord = block_on(db.all(&range_ordered_limit, ReadOpts::default())).unwrap();
    let steps_before_ord = take_vm_steps_for_test();
    assert_eq!(rows_before_ord.len(), 20);

    let (before_shapes, _) = db.take_slow_queries();
    assert_eq!(before_shapes.len(), 2);
    for shape in &before_shapes {
        assert!(
            shape.plan.contains("docs__ix(status"),
            "before ANALYZE SQLite should pick status index:\nplan={}",
            shape.plan
        );
        let hint = shape
            .hint()
            .unwrap_or_else(|| panic!("expected low-selectivity composite index hint: {shape:#?}"));
        assert!(hint.contains("composite index"), "{hint}");
    }

    // One tick runs ANALYZE "docs" and invalidates cached plans.
    block_on(db.tick()).unwrap();

    // Re-executing the exact same cached statements switches to docs__ix(createdAt).
    let _ = take_vm_steps_for_test();
    let rows_after_id = block_on(db.all(&range_by_id, ReadOpts::default())).unwrap();
    let steps_after_id = take_vm_steps_for_test();
    assert_eq!(rows_after_id.len(), 20);

    let rows_after_ord = block_on(db.all(&range_ordered_limit, ReadOpts::default())).unwrap();
    let steps_after_ord = take_vm_steps_for_test();
    assert_eq!(rows_after_ord.len(), 20);

    let (after_shapes, _) = db.take_slow_queries();
    assert_eq!(after_shapes.len(), 2);
    for shape in &after_shapes {
        assert!(
            shape.plan.contains("docs__ix(createdAt"),
            "after ANALYZE SQLite must switch to createdAt range index:\nplan={}",
            shape.plan
        );
        assert!(
            shape.hint().is_none(),
            "selective range scan should emit no low-selectivity hint: {shape:#?}"
        );
    }
    assert!(
        steps_after_id * 25 < steps_before_id,
        "ORDER BY id VM steps should drop >25x after ANALYZE (before={steps_before_id}, after={steps_after_id})"
    );
    assert!(
        steps_after_ord * 25 < steps_before_ord,
        "ORDER BY createdAt DESC LIMIT 20 VM steps should drop >25x after ANALYZE (before={steps_before_ord}, after={steps_after_ord})"
    );
}

/// Opening an existing SQLite store, reading from it, and ticking without any
/// writes must never create `sqlite_stat1` or alter `sqlite_master`.
#[test]
fn read_only_open_and_tick_never_runs_analyze() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let schema = docs_schema(false);
    {
        let db = block_on(Db::open_at(
            DbConfig::new(
                schema.clone(),
                DbIdentity {
                    node: NodeUuid::from_bytes([0x72; 16]),
                    author: AuthorSubject::SYSTEM,
                },
            ),
            &path,
            FileOptions::default(),
        ))
        .unwrap();
        // Write 300 rows without calling tick() -> no sqlite_stat1 yet.
        seed_low_cardinality(&db, 290, 10);
    }

    let objects = || -> Vec<(String, String)> {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT type, name FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = objects();
    assert!(
        !before.iter().any(|(_, name)| name == "sqlite_stat1"),
        "writes alone must not create sqlite_stat1"
    );

    // Reopen, read, and tick without writing: sqlite_master stays untouched.
    {
        let reopened = block_on(Db::open_at(
            DbConfig::new(
                schema,
                DbIdentity {
                    node: NodeUuid::from_bytes([0x72; 16]),
                    author: AuthorSubject::SYSTEM,
                },
            ),
            &path,
            FileOptions::default(),
        ))
        .unwrap();
        let prepared = reopened.prepare_query(&Query::from("docs")).unwrap();
        assert_eq!(
            block_on(reopened.all(&prepared, ReadOpts::default()))
                .unwrap()
                .len(),
            300
        );
        block_on(reopened.tick()).unwrap();
    }
    assert_eq!(
        objects(),
        before,
        "read-only reopen + tick must leave sqlite_master unchanged"
    );
}

/// On heavily skewed data (1 hot value of 5,000 rows plus 100 distinct rare
/// values), `sqlite_stat1`'s per-value mean is ~50 (< N/16), so even after
/// `ANALYZE` SQLite still picks `docs__ix(status)` for `ORDER BY id` —
/// `SlowQuery::hint()` surfaces the composite-index advice, and adding a
/// composite index `(status, createdAt)` resolves it with >25× fewer VM steps.
#[test]
fn skewed_equality_plus_range_advises_and_benefits_from_composite_index() {
    let seed_skewed = |db: &Db| {
        let tx = OpenTransactionId::new();
        block_on(db.begin_mergeable(tx)).unwrap();
        for i in 0..5_000u32 {
            block_on(db.tx_ref(tx).insert(
                "docs",
                BTreeMap::from([
                    ("status".to_owned(), Value::String("hot".into())),
                    ("createdAt".to_owned(), Value::U64(1_000 + u64::from(i))),
                ]),
                InsertOptions {
                    row_id: Some(row_id(i + 1)),
                    ..Default::default()
                },
            ))
            .unwrap();
        }
        for j in 0..100u32 {
            block_on(db.tx_ref(tx).insert(
                "docs",
                BTreeMap::from([
                    ("status".to_owned(), Value::String(format!("rare_{j}"))),
                    ("createdAt".to_owned(), Value::U64(7_000 + u64::from(j))),
                ]),
                InsertOptions {
                    row_id: Some(row_id(5_001 + j)),
                    ..Default::default()
                },
            ))
            .unwrap();
        }
        block_on(db.commit_mergeable_handle(tx)).unwrap();
    };

    let query = Query::from("docs")
        .filter(eq(col("status"), lit(Value::String("hot".into()))))
        .filter(gte(col("createdAt"), lit(Value::U64(3_000))))
        .filter(lte(col("createdAt"), lit(Value::U64(3_019))));

    let plain = block_on(Db::open(DbConfig::new(
        docs_schema(false),
        DbIdentity {
            node: NodeUuid::from_bytes([0x73; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    seed_skewed(&plain);
    block_on(plain.tick()).unwrap();
    plain.set_slow_query_threshold(Some(Duration::ZERO));
    let _ = take_vm_steps_for_test();
    assert_eq!(
        block_on(plain.all(&plain.prepare_query(&query).unwrap(), ReadOpts::default()))
            .unwrap()
            .len(),
        20
    );
    let plain_steps = take_vm_steps_for_test();
    let (plain_shapes, _) = plain.take_slow_queries();
    assert!(
        plain_shapes[0]
            .hint()
            .is_some_and(|h| h.contains("composite index")),
        "skewed single-column index scan should advise composite index: {:#?}",
        plain_shapes[0]
    );

    let composite = block_on(Db::open(DbConfig::new(
        docs_schema(true),
        DbIdentity {
            node: NodeUuid::from_bytes([0x74; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    seed_skewed(&composite);
    block_on(composite.tick()).unwrap();
    composite.set_slow_query_threshold(Some(Duration::ZERO));
    let _ = take_vm_steps_for_test();
    assert_eq!(
        block_on(composite.all(
            &composite.prepare_query(&query).unwrap(),
            ReadOpts::default()
        ))
        .unwrap()
        .len(),
        20
    );
    let composite_steps = take_vm_steps_for_test();
    let (composite_shapes, _) = composite.take_slow_queries();
    assert!(
        composite_shapes[0].hint().is_none(),
        "composite index scan should emit no hint: {:#?}",
        composite_shapes[0]
    );
    assert!(
        composite_steps * 25 < plain_steps,
        "composite index must drop VM steps >25x on skewed data (plain={plain_steps}, composite={composite_steps})"
    );
}

/// Paged nested child batches (`compile_children_batch` with `limit`) must
/// keep a single `CORRELATED LIST SUBQUERY` and direct `INTEGER PRIMARY KEY`
/// seek after `ANALYZE` populates `sqlite_stat1` (rather than splitting a
/// `(id, _branch)` row-value `IN` into a residual per-row subquery).
#[test]
fn paged_nested_child_batch_stays_single_subquery_after_analyze() {
    let schema = compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("workspaces")
                    .column("name", ColumnType::Text)
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("docs")
                    .fk_column("workspaceId", "workspaces")
                    .column("title", ColumnType::Text)
                    .index_only(["workspaceId"])
                    .policies(allow_all_policies()),
            )
            .build(),
    );
    let db = block_on(Db::open(DbConfig::new(
        schema,
        DbIdentity {
            node: NodeUuid::from_bytes([0x75; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();

    let ws_id = |n: u32| {
        let mut bytes = [0x11; 16];
        bytes[12..].copy_from_slice(&n.to_be_bytes());
        RowUuid::from_bytes(bytes)
    };
    let tx = OpenTransactionId::new();
    block_on(db.begin_mergeable(tx)).unwrap();
    for ws in 1..=20u32 {
        block_on(db.tx_ref(tx).insert(
            "workspaces",
            BTreeMap::from([("name".to_owned(), Value::String(format!("ws-{ws}")))]),
            InsertOptions {
                row_id: Some(ws_id(ws)),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    for i in 0..2_000u32 {
        let ws = (i % 20) + 1;
        block_on(db.tx_ref(tx).insert(
            "docs",
            BTreeMap::from([
                ("workspaceId".to_owned(), Value::Uuid(ws_id(ws).0)),
                ("title".to_owned(), Value::String(format!("doc-{i}"))),
            ]),
            InsertOptions {
                row_id: Some(row_id(i + 1)),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    block_on(db.commit_mergeable_handle(tx)).unwrap();
    // ANALYZE `docs` via deferred tick.
    block_on(db.tick()).unwrap();
    db.set_slow_query_threshold(Some(Duration::ZERO));

    let mut q = Query::from("workspaces").filter(eq(col("id"), lit(Value::Uuid(ws_id(1).0))));
    q.array_subqueries.push(ArraySubquery {
        column_name: "docs".into(),
        table: "docs".into(),
        outer_column: "id".into(),
        inner_column: "workspaceId".into(),
        select: None,
        filters: Vec::new(),
        order_by: Vec::new(),
        limit: Some(50),
        offset: 0,
        nested_arrays: Vec::new(),
        requirement: ArraySubqueryRequirement::Optional,
        partial: Vec::new(),
    });
    let prepared = db.prepare_query(&q).unwrap();
    let rows = block_on(db.all_nested(&prepared, ReadOpts::default(), None)).unwrap();
    assert_eq!(rows.len(), 1);
    let (shapes, _) = db.take_slow_queries();
    let child = shapes
        .iter()
        .find(|s| s.table == "docs")
        .unwrap_or_else(|| panic!("expected docs child shape in {shapes:#?}"));
    assert_eq!(
        child.plan.matches("CORRELATED LIST SUBQUERY").count(),
        1,
        "paged child batch must evaluate its correlated page subquery once, not per row:\nsql={}\nplan={}",
        child.sql,
        child.plan
    );
    assert!(
        child.plan.contains("INTEGER PRIMARY KEY"),
        "paged child batch must seek by rid INTEGER PRIMARY KEY:\nsql={}\nplan={}",
        child.sql,
        child.plan
    );
}
