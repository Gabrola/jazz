//! Unpinned 1-FK `PolicyExpr::Exists` and `ExistsRel` → NULL-safe `IN (...)`
//! lifting, verifying SQLite plans, VM-step reductions, NULL-matches-NULL
//! (`IS`) semantics on nullable FKs, and safe interaction with `#6-PR2`
//! deferred `ANALYZE`.

use crate::common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{
    allow_all_policies, compile_schema, exists, outer_eq, read_and_allow_all_writes, session_eq,
};
use jazz::db::{
    Db, DbConfig, DbIdentity, InsertOptions, ReadOpts, block_on, set_lift_fk_exists,
    take_vm_steps_for_test,
};
use jazz::ids::{AuthorSubject, NodeUuid, RowUuid};
use jazz::query::{Query, col, eq, gte, lit, lte};
use jazz::records::Value;
use jazz::tools::public_schema::{
    RelationCmpOp, RelationColumnRef, RelationExpr, RelationPredicate, RelationValueRef,
};
use jazz::tools::{ColumnType, OpenTransactionId, PolicyExpr, SchemaBuilder, TableSchemaBuilder};

fn actor(seed: u8) -> AuthorSubject {
    AuthorSubject::for_test_bytes([seed; 16])
}

fn subject_value(who: AuthorSubject) -> Value {
    Value::String(who.principal_parts().1)
}

fn row_id(kind: u8, n: u32) -> RowUuid {
    let mut bytes = [kind; 16];
    bytes[12..].copy_from_slice(&n.to_be_bytes());
    RowUuid::from_bytes(bytes)
}

/// On 5,000 docs across 25 workspaces (250 memberships; `alice` in 2
/// workspaces = 400 visible rows):
/// 1. Unfiltered scan lifts `PolicyExpr::Exists` to `LIST SUBQUERY` (no
///    `CORRELATED SCALAR SUBQUERY`) and cuts SQLite VM steps dramatically.
/// 2. Narrow range query (`createdAt` matching 20 rows) after `tick()`
///    (`ANALYZE`) picks `docs__ix(createdAt)` + 1× `LIST SUBQUERY` instead of
///    scanning all 400 workspace rows.
/// 3. Single-row `id = $x` lookup keeps correlated `EXISTS`, and pinned
///    `workspaceId = $ws` keeps uncorrelated `SCALAR SUBQUERY`.
#[test]
fn unpinned_fk_exists_lifts_to_list_subquery_and_plays_well_with_analyze() {
    let schema = compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("workspaces")
                    .column("name", ColumnType::Text)
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("memberships")
                    .fk_column("workspaceId", "workspaces")
                    .column("user", ColumnType::Text)
                    .index_only(["workspaceId", "user"])
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("docs")
                    .fk_column("workspaceId", "workspaces")
                    .column("createdAt", ColumnType::Timestamp)
                    .index_only(["workspaceId", "createdAt"])
                    .policies(read_and_allow_all_writes(exists(
                        "memberships",
                        vec![
                            outer_eq("workspaceId", "workspaceId"),
                            session_eq("user", &["identity", "subject"]),
                        ],
                    ))),
            )
            .build(),
    );

    let db = block_on(Db::open(DbConfig::new(
        schema,
        DbIdentity {
            node: NodeUuid::from_bytes([0x81; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    let alice = actor(0xA1);

    let tx = OpenTransactionId::new();
    block_on(db.begin_mergeable(tx)).unwrap();
    for ws in 0..25u32 {
        block_on(db.tx_ref(tx).insert(
            "workspaces",
            BTreeMap::from([("name".to_owned(), Value::String(format!("ws-{ws}")))]),
            InsertOptions {
                row_id: Some(row_id(1, ws + 1)),
                ..Default::default()
            },
        ))
        .unwrap();
        for u in 0..10u32 {
            let who = if u == 0 && ws < 2 {
                alice
            } else {
                actor(0x20 + (u as u8))
            };
            block_on(db.tx_ref(tx).insert(
                "memberships",
                BTreeMap::from([
                    ("workspaceId".to_owned(), Value::Uuid(row_id(1, ws + 1).0)),
                    ("user".to_owned(), subject_value(who)),
                ]),
                InsertOptions {
                    row_id: Some(row_id(2, ws * 10 + u + 1)),
                    ..Default::default()
                },
            ))
            .unwrap();
        }
    }
    for i in 0..5_000u32 {
        let ws = (i % 25) + 1;
        block_on(db.tx_ref(tx).insert(
            "docs",
            BTreeMap::from([
                ("workspaceId".to_owned(), Value::Uuid(row_id(1, ws).0)),
                ("createdAt".to_owned(), Value::U64(1_000 + u64::from(i))),
            ]),
            InsertOptions {
                row_id: Some(row_id(3, i + 1)),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    block_on(db.commit_mergeable_handle(tx)).unwrap();
    // Run deferred ANALYZE on docs and memberships (1 table per tick).
    block_on(db.tick()).unwrap();
    block_on(db.tick()).unwrap();
    db.set_slow_query_threshold(Some(Duration::ZERO));

    // 1. Unfiltered scan: lifted IN cuts VM steps substantially vs correlated EXISTS.
    let all_docs = db.prepare_query(&Query::from("docs")).unwrap();
    set_lift_fk_exists(false);
    let _ = take_vm_steps_for_test();
    let ref_rows = block_on(db.all_for_identity(&all_docs, ReadOpts::default(), alice)).unwrap();
    let ref_steps = take_vm_steps_for_test();
    let _ = db.take_slow_queries();

    set_lift_fk_exists(true);
    let _ = take_vm_steps_for_test();
    let lifted_rows = block_on(db.all_for_identity(&all_docs, ReadOpts::default(), alice)).unwrap();
    let lifted_steps = take_vm_steps_for_test();
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(lifted_rows.len(), 400);
    assert_eq!(lifted_rows.len(), ref_rows.len());
    assert!(
        shapes[0].plan.contains("LIST SUBQUERY") && !shapes[0].plan.contains("CORRELATED"),
        "expected uncorrelated LIST SUBQUERY:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );
    assert!(
        lifted_steps * 5 < ref_steps,
        "lifted IN should drop VM steps >5x on unfiltered scan (ref={ref_steps}, lifted={lifted_steps})"
    );

    // 2. Narrow range query with ANALYZE: picks createdAt index + 1x LIST SUBQUERY.
    let narrow_range = db
        .prepare_query(
            &Query::from("docs")
                .filter(gte(col("createdAt"), lit(Value::U64(2_000))))
                .filter(lte(col("createdAt"), lit(Value::U64(2_024)))),
        )
        .unwrap();
    let range_rows =
        block_on(db.all_for_identity(&narrow_range, ReadOpts::default(), alice)).unwrap();
    assert_eq!(range_rows.len(), 2);
    let (range_shapes, _) = db.take_slow_queries();
    assert!(
        range_shapes[0].plan.contains("docs__ix(createdAt")
            && range_shapes[0].plan.contains("LIST SUBQUERY"),
        "with ANALYZE, narrow range must use createdAt index + LIST SUBQUERY:\nsql={}\nplan={}",
        range_shapes[0].sql,
        range_shapes[0].plan
    );

    // 3. Single-row id query stays correlated EXISTS (lift_row_keys == false).
    let by_id = db
        .prepare_query(&Query::from("docs").filter(eq(col("id"), lit(Value::Uuid(row_id(3, 1).0)))))
        .unwrap();
    let _ = block_on(db.all_for_identity(&by_id, ReadOpts::default(), alice)).unwrap();
    let (id_shapes, _) = db.take_slow_queries();
    assert!(
        !id_shapes[0].plan.contains("LIST SUBQUERY"),
        "id-narrowed read must not lift to LIST SUBQUERY:\nplan={}",
        id_shapes[0].plan
    );

    // 4. Pinned FK query stays uncorrelated SCALAR SUBQUERY (not LIST SUBQUERY).
    let by_ws = db
        .prepare_query(
            &Query::from("docs").filter(eq(col("workspaceId"), lit(Value::Uuid(row_id(1, 1).0)))),
        )
        .unwrap();
    let ws_rows = block_on(db.all_for_identity(&by_ws, ReadOpts::default(), alice)).unwrap();
    assert_eq!(ws_rows.len(), 200);
    let (ws_shapes, _) = db.take_slow_queries();
    assert!(
        ws_shapes[0].plan.contains("SCALAR SUBQUERY")
            && !ws_shapes[0].plan.contains("LIST SUBQUERY")
            && !ws_shapes[0].plan.contains("CORRELATED"),
        "pinned FK read must keep uncorrelated SCALAR SUBQUERY:\nplan={}",
        ws_shapes[0].plan
    );
}

/// Nullable FK columns must preserve Jazz's `IS` NULL-matches-NULL semantics
/// under lifting for both `PolicyExpr::Exists` and non-`id` `ExistsRel`:
/// `alice` (who holds a NULL-workspace membership) reads NULL-workspace rows
/// plus her real workspace rows; `bob` (only real workspace membership) never
/// reads NULL-workspace rows; `mallory` reads nothing.
#[test]
fn nullable_fk_lifting_preserves_null_matches_null_for_exists_and_exists_rel() {
    let rel_member = PolicyExpr::ExistsRel {
        rel: RelationExpr::Filter {
            input: Box::new(RelationExpr::TableScan {
                table: "memberships".into(),
                alias: None,
            }),
            predicate: RelationPredicate::And(vec![
                RelationPredicate::Cmp {
                    left: RelationColumnRef::unscoped("workspaceId"),
                    op: RelationCmpOp::Eq,
                    right: RelationValueRef::OuterColumn(RelationColumnRef::unscoped(
                        "workspaceId",
                    )),
                },
                RelationPredicate::Cmp {
                    left: RelationColumnRef::unscoped("user"),
                    op: RelationCmpOp::Eq,
                    right: RelationValueRef::SessionRef(vec!["identity".into(), "subject".into()]),
                },
            ]),
        },
    };

    let schema = compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("workspaces")
                    .column("name", ColumnType::Text)
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("memberships")
                    .nullable_fk_column("workspaceId", "workspaces")
                    .column("user", ColumnType::Text)
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("docs_exists")
                    .nullable_fk_column("workspaceId", "workspaces")
                    .column("title", ColumnType::Text)
                    .policies(read_and_allow_all_writes(exists(
                        "memberships",
                        vec![
                            outer_eq("workspaceId", "workspaceId"),
                            session_eq("user", &["identity", "subject"]),
                        ],
                    ))),
            )
            .table(
                TableSchemaBuilder::new("docs_rel")
                    .nullable_fk_column("workspaceId", "workspaces")
                    .column("title", ColumnType::Text)
                    .policies(read_and_allow_all_writes(rel_member)),
            )
            .build(),
    );

    let db = block_on(Db::open(DbConfig::new(
        schema,
        DbIdentity {
            node: NodeUuid::from_bytes([0x82; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    let alice = actor(0xA1);
    let bob = actor(0xB2);
    let mallory = actor(0xD4);
    let ws1 = row_id(1, 1);

    block_on(db.insert(
        "workspaces",
        BTreeMap::from([("name".to_owned(), Value::String("ws1".into()))]),
        InsertOptions {
            row_id: Some(ws1),
            ..Default::default()
        },
    ))
    .unwrap();
    // alice has ws1 AND NULL workspace membership; bob has only ws1; mallory has none.
    for (idx, ws, who) in [(1, Some(ws1), alice), (2, None, alice), (3, Some(ws1), bob)] {
        let ws_val = match ws {
            Some(id) => Value::Nullable(Some(Box::new(Value::Uuid(id.0)))),
            None => Value::Nullable(None),
        };
        block_on(db.insert(
            "memberships",
            BTreeMap::from([
                ("workspaceId".to_owned(), ws_val),
                ("user".to_owned(), subject_value(who)),
            ]),
            InsertOptions {
                row_id: Some(row_id(2, idx)),
                ..Default::default()
            },
        ))
        .unwrap();
    }

    for table in ["docs_exists", "docs_rel"] {
        for (idx, ws, title) in [(1, Some(ws1), "in-ws1"), (2, None, "null-ws")] {
            let ws_val = match ws {
                Some(id) => Value::Nullable(Some(Box::new(Value::Uuid(id.0)))),
                None => Value::Nullable(None),
            };
            block_on(db.insert(
                table,
                BTreeMap::from([
                    ("workspaceId".to_owned(), ws_val),
                    ("title".to_owned(), Value::String(title.into())),
                ]),
                InsertOptions {
                    row_id: Some(row_id(3, idx)),
                    ..Default::default()
                },
            ))
            .unwrap();
        }
    }

    db.set_slow_query_threshold(Some(Duration::ZERO));
    for table in ["docs_exists", "docs_rel"] {
        let prepared = db.prepare_query(&Query::from(table)).unwrap();
        for (who, expected_len) in [(alice, 2), (bob, 1), (mallory, 0)] {
            set_lift_fk_exists(false);
            let ref_ids: Vec<RowUuid> =
                block_on(db.all_for_identity(&prepared, ReadOpts::default(), who))
                    .unwrap()
                    .into_iter()
                    .map(|r| r.row_uuid())
                    .collect();
            let _ = db.take_slow_queries();

            set_lift_fk_exists(true);
            let lifted_ids: Vec<RowUuid> =
                block_on(db.all_for_identity(&prepared, ReadOpts::default(), who))
                    .unwrap()
                    .into_iter()
                    .map(|r| r.row_uuid())
                    .collect();
            let (shapes, _) = db.take_slow_queries();
            assert_eq!(
                lifted_ids.len(),
                expected_len,
                "table={table} actor={who:?}"
            );
            assert_eq!(lifted_ids, ref_ids, "table={table} actor={who:?}");
            assert!(
                shapes[0].plan.contains("LIST SUBQUERY") && !shapes[0].plan.contains("CORRELATED"),
                "nullable FK lift must use uncorrelated LIST SUBQUERY (+ uncorrelated NULL EXISTS):\n\
                 table={table}\nsql={}\nplan={}",
                shapes[0].sql,
                shapes[0].plan
            );
        }
    }
}
