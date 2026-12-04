//! Process-wide compiled schema caching, byte-exact JSON schema decoding, and
//! fused deployable-policy error precedence.

use jazz::db::{Db, DbConfig, DbIdentity, InsertOptions, ReadOpts, block_on};
use jazz::ids::{AuthorSubject, NodeUuid};
use jazz::model::public_schema_convert::{
    check_deployable_policies, compiled_schema_cache_misses_for_testing, decode_public_schema_json,
};
use jazz::query::Query;
use jazz::schema::JazzSchema;
use jazz::tools::deployment::artifact::system_tables::{MEMBERS, SPACES, with_e2ee_fragment};
use jazz::tools::public_schema::{
    ColumnDescriptor, PolicyExpr, Schema as PublicSchema, TableName, TablePolicies,
};
use jazz::tools::{
    CmpOp, ColumnType, Operation, PolicyValue, SchemaBuilder, TableSchemaBuilder, Value,
};

fn open_db(schema: JazzSchema, seed: u8) -> Db {
    block_on(Db::open_history_complete(DbConfig::new(
        schema,
        DbIdentity {
            node: NodeUuid::from_bytes([seed; 16]),
            author: AuthorSubject::for_test_bytes([seed; 16]),
        },
    )))
    .unwrap()
}

/// Compiling the same public schema or decoding identical JSON schema bytes
/// reuses the cached `Arc<JazzSchemaInner>` (sharing cached `version_id()`),
/// while schemas that differ in defaults or policies never alias in the cache
/// and enforce their own behavior when alice and bob open stores.
///
/// Uses `ptr_eq_for_testing` and `compiled_schema_cache_misses_for_testing`
/// (white-box cache observations) alongside public `Db` operations because
/// cache reuse is intentionally invisible to query outputs.
#[test]
fn compiled_schema_and_json_decode_caches_reuse_identical_and_separate_distinct_schemas() {
    let base_schema = |table: &str, default_score: f64, allow_read: bool| {
        SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new(table)
                    .column("title", ColumnType::Text)
                    .column_with_default("score", ColumnType::Double, Value::Double(default_score))
                    .policies(
                        TablePolicies::new()
                            .with_select(if allow_read {
                                PolicyExpr::True
                            } else {
                                PolicyExpr::False
                            })
                            .with_insert(PolicyExpr::True),
                    ),
            )
            .build()
    };

    // Unique table name avoids colliding with parallel tests in the shared cache.
    let s_allow = base_schema("cache_probe_docs_allow_1", 0.0, true);
    let misses_before = compiled_schema_cache_misses_for_testing();
    let compiled_a = JazzSchema::new(&s_allow).unwrap();
    let misses_after_first = compiled_schema_cache_misses_for_testing();
    assert!(
        misses_after_first > misses_before,
        "first compile of a novel schema must miss the cache"
    );

    let compiled_b = JazzSchema::new(&s_allow).unwrap();
    assert!(
        compiled_a.ptr_eq_for_testing(&compiled_b),
        "second JazzSchema::new of an equal schema must return the cached Arc"
    );
    assert_eq!(compiled_a.version_id(), compiled_b.version_id());
    assert!(compiled_a.ptr_eq_for_testing(&compiled_a.clone()));

    // Byte-exact JSON decode cache hits on identical bytes and misses on distinct JSON.
    let bytes_allow = serde_json::to_vec(&s_allow).unwrap();
    let decoded_a = decode_public_schema_json(&bytes_allow).unwrap();
    let decoded_b = decode_public_schema_json(&bytes_allow).unwrap();
    assert!(
        decoded_a.ptr_eq_for_testing(&decoded_b),
        "repeated decode_public_schema_json on identical bytes must hit the decode cache"
    );
    assert!(
        decoded_a.ptr_eq_for_testing(&compiled_a),
        "JSON decode of the same schema reuses the compiled JazzSchema cache"
    );

    // Same table/columns/types, but different policy: must NOT alias.
    let s_deny = base_schema("cache_probe_docs_allow_1", 0.0, false);
    let compiled_deny = JazzSchema::new(&s_deny).unwrap();
    assert!(!compiled_a.ptr_eq_for_testing(&compiled_deny));
    assert_ne!(compiled_a, compiled_deny);

    let bytes_deny = serde_json::to_vec(&s_deny).unwrap();
    let decoded_deny = decode_public_schema_json(&bytes_deny).unwrap();
    assert!(!decoded_a.ptr_eq_for_testing(&decoded_deny));
    assert!(decoded_deny.ptr_eq_for_testing(&compiled_deny));

    // Same table/columns/types/policy, but -0.0 vs 0.0 default (bitwise Value equality): must NOT alias.
    let s_neg_zero = base_schema("cache_probe_docs_allow_1", -0.0, true);
    let compiled_neg_zero = JazzSchema::new(&s_neg_zero).unwrap();
    assert!(!compiled_a.ptr_eq_for_testing(&compiled_neg_zero));

    // End-to-end check: alice opens with the allow schema and reads her row
    // under policy enforcement; bob opens with the deny schema and sees nothing.
    let alice_id = AuthorSubject::for_test_bytes([1; 16]);
    let bob_id = AuthorSubject::for_test_bytes([2; 16]);
    let alice = open_db(decoded_a, 1);
    let bob = open_db(decoded_deny, 2);
    let row = std::collections::BTreeMap::from([(
        "title".to_owned(),
        jazz::records::Value::String("hello".into()),
    )]);
    block_on(alice.insert(
        "cache_probe_docs_allow_1",
        row.clone(),
        InsertOptions::default(),
    ))
    .unwrap();
    block_on(bob.insert("cache_probe_docs_allow_1", row, InsertOptions::default())).unwrap();

    let query = Query::from("cache_probe_docs_allow_1");
    let alice_rows = block_on(alice.all_for_identity(
        &alice.prepare_query(&query).unwrap(),
        ReadOpts::default(),
        alice_id,
    ))
    .unwrap();
    let bob_rows = block_on(bob.all_for_identity(
        &bob.prepare_query(&query).unwrap(),
        ReadOpts::default(),
        bob_id,
    ))
    .unwrap();
    assert_eq!(alice_rows.len(), 1);
    assert_eq!(bob_rows.len(), 0);
}

/// Fusing `check_deployable_policies` into one pass per slot preserves the
/// exact refusal precedence across slots and within a single slot, regardless
/// of AST order:
///
/// ```text
/// rank 0: system-only node on any app table slot (e.g. delete.using)
/// rank 1: read-side InheritsFrom (select.using)
/// rank 2 (per slot):
///   0: removed authMode ("local-first")
///   1: nested exists referencing __jazz_outer_row
///   2: nested InheritsFrom
///   3: misplaced InsertedByThisTransaction
///   4: non-scalar InheritsFrom address column
/// ```
///
/// Calls `check_deployable_policies` directly because several combinations
/// target system-table shapes that the high-level deployment fragment does not
/// emit together.
#[test]
fn check_deployable_policies_preserves_error_precedence_in_single_pass() {
    let removed_auth = || PolicyExpr::SessionCmp {
        path: vec!["authMode".into()],
        op: CmpOp::Eq,
        value: Value::Text("local-first".into()),
    };
    let nested_outer_row = || PolicyExpr::Exists {
        table: "projects".into(),
        condition: Box::new(PolicyExpr::Exists {
            table: "projects".into(),
            condition: Box::new(PolicyExpr::Cmp {
                column: "name".into(),
                op: CmpOp::Eq,
                value: PolicyValue::SessionRef(vec!["__jazz_outer_row".into(), "name".into()]),
            }),
        }),
    };
    let inherits_from =
        |op: Operation, table_col: &str, id_col: &str, target: &str| PolicyExpr::InheritsFrom {
            operation: op,
            table_column: table_col.into(),
            id_column: id_col.into(),
            tables: vec![target.into()],
            branch_column: None,
        };

    // 1. System-only node in `delete.using` beats removed authMode & nested outer row in `select.using`.
    let app_schema = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("projects")
                .column("name", ColumnType::Text)
                .policies(
                    TablePolicies::new()
                        .with_select(PolicyExpr::And(vec![removed_auth(), nested_outer_row()]))
                        .with_delete(PolicyExpr::InsertedByThisTransaction),
                ),
        )
        .build();
    let err = check_deployable_policies(&app_schema).unwrap_err();
    assert_eq!(
        err.to_string(),
        "$.projects.policies.delete.using: `InsertedByThisTransaction` is for Jazz's system \
         tables only; an app table's policy reaches other rows through references (`allowedTo`) \
         and `exists`"
    );

    // Build a system-table fixture where system-only nodes are permitted so ranks 1 and 2 are reachable.
    let sys_fixture =
        |spaces_insert: PolicyExpr, members_policies: TablePolicies| -> PublicSchema {
            let mut schema = with_e2ee_fragment(
                &SchemaBuilder::new()
                    .table(
                        TableSchemaBuilder::new("projects")
                            .column("name", ColumnType::Text)
                            .policies(TablePolicies::new().with_select(PolicyExpr::True)),
                    )
                    .build(),
            );
            schema.get_mut(&TableName::new(SPACES)).unwrap().policies = TablePolicies::new()
                .with_select(PolicyExpr::True)
                .with_insert(spaces_insert);
            let members = schema.get_mut(&TableName::new(MEMBERS)).unwrap();
            members.columns.columns.push(ColumnDescriptor::new(
                "badIds",
                ColumnType::Array {
                    element: Box::new(ColumnType::Uuid),
                },
            ));
            members.policies = members_policies;
            schema
        };

    let nested_if = || inherits_from(Operation::Insert, "scopeId", "identifier", SPACES);
    let non_scalar_if = || inherits_from(Operation::Select, "scopeId", "badIds", "projects");

    // 2. Read-side InheritsFrom (rank 1) beats removed authMode in select.using (rank 2,0,0).
    let read_if_vs_auth = sys_fixture(
        PolicyExpr::True,
        TablePolicies::new().with_select(PolicyExpr::And(vec![
            removed_auth(),
            inherits_from(Operation::Select, "scopeId", "identifier", "projects"),
        ])),
    );
    let err = check_deployable_policies(&read_if_vs_auth).unwrap_err();
    assert!(
        err.message()
            .contains("`InheritsFrom` is not supported in a read policy"),
        "{err}"
    );

    // 3. Within one slot, even when lower-precedence violations appear FIRST in the AST:
    //    non_scalar (4) < misplaced_inserted (3) < nested_inherits_from (2) < nested_outer_row (1) < removed_auth (0).
    let with_all_five = sys_fixture(
        inherits_from(Operation::Select, "scopeId", "identifier", "projects"),
        TablePolicies::new().with_delete(PolicyExpr::And(vec![
            non_scalar_if(),
            PolicyExpr::InsertedByThisTransaction,
            nested_if(),
            nested_outer_row(),
            removed_auth(),
        ])),
    );
    let err = check_deployable_policies(&with_all_five).unwrap_err();
    assert!(err.message().contains("local-first"), "{err}");

    let without_auth = sys_fixture(
        inherits_from(Operation::Select, "scopeId", "identifier", "projects"),
        TablePolicies::new().with_delete(PolicyExpr::And(vec![
            non_scalar_if(),
            PolicyExpr::InsertedByThisTransaction,
            nested_if(),
            nested_outer_row(),
        ])),
    );
    let err = check_deployable_policies(&without_auth).unwrap_err();
    assert!(err.message().contains("__jazz_outer_row"), "{err}");

    let without_outer_row = sys_fixture(
        inherits_from(Operation::Select, "scopeId", "identifier", "projects"),
        TablePolicies::new().with_delete(PolicyExpr::And(vec![
            non_scalar_if(),
            PolicyExpr::InsertedByThisTransaction,
            nested_if(),
        ])),
    );
    let err = check_deployable_policies(&without_outer_row).unwrap_err();
    assert!(
        err.message()
            .contains("policy has an `InheritsFrom` of its own"),
        "{err}"
    );

    let without_nested_if = sys_fixture(
        PolicyExpr::True,
        TablePolicies::new().with_delete(PolicyExpr::And(vec![
            non_scalar_if(),
            PolicyExpr::InsertedByThisTransaction,
        ])),
    );
    let err = check_deployable_policies(&without_nested_if).unwrap_err();
    assert!(err.message().contains("InsertedByThisTransaction"), "{err}");

    let only_non_scalar = sys_fixture(
        PolicyExpr::True,
        TablePolicies::new().with_delete(non_scalar_if()),
    );
    let err = check_deployable_policies(&only_non_scalar).unwrap_err();
    assert!(
        err.message()
            .contains("must be a scalar column, but `badIds` is not"),
        "{err}"
    );
}
