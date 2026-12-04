//! Compile-time folding of 0-row session predicates (`SessionCmp`,
//! `SessionInList`), constant boolean simplification, pin-hoisting across
//! `Predicate::All` / `Inherits` / union arms / child subqueries, and common
//! leaf `EXISTS` factoring.

use crate::common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{
    allow_all_policies, compile_schema, exists, outer_eq, read_and_allow_all_writes, session_eq,
};
use jazz::db::{
    Db, DbConfig, DbIdentity, InsertOptions, ReadOpts, SubscriptionEvent, block_on,
    set_fold_policy_constants, set_hoist_pinned_policies, set_lift_fk_exists,
};
use jazz::ids::{AuthorSubject, NodeUuid, RowUuid};
use jazz::query::{
    ArraySubquery, ArraySubqueryRequirement, OrderDirection, Predicate, Query, RelationOrderBy,
    RelationQuery, col, eq, lit,
};
use jazz::records::Value as CoreValue;
use jazz::schema::JazzSchema;
use jazz::tools::public_schema::{
    RelationCmpOp, RelationColumnRef, RelationExpr, RelationPredicate, RelationProjectColumn,
    RelationProjectExpr, RelationRowIdRef, RelationUnionArm, RelationValueRef,
};
use jazz::tools::{
    CmpOp, ColumnType, Operation, PolicyExpr, SchemaBuilder, TablePolicies, TableSchemaBuilder,
    Value,
};

fn actor(seed: u8) -> AuthorSubject {
    AuthorSubject::for_test_bytes([seed; 16])
}

fn subject_value(who: AuthorSubject) -> CoreValue {
    CoreValue::String(who.principal_parts().1)
}

fn row_id(kind: u8, n: u8) -> RowUuid {
    RowUuid::from_bytes([kind, n, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn claim_map(pairs: &[(&str, CoreValue)]) -> BTreeMap<String, CoreValue> {
    pairs
        .iter()
        .map(|(k, v)| (format!("\0claims:{k}"), v.clone()))
        .collect()
}

fn member_exists() -> PolicyExpr {
    exists(
        "memberships",
        vec![
            outer_eq("workspaceId", "workspaceId"),
            session_eq("user", &["identity", "subject"]),
        ],
    )
}

fn fixture_schema() -> JazzSchema {
    let admin_claim = || PolicyExpr::SessionCmp {
        path: vec!["claims".into(), "role".into()],
        op: CmpOp::Eq,
        value: Value::Text("admin".into()),
    };
    let paid_tier = || PolicyExpr::SessionInList {
        path: vec!["claims".into(), "tier".into()],
        values: vec![Value::Text("pro".into()), Value::Text("enterprise".into())],
    };

    compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("workspaces")
                    .column("name", ColumnType::Text)
                    .policies(read_and_allow_all_writes(exists(
                        "memberships",
                        vec![
                            outer_eq("workspaceId", "id"),
                            session_eq("user", &["identity", "subject"]),
                        ],
                    ))),
            )
            .table(
                TableSchemaBuilder::new("memberships")
                    .fk_column("workspaceId", "workspaces")
                    .column("user", ColumnType::Text)
                    .policies(allow_all_policies()),
            )
            .table(
                TableSchemaBuilder::new("docs_admin_or_member")
                    .fk_column("workspaceId", "workspaces")
                    .column("status", ColumnType::Text)
                    .policies(read_and_allow_all_writes(PolicyExpr::Or(vec![
                        admin_claim(),
                        member_exists(),
                    ]))),
            )
            .table(
                TableSchemaBuilder::new("docs_tier_and_member")
                    .fk_column("workspaceId", "workspaces")
                    .column("status", ColumnType::Text)
                    .policies(read_and_allow_all_writes(PolicyExpr::And(vec![
                        paid_tier(),
                        PolicyExpr::Not(Box::new(PolicyExpr::SessionCmp {
                            path: vec!["claims".into(), "blocked".into()],
                            op: CmpOp::Eq,
                            value: Value::Boolean(true),
                        })),
                        member_exists(),
                    ]))),
            )
            .table(
                TableSchemaBuilder::new("docs_factored")
                    .fk_column("workspaceId", "workspaces")
                    .column("kind", ColumnType::Text)
                    .policies(read_and_allow_all_writes(PolicyExpr::Or(vec![
                        PolicyExpr::And(vec![
                            PolicyExpr::Cmp {
                                column: "kind".into(),
                                op: CmpOp::Eq,
                                value: jazz::tools::PolicyValue::Literal(Value::Text("a".into())),
                            },
                            member_exists(),
                        ]),
                        PolicyExpr::And(vec![
                            PolicyExpr::Cmp {
                                column: "kind".into(),
                                op: CmpOp::Eq,
                                value: jazz::tools::PolicyValue::Literal(Value::Text("b".into())),
                            },
                            member_exists(),
                        ]),
                        PolicyExpr::And(vec![
                            PolicyExpr::Cmp {
                                column: "kind".into(),
                                op: CmpOp::Eq,
                                value: jazz::tools::PolicyValue::Literal(Value::Text("c".into())),
                            },
                            member_exists(),
                        ]),
                    ]))),
            )
            .table(
                TableSchemaBuilder::new("docs_inherits")
                    .fk_column("workspaceId", "workspaces")
                    .column("title", ColumnType::Text)
                    .policies(
                        TablePolicies::new()
                            .with_select(PolicyExpr::Inherits {
                                operation: Operation::Select,
                                via_column: "workspaceId".into(),
                                max_depth: None,
                            })
                            .with_insert(PolicyExpr::True),
                    ),
            )
            .build(),
    )
}

fn seed_db() -> (
    Db,
    RowUuid,
    RowUuid,
    AuthorSubject,
    AuthorSubject,
    AuthorSubject,
    AuthorSubject,
) {
    let db = block_on(Db::open(DbConfig::new(
        fixture_schema(),
        DbIdentity {
            node: NodeUuid::from_bytes([0x61; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    let alice = actor(0xA1);
    let bob = actor(0xB2);
    let carol = actor(0xC3);
    let mallory = actor(0xD4);
    let ws1 = row_id(1, 1);
    let ws2 = row_id(1, 2);

    for (ws, name) in [(ws1, "ws1"), (ws2, "ws2")] {
        block_on(db.insert(
            "workspaces",
            BTreeMap::from([("name".to_owned(), CoreValue::String(name.into()))]),
            InsertOptions {
                row_id: Some(ws),
                ..Default::default()
            },
        ))
        .unwrap();
    }
    // bob is a member of ws1; alice is not a member of any workspace (relies on admin claim).
    block_on(db.insert(
        "memberships",
        BTreeMap::from([
            ("workspaceId".to_owned(), CoreValue::Uuid(ws1.0)),
            ("user".to_owned(), subject_value(bob)),
        ]),
        InsertOptions {
            row_id: Some(row_id(2, 1)),
            ..Default::default()
        },
    ))
    .unwrap();

    for (i, (ws, status, kind)) in [
        (ws1, "open", "a"),
        (ws1, "closed", "b"),
        (ws1, "open", "z"),
        (ws2, "open", "c"),
    ]
    .into_iter()
    .enumerate()
    {
        let n = (i + 1) as u8;
        block_on(db.insert(
            "docs_admin_or_member",
            BTreeMap::from([
                ("workspaceId".to_owned(), CoreValue::Uuid(ws.0)),
                ("status".to_owned(), CoreValue::String(status.into())),
            ]),
            InsertOptions {
                row_id: Some(row_id(3, n)),
                ..Default::default()
            },
        ))
        .unwrap();
        block_on(db.insert(
            "docs_tier_and_member",
            BTreeMap::from([
                ("workspaceId".to_owned(), CoreValue::Uuid(ws.0)),
                ("status".to_owned(), CoreValue::String(status.into())),
            ]),
            InsertOptions {
                row_id: Some(row_id(4, n)),
                ..Default::default()
            },
        ))
        .unwrap();
        block_on(db.insert(
            "docs_factored",
            BTreeMap::from([
                ("workspaceId".to_owned(), CoreValue::Uuid(ws.0)),
                ("kind".to_owned(), CoreValue::String(kind.into())),
            ]),
            InsertOptions {
                row_id: Some(row_id(5, n)),
                ..Default::default()
            },
        ))
        .unwrap();
        block_on(db.insert(
            "docs_inherits",
            BTreeMap::from([
                ("workspaceId".to_owned(), CoreValue::Uuid(ws.0)),
                ("title".to_owned(), CoreValue::String(format!("doc-{n}"))),
            ]),
            InsertOptions {
                row_id: Some(row_id(6, n)),
                ..Default::default()
            },
        ))
        .unwrap();
    }

    (db, ws1, ws2, alice, bob, carol, mallory)
}

/// Folded policy compilation must produce the exact same visible rows as the
/// unfolded reference across admin, member, null/missing-claim, and blocked
/// actors (`alice`, `bob`, `carol`, `mallory`), and must preserve table
/// dependencies so live subscriptions still wake on membership changes after
/// claims transition away from admin:
///
/// ```text
/// alice (role=admin) ──subscribe──► folded to "1" (memberships dep kept)
/// alice ──claims=member──► 0 rows ──insert membership(ws2)──► wakes with ws2 row
/// ```
#[test]
fn session_folding_matches_unfolded_reads_and_preserves_live_dependencies() {
    let (db, ws1, ws2, alice, bob, carol, mallory) = seed_db();

    block_on(db.set_identity_claims(
        alice,
        claim_map(&[
            ("role", CoreValue::String("admin".into())),
            ("tier", CoreValue::String("pro".into())),
        ]),
    ));
    block_on(db.set_identity_claims(
        bob,
        claim_map(&[
            ("role", CoreValue::String("member".into())),
            ("tier", CoreValue::String("enterprise".into())),
            ("blocked", CoreValue::Bool(false)),
        ]),
    ));
    block_on(db.set_identity_claims(
        carol,
        claim_map(&[
            ("role", CoreValue::Nullable(None)),
            ("tier", CoreValue::Nullable(None)),
        ]),
    ));
    block_on(db.set_identity_claims(
        mallory,
        claim_map(&[
            ("role", CoreValue::String("member".into())),
            ("tier", CoreValue::String("pro".into())),
            ("blocked", CoreValue::Bool(true)),
        ]),
    ));

    let queries = [
        Query::from("docs_admin_or_member"),
        Query::from("docs_admin_or_member").filter(Predicate::All(vec![
            eq(col("workspaceId"), lit(CoreValue::Uuid(ws1.0))),
            eq(col("status"), lit(CoreValue::String("open".into()))),
        ])),
        Query::from("docs_tier_and_member"),
        Query::from("docs_factored"),
        Query::from("docs_inherits"),
        Query::from("docs_inherits").filter(eq(col("workspaceId"), lit(CoreValue::Uuid(ws1.0)))),
    ];

    for query in &queries {
        let prepared = db.prepare_query(query).unwrap();
        for who in [alice, bob, carol, mallory] {
            set_fold_policy_constants(false);
            set_hoist_pinned_policies(false);
            let reference: Vec<RowUuid> =
                block_on(db.all_for_identity(&prepared, ReadOpts::default(), who))
                    .unwrap()
                    .into_iter()
                    .map(|r| r.row_uuid())
                    .collect();

            set_fold_policy_constants(true);
            set_hoist_pinned_policies(true);
            let optimized: Vec<RowUuid> =
                block_on(db.all_for_identity(&prepared, ReadOpts::default(), who))
                    .unwrap()
                    .into_iter()
                    .map(|r| r.row_uuid())
                    .collect();
            assert_eq!(optimized, reference, "query={query:?} actor={who:?}");
        }
    }

    // Live dependency check: alice starts as admin (policy folds to "1"),
    // transitions to member (0 rows), then gains ws2 membership and must wake.
    let prepared = db
        .prepare_query(&Query::from("docs_admin_or_member"))
        .unwrap();
    let mut stream =
        block_on(db.subscribe_for_identity(&prepared, ReadOpts::default(), alice)).unwrap();
    let mut visible = match stream.try_next_event().expect("initial delta") {
        SubscriptionEvent::Delta { added, .. } => added.len(),
        other => panic!("expected delta, got {other:?}"),
    };
    assert_eq!(visible, 4, "admin sees all 4 docs");

    block_on(db.set_identity_claims(
        alice,
        claim_map(&[("role", CoreValue::String("member".into()))]),
    ));
    block_on(db.tick()).unwrap();
    while let Some(event) = stream.try_next_event() {
        if let SubscriptionEvent::Delta {
            reset,
            added,
            removed,
            ..
        } = event
        {
            if reset {
                visible = added.len();
            } else {
                visible = visible + added.len() - removed.len();
            }
        }
    }
    assert_eq!(visible, 0, "after losing admin claim, alice sees 0 docs");

    block_on(db.insert(
        "memberships",
        BTreeMap::from([
            ("workspaceId".to_owned(), CoreValue::Uuid(ws2.0)),
            ("user".to_owned(), subject_value(alice)),
        ]),
        InsertOptions {
            row_id: Some(row_id(2, 2)),
            ..Default::default()
        },
    ))
    .unwrap();
    block_on(db.tick()).unwrap();
    while let Some(event) = stream.try_next_event() {
        if let SubscriptionEvent::Delta {
            reset,
            added,
            removed,
            ..
        } = event
        {
            if reset {
                visible = added.len();
            } else {
                visible = visible + added.len() - removed.len();
            }
        }
    }
    assert_eq!(
        visible, 1,
        "adding ws2 membership wakes alice's subscription after admin->member claim change"
    );
}

/// Inspect SQLite's compiled SQL and query plans via the slow-query log
/// (`threshold = 0`) to verify:
/// 1. Admin `SessionCmp` bypass eliminates `EXISTS`/`SUBQUERY` completely.
/// 2. Denied `SessionInList` / `Not(SessionCmp)` short-circuits to `"0"` with zero subqueries.
/// 3. `Predicate::All` (`a.and(b)`), `PolicyExpr::Inherits`, union arms, and
///    single-parent child subqueries hoist pinned columns to uncorrelated
///    `SCALAR SUBQUERY` (no `CORRELATED SCALAR SUBQUERY`).
/// 4. Duplicate leaf `EXISTS` across 3 `OR` arms factor into 1 `EXISTS`.
#[test]
fn folded_policies_hoisted_pins_and_factored_exists_simplify_query_plans() {
    let (db, ws1, _ws2, alice, bob, carol, _mallory) = seed_db();
    block_on(db.set_identity_claims(
        alice,
        claim_map(&[("role", CoreValue::String("admin".into()))]),
    ));
    block_on(db.set_identity_claims(
        bob,
        claim_map(&[("role", CoreValue::String("member".into()))]),
    ));
    block_on(db.set_identity_claims(
        carol,
        claim_map(&[("tier", CoreValue::String("free".into()))]),
    ));
    db.set_slow_query_threshold(Some(Duration::ZERO));

    // 1. Admin bypass: zero SUBQUERY / zero EXISTS.
    let q_admin = db
        .prepare_query(&Query::from("docs_admin_or_member"))
        .unwrap();
    let rows = block_on(db.all_for_identity(&q_admin, ReadOpts::default(), alice)).unwrap();
    assert_eq!(rows.len(), 4);
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(shapes.len(), 1);
    assert!(
        !shapes[0].plan.contains("SUBQUERY") && !shapes[0].sql.contains("EXISTS"),
        "admin bypass must eliminate EXISTS subquery:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );

    // 2. Denied session (`tier = 'free'` fails `SessionInList`): zero SUBQUERY / zero EXISTS.
    let q_denied = db
        .prepare_query(&Query::from("docs_tier_and_member"))
        .unwrap();
    let rows = block_on(db.all_for_identity(&q_denied, ReadOpts::default(), carol)).unwrap();
    assert_eq!(rows.len(), 0);
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(shapes.len(), 1);
    assert!(
        !shapes[0].plan.contains("SUBQUERY") && !shapes[0].sql.contains("EXISTS"),
        "denied SessionInList AND EXISTS must fold to 0 with no subquery:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );

    // 3. Predicate::All (`eq(workspaceId).and(eq(status))`) hoists pin to uncorrelated SCALAR SUBQUERY.
    let q_all_pin = db
        .prepare_query(
            &Query::from("docs_admin_or_member").filter(Predicate::All(vec![
                eq(col("workspaceId"), lit(CoreValue::Uuid(ws1.0))),
                eq(col("status"), lit(CoreValue::String("open".into()))),
            ])),
        )
        .unwrap();
    let rows = block_on(db.all_for_identity(&q_all_pin, ReadOpts::default(), bob)).unwrap();
    assert_eq!(rows.len(), 2);
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(shapes.len(), 1);
    assert!(
        !shapes[0].plan.contains("CORRELATED"),
        "Predicate::All must hoist workspaceId pin:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );

    // 4. PolicyExpr::Inherits hoists pinned `workspaceId` to uncorrelated SCALAR SUBQUERY.
    let q_inherits = db
        .prepare_query(
            &Query::from("docs_inherits")
                .filter(eq(col("workspaceId"), lit(CoreValue::Uuid(ws1.0)))),
        )
        .unwrap();
    let rows = block_on(db.all_for_identity(&q_inherits, ReadOpts::default(), bob)).unwrap();
    assert_eq!(rows.len(), 3);
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(shapes.len(), 1);
    assert!(
        !shapes[0].plan.contains("CORRELATED"),
        "PolicyExpr::Inherits must hoist pinned via_column:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );

    // 5. compile_union arms hoist pinned `workspaceId` to uncorrelated SCALAR SUBQUERY.
    let arm_for = |status: &str| RelationExpr::Project {
        input: Box::new(RelationExpr::Filter {
            input: Box::new(RelationExpr::TableScan {
                table: "docs_admin_or_member".into(),
                alias: None,
            }),
            predicate: RelationPredicate::And(vec![
                RelationPredicate::Cmp {
                    left: RelationColumnRef {
                        scope: Some("docs_admin_or_member".into()),
                        column: "workspaceId".into(),
                    },
                    op: RelationCmpOp::Eq,
                    right: RelationValueRef::literal(Value::Uuid(jazz::object::ObjectId(
                        ws1.0.into(),
                    ))),
                },
                RelationPredicate::Cmp {
                    left: RelationColumnRef {
                        scope: Some("docs_admin_or_member".into()),
                        column: "status".into(),
                    },
                    op: RelationCmpOp::Eq,
                    right: RelationValueRef::literal(Value::Text(status.into())),
                },
            ]),
        }),
        columns: ["id", "workspaceId", "status"]
            .iter()
            .map(|c| RelationProjectColumn {
                alias: (*c).into(),
                expr: if *c == "id" {
                    RelationProjectExpr::RowId(RelationRowIdRef::Current)
                } else {
                    RelationProjectExpr::Column(RelationColumnRef {
                        scope: Some("docs_admin_or_member".into()),
                        column: (*c).into(),
                    })
                },
            })
            .collect(),
    };
    let mut union_query = Query::from("docs_admin_or_member");
    union_query.relation = Some(RelationQuery {
        rel: RelationExpr::OrderBy {
            input: Box::new(RelationExpr::Union {
                inputs: vec![
                    RelationUnionArm {
                        label: "open".into(),
                        input: arm_for("open"),
                    },
                    RelationUnionArm {
                        label: "closed".into(),
                        input: arm_for("closed"),
                    },
                ],
            }),
            terms: vec![RelationOrderBy {
                column: RelationColumnRef {
                    scope: Some("docs_admin_or_member".into()),
                    column: "status".into(),
                },
                direction: OrderDirection::Asc,
            }],
        },
    });
    let prepared_union = db.prepare_query(&union_query).unwrap();
    let rows = block_on(db.all_for_identity(&prepared_union, ReadOpts::default(), bob)).unwrap();
    assert_eq!(rows.len(), 3);
    let (shapes, _) = db.take_slow_queries();
    assert_eq!(shapes.len(), 1);
    assert!(
        !shapes[0].plan.contains("CORRELATED"),
        "compile_union arms must hoist pinned columns:\nsql={}\nplan={}",
        shapes[0].sql,
        shapes[0].plan
    );

    // 6. compile_children (`Parents::One`) hoists child FK pin (`workspaceId = ?1`).
    let child_subquery = ArraySubquery {
        column_name: "docs".into(),
        table: "docs_admin_or_member".into(),
        outer_column: "id".into(),
        inner_column: "workspaceId".into(),
        select: None,
        filters: Vec::new(),
        order_by: Vec::new(),
        limit: Some(10),
        offset: 0,
        nested_arrays: Vec::new(),
        requirement: ArraySubqueryRequirement::Optional,
        partial: Vec::new(),
    };
    let mut q_children =
        Query::from("workspaces").filter(eq(col("id"), lit(CoreValue::Uuid(ws1.0))));
    q_children.array_subqueries.push(child_subquery);
    let prepared_children = db.prepare_query(&q_children).unwrap();
    let nested =
        block_on(db.all_nested(&prepared_children, ReadOpts::default(), Some(bob))).unwrap();
    assert_eq!(nested.len(), 1);
    let (shapes, _) = db.take_slow_queries();
    let child_shape = shapes
        .iter()
        .find(|s| s.table == "docs_admin_or_member")
        .unwrap_or_else(|| panic!("expected child shape in {shapes:#?}"));
    let exists_body = child_shape
        .sql
        .split_once("EXISTS (")
        .expect("child policy EXISTS")
        .1;
    assert!(
        exists_body.contains("unhex(_p.value)") && !exists_body.contains("IS t."),
        "child subquery must hoist inner_column pin to parent expression instead of child row `t`:\nsql={}\nplan={}",
        child_shape.sql,
        child_shape.plan
    );

    // 7. Leaf EXISTS factoring: 3 OR arms sharing `member_exists()` collapse 3 -> 1
    // (both with FK-EXISTS lifting off as EXISTS, and with lifting on as IN subqueries).
    let q_factored = db.prepare_query(&Query::from("docs_factored")).unwrap();
    set_lift_fk_exists(false);
    set_fold_policy_constants(false);
    let unfolded_rows =
        block_on(db.all_for_identity(&q_factored, ReadOpts::default(), bob)).unwrap();
    let (unfolded_shapes, _) = db.take_slow_queries();
    let unfolded_exists = unfolded_shapes[0].sql.matches("EXISTS").count();
    assert_eq!(unfolded_exists, 3, "unfolded SQL should emit 3 EXISTS");

    set_fold_policy_constants(true);
    let folded_rows = block_on(db.all_for_identity(&q_factored, ReadOpts::default(), bob)).unwrap();
    let (folded_shapes, _) = db.take_slow_queries();
    let folded_exists = folded_shapes[0].sql.matches("EXISTS").count();
    assert_eq!(folded_rows.len(), unfolded_rows.len());
    assert_eq!(
        folded_exists, 1,
        "factored SQL must collapse 3 identical EXISTS into 1:\nsql={}\nplan={}",
        folded_shapes[0].sql, folded_shapes[0].plan
    );

    // With FK-EXISTS lifting re-enabled, the single factored EXISTS lifts to a single IN subquery.
    set_lift_fk_exists(true);
    let lifted_rows = block_on(db.all_for_identity(&q_factored, ReadOpts::default(), bob)).unwrap();
    let (lifted_shapes, _) = db.take_slow_queries();
    assert_eq!(lifted_rows.len(), unfolded_rows.len());
    assert_eq!(
        lifted_shapes[0].sql.matches("IN (SELECT").count(),
        1,
        "factored + lifted SQL should emit 1 IN subquery:\nsql={}\nplan={}",
        lifted_shapes[0].sql,
        lifted_shapes[0].plan
    );
}
