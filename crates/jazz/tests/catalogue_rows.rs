//! The store's catalogue as rows (`_jazz_schemas`, `_jazz_lenses`,
//! `_jazz_permissions`): what a deploy publishes reads back as it was
//! written, a reopened store admits every version again from its own rows,
//! and a change that fails leaves nothing behind. A deploy never makes a
//! schema current: the store installs it when it opens under it.

use crate::common;
use jazz_types::legacy_test_future::ResultFutureExt;

use std::collections::BTreeMap;

use jazz::catalogue::{CatalogueChange, CatalogueLens, CataloguePut, Permissions};
use jazz::db::{Db, DbConfig, DbIdentity, FileOptions, block_on};
use jazz::ids::{AuthorSubject, NodeUuid};
use jazz::schema::JazzSchema;
use jazz::tools::public_schema::{
    ColumnDescriptor, LegacyEnumCase, PolicyExpr, RelationCmpOp, RelationColumnRef, RelationExpr,
    RelationPredicate, RelationValueRef, RowDescriptor, Schema, SchemaHash, TableName,
    TablePolicies, TableSchema,
};
use jazz::tools::schema_lens::runtime::compile_lens;
use jazz::tools::schema_lens::{Lens, LensOp, LensTransform};
use jazz::tools::{
    CmpOp, ColumnMergeStrategy, ColumnType, Operation, PolicyValue, SchemaBuilder,
    TableSchemaBuilder, Value,
};

use common::{allow_all_policies, compile_schema};

/// `notes(column: text)`, without policies.
fn notes(column: &str) -> Schema {
    SchemaBuilder::new()
        .table(TableSchemaBuilder::new("notes").column(column, ColumnType::Text))
        .build()
}

/// `schema` with `policies` on every table.
fn with_policies(schema: &Schema, policies: TablePolicies) -> JazzSchema {
    let mut schema = schema.clone();
    for table in schema.values_mut() {
        table.policies = policies.clone();
    }
    compile_schema(&schema)
}

/// Reads notes whose body names the session's subject: a relation policy
/// with a literal and a session reference, which must survive as text.
fn subject_policies() -> TablePolicies {
    TablePolicies::new()
        .with_select(PolicyExpr::ExistsRel {
            rel: RelationExpr::Filter {
                input: Box::new(RelationExpr::TableScan {
                    table: "notes".into(),
                    alias: None,
                }),
                predicate: RelationPredicate::Or(vec![
                    RelationPredicate::Cmp {
                        left: RelationColumnRef {
                            scope: None,
                            column: "body".to_owned(),
                        },
                        op: RelationCmpOp::Eq,
                        right: RelationValueRef::SessionRef(vec![
                            "claims".to_owned(),
                            "sub".to_owned(),
                        ]),
                    },
                    RelationPredicate::Cmp {
                        left: RelationColumnRef {
                            scope: None,
                            column: "body".to_owned(),
                        },
                        op: RelationCmpOp::Eq,
                        right: RelationValueRef::Literal(
                            serde_json::json!({"type": "Text", "value": "public"}),
                        ),
                    },
                ]),
            },
        })
        .with_insert(PolicyExpr::True)
}

fn rename(from: &Schema, to: &Schema) -> Lens {
    Lens::new(
        SchemaHash::compute(from),
        SchemaHash::compute(to),
        LensTransform::with_ops(vec![LensOp::RenameColumn {
            table: "notes".into(),
            old_name: "text".into(),
            new_name: "body".into(),
        }]),
    )
}

fn open_at(schema: JazzSchema, path: &std::path::Path) -> Db {
    let db = block_on(Db::open_at(
        DbConfig::new(
            schema,
            DbIdentity {
                node: NodeUuid::from_bytes([0x5e; 16]),
                author: AuthorSubject::SYSTEM,
            },
        ),
        path,
        FileOptions::default(),
    ))
    .unwrap();
    jazz::db::block_on(db.set_authority()).unwrap();
    db
}

/// Publish `v2` with its lens from `v1`, and record permissions revision
/// `revision` selecting it with `policies`.
fn deploy(v1: &Schema, v2: &Schema, policies: TablePolicies, revision: u64) -> CatalogueChange {
    let lens = rename(v1, v2);
    let migration = compile_lens(&lens, v1, v2).unwrap();
    let current = with_policies(v2, policies);
    let permissions: Permissions = current
        .public_schema()
        .iter()
        .map(|(name, table)| (*name, table.policies.clone()))
        .collect();
    CatalogueChange {
        put: CataloguePut {
            schemas: vec![(v1.clone(), 1), (v2.clone(), 2)],
            lenses: vec![CatalogueLens {
                source: lens.source_hash,
                target: lens.target_hash,
                published_at: 2,
                forward: lens.forward.clone(),
            }],
            permissions: vec![(revision, SchemaHash::compute(v2), permissions, 3)],
            ..Default::default()
        },
        admit: vec![(compile_schema(v2), vec![migration])],
    }
}

#[test]
fn a_deploy_reads_back_as_it_was_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let (v1, v2) = (notes("text"), notes("body"));
    let db = open_at(compile_schema(&v1), &path);
    block_on(db.apply_catalogue(deploy(&v1, &v2, subject_policies(), 1))).unwrap();

    let rows = db.catalogue().unwrap();
    let v1_row = rows.schema(&SchemaHash::compute(&v1)).unwrap();
    let v2_row = rows.schema(&SchemaHash::compute(&v2)).unwrap();
    assert_eq!(v1_row.schema, v1);
    assert_eq!(v2_row.schema, v2);
    assert_eq!(v1_row.version, Some(compile_schema(&v1).version_id()));
    assert_eq!(v2_row.version, Some(compile_schema(&v2).version_id()));
    assert!(v1_row.admitted < v2_row.admitted);
    assert_eq!(rows.genesis().unwrap().hash, SchemaHash::compute(&v1));
    assert_eq!(
        (v1_row.published_at, v2_row.published_at),
        (Some(1), Some(2))
    );
    let lens = rename(&v1, &v2);
    assert_eq!(rows.lenses.len(), 1);
    assert_eq!(rows.lenses[0].forward, lens.forward);
    let head = rows.head().unwrap();
    assert_eq!(head.revision, 1);
    assert_eq!(head.schema, SchemaHash::compute(&v2));
    assert_eq!(
        head.permissions,
        BTreeMap::from([(TableName::new("notes"), subject_policies())])
    );
    // Recorded, not activated: the running store keeps its schema.
    assert_eq!(head.activated_seq, None);
    assert_eq!(
        db.current_schema().version_id(),
        compile_schema(&v1).version_id()
    );
    drop(db);

    // Opened under v2 with its policies, the store installs it.
    let db = open_at(with_policies(&v2, subject_policies()), &path);
    assert_eq!(
        db.current_schema().public_schema()[&TableName::new("notes")].policies,
        subject_policies()
    );
    assert_eq!(db.catalogue().unwrap().permissions.len(), 1);
}

#[test]
fn a_reopened_store_admits_its_versions_from_its_own_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let (v1, v2) = (notes("text"), notes("body"));
    {
        let db = open_at(compile_schema(&v1), &path);
        block_on(db.apply_catalogue(deploy(&v1, &v2, allow_all_policies(), 1))).unwrap();
    }
    // Opened under its current schema: v1 is admitted again from its row,
    // so a lens from it still applies, and no revision is added.
    let db = open_at(with_policies(&v2, allow_all_policies()), &path);
    let v3 = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("notes")
                .column("body", ColumnType::Text)
                .nullable_column("tag", ColumnType::Text),
        )
        .build();
    let from_v1 = Lens::new(
        SchemaHash::compute(&v1),
        SchemaHash::compute(&v3),
        LensTransform::with_ops(vec![
            LensOp::RenameColumn {
                table: "notes".into(),
                old_name: "text".into(),
                new_name: "body".into(),
            },
            LensOp::AddColumn {
                table: "notes".into(),
                column: "tag".into(),
                column_type: ColumnType::Text,
                default: Value::Null,
            },
        ]),
    );
    block_on(db.apply_catalogue(CatalogueChange {
        admit: vec![(
            compile_schema(&v3),
            vec![compile_lens(&from_v1, &v1, &v3).unwrap()],
        )],
        ..CatalogueChange::default()
    }))
    .unwrap();
    let rows = db.catalogue().unwrap();
    assert_eq!(
        rows.schemas
            .iter()
            .filter(|schema| schema.version.is_some())
            .count(),
        3
    );
    assert_eq!(rows.permissions.len(), 1);
    assert_eq!(rows.genesis().unwrap().hash, SchemaHash::compute(&v1));
}

#[test]
fn a_failed_change_leaves_the_catalogue_and_schema_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let (v1, v2) = (notes("text"), notes("body"));
    let db = open_at(compile_schema(&v1), &path);
    let before = db.catalogue().unwrap();
    // A required column added without a default cannot be admitted: the
    // rows published before the admission roll back with it.
    let required = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("notes")
                .column("body", ColumnType::Text)
                .column("count", ColumnType::BigInt),
        )
        .build();
    let mut change = deploy(&v1, &v2, allow_all_policies(), 1);
    change.admit.push((compile_schema(&required), Vec::new()));
    assert!(block_on(db.apply_catalogue(change)).is_err());
    assert_eq!(db.catalogue().unwrap(), before);
    assert_eq!(
        db.current_schema().version_id(),
        compile_schema(&v1).version_id()
    );
    drop(db);

    let db = open_at(compile_schema(&v1), &path);
    assert_eq!(db.catalogue().unwrap(), before);
    block_on(db.apply_catalogue(deploy(&v1, &v2, allow_all_policies(), 1))).unwrap();
    assert_eq!(db.catalogue().unwrap().head().unwrap().revision, 1);
}

/// Publish `put` alone (no admission) and read the catalogue back.
fn put_and_reopen(put: CataloguePut) -> jazz::catalogue::CatalogueRows {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    {
        let db = open_at(compile_schema(&notes("text")), &path);
        block_on(db.apply_catalogue(CatalogueChange {
            put,
            ..CatalogueChange::default()
        }))
        .unwrap();
    }
    open_at(compile_schema(&notes("text")), &path)
        .catalogue()
        .unwrap()
}

fn column(name: &str, column_type: ColumnType) -> ColumnDescriptor {
    ColumnDescriptor::new(name, column_type)
}

/// Every shape a definition can take reads back equal after a reopen:
/// column types, defaults, references, merge strategies, indexes, branch
/// keys and column order in schemas; every lens op, drafts included; and
/// nested, relation and session policies.
#[test]
fn every_definition_shape_reads_back_equal_after_a_reopen() {
    let wide = TableSchema {
        columns: RowDescriptor::new(vec![
            // Declared out of name order: column order is kept.
            column("zeta", ColumnType::Text),
            column("count", ColumnType::BigInt).merge_strategy(ColumnMergeStrategy::Counter),
            column("body", ColumnType::Text).merge_strategy(ColumnMergeStrategy::Markdown),
            column(
                "tags",
                ColumnType::Array {
                    element: Box::new(ColumnType::Text),
                },
            )
            .merge_strategy(ColumnMergeStrategy::GSet),
            column(
                "mood",
                ColumnType::Enum {
                    variants: vec!["glad".into(), "sad".into()],
                },
            )
            .default(Value::Text("glad".into())),
            column(
                "doc",
                ColumnType::Json {
                    schema: Some(serde_json::json!({"type": "object", "required": ["a"]})),
                },
            )
            .nullable(),
            // An enum with payload fields, as a store of 2.0.0-alpha.64 or
            // earlier may still hold in its history.
            column(
                "state",
                ColumnType::LegacyEnumPayload {
                    cases: vec![
                        LegacyEnumCase {
                            name: "open".into(),
                            fields: vec![column("note", ColumnType::Text).nullable()],
                        },
                        LegacyEnumCase {
                            name: "closed".into(),
                            fields: vec![],
                        },
                    ],
                },
            )
            .nullable(),
            column("blob", ColumnType::Bytea).default(Value::Bytea(vec![0, 1, 0xff])),
            column("score", ColumnType::Double).default(Value::Double(-0.0)),
            column("ratio", ColumnType::Double).default(Value::Double(1e-300)),
            column("at", ColumnType::Timestamp).default(Value::Timestamp(u64::MAX)),
            column("owner", ColumnType::Uuid)
                .references("people")
                .nullable(),
            column("branch", ColumnType::Text),
        ]),
        indexed_columns: Some(vec!["zeta".into(), "owner".into()]),
        composite_indexes: vec![vec!["owner".into(), "at".into()]],
        policies: TablePolicies::default(),
        branch_by: vec!["branch".into()],
        history: Default::default(),
    };
    let people = TableSchemaBuilder::new("people").column("name", ColumnType::Text);
    let mut schema = SchemaBuilder::new().table(people).build();
    schema.insert(TableName::new("wide"), wide);

    let mut nested = PolicyExpr::True;
    for depth in 0..20 {
        nested = if depth % 2 == 0 {
            PolicyExpr::And(vec![
                nested,
                PolicyExpr::IsNotNull {
                    column: "zeta".into(),
                },
            ])
        } else {
            PolicyExpr::Or(vec![PolicyExpr::Not(Box::new(nested)), PolicyExpr::False])
        };
    }
    let policies = TablePolicies::new()
        .with_select(PolicyExpr::Or(vec![
            nested,
            PolicyExpr::SessionCmp {
                path: vec!["claims".into(), "weight".into()],
                op: CmpOp::Ge,
                value: Value::Double(0.5),
            },
            PolicyExpr::InList {
                column: "mood".into(),
                values: vec![PolicyValue::Literal(Value::Text("glad".into()))],
            },
            PolicyExpr::Inherits {
                operation: Operation::Select,
                via_column: "owner".into(),
                max_depth: Some(3),
            },
        ]))
        .with_insert(subject_policies().select.using.unwrap());
    let permissions = BTreeMap::from([
        (TableName::new("wide"), policies),
        (TableName::new("notes"), subject_policies()),
    ]);

    let ops = vec![
        LensOp::RenameTable {
            old_name: "a".into(),
            new_name: "b".into(),
        },
        LensOp::AddColumn {
            table: "b".into(),
            column: "n".into(),
            column_type: ColumnType::Double,
            default: Value::Double(2.5),
        },
        LensOp::RemoveColumn {
            table: "b".into(),
            column: "old".into(),
            column_type: ColumnType::Bytea,
            default: Value::Bytea(vec![7]),
        },
        LensOp::RenameColumn {
            table: "b".into(),
            old_name: "x".into(),
            new_name: "y".into(),
        },
        LensOp::AddTable {
            table: "c".into(),
            schema: schema[&TableName::new("people")].clone(),
        },
        LensOp::RemoveTable {
            table: "d".into(),
            schema: schema[&TableName::new("wide")].clone(),
        },
    ];
    let mut forward = LensTransform::with_ops(ops);
    forward.draft_ops = vec![1, 4];
    let (source, target) = (
        SchemaHash::compute(&notes("text")),
        SchemaHash::compute(&schema),
    );

    let rows = put_and_reopen(CataloguePut {
        schemas: vec![(schema.clone(), 7)],
        lenses: vec![CatalogueLens {
            source,
            target,
            published_at: 8,
            forward: forward.clone(),
        }],
        permissions: vec![(4, target, permissions.clone(), 9)],
        bundles: vec![(target, permissions.clone(), 10)],
    });
    assert_eq!(rows.schema(&target).unwrap().schema, schema);
    assert_eq!(rows.lenses[0].forward, forward);
    assert_eq!(rows.head().unwrap().permissions, permissions);
    // A bundle is kept whole, by its content id.
    assert_eq!(rows.bundles.len(), 1);
    assert_eq!(
        rows.bundles[0].id,
        jazz::catalogue::bundle_id(&target, &permissions).unwrap()
    );
    assert_eq!(rows.bundles[0].permissions, permissions);
    assert_eq!(rows.bundles[0].published_at, 10);
}

/// Bundles keep their publication order: one published in the same
/// millisecond as an earlier one, or behind a clock that stepped back, still
/// sorts after it, and publishing a bundle again keeps its first stamp.
#[test]
fn bundles_are_stamped_in_publication_order() {
    let dir = tempfile::tempdir().unwrap();
    let schema = notes("text");
    let hash = SchemaHash::compute(&schema);
    let policies = |read: PolicyExpr| -> jazz::catalogue::Permissions {
        [(
            TableName::new("notes"),
            TablePolicies::new().with_select(read),
        )]
        .into_iter()
        .collect()
    };
    let (open, closed) = (policies(PolicyExpr::True), policies(PolicyExpr::False));
    let db = block_on(Db::open_at(
        DbConfig::new(
            compile_schema(&schema),
            DbIdentity {
                node: NodeUuid::from_bytes([0x5e; 16]),
                author: AuthorSubject::SYSTEM,
            },
        ),
        &dir.path().join("store.sqlite"),
        FileOptions::default(),
    ))
    .unwrap();
    let publish = |permissions: &jazz::catalogue::Permissions, at: u64| {
        block_on(db.apply_catalogue(CatalogueChange {
            put: CataloguePut {
                bundles: vec![(hash, permissions.clone(), at)],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    };
    publish(&open, 100);
    publish(&closed, 100);
    publish(&open, 50);
    let mut bundles = db.catalogue().unwrap().bundles;
    bundles.sort_by_key(|bundle| bundle.published_at);
    let order = bundles
        .iter()
        .map(|bundle| (bundle.permissions.clone(), bundle.published_at))
        .collect::<Vec<_>>();
    assert_eq!(order, vec![(open, 100), (closed, 101)]);
}

/// JSON has no NaN or infinity: a definition holding one is refused when
/// it is written, with why, instead of making the store unopenable.
#[test]
fn a_non_finite_double_is_refused_when_written() {
    let infinite = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("notes")
                .column("text", ColumnType::Text)
                .column_with_default("score", ColumnType::Double, Value::Double(f64::INFINITY)),
        )
        .build();
    let dir = tempfile::tempdir().unwrap();
    let error = match block_on(Db::open_at(
        DbConfig::new(
            compile_schema(&infinite),
            DbIdentity {
                node: NodeUuid::from_bytes([0x5e; 16]),
                author: AuthorSubject::SYSTEM,
            },
        ),
        &dir.path().join("store.sqlite"),
        FileOptions::default(),
    )) {
        Ok(_) => panic!("a schema with an infinite default opened"),
        Err(error) => error,
    };
    assert_eq!(error.code, jazz::db::ErrorCode::Schema);
    assert!(error.to_string().contains("non-finite"), "{error}");

    let db = open_at(
        compile_schema(&notes("text")),
        &dir.path().join("other.sqlite"),
    );
    let before = db.catalogue().unwrap();
    for default in [f64::NAN, f64::NEG_INFINITY] {
        let lens = CatalogueLens {
            source: SchemaHash::compute(&notes("text")),
            target: SchemaHash::compute(&notes("body")),
            published_at: 1,
            forward: LensTransform::with_ops(vec![LensOp::AddColumn {
                table: "notes".into(),
                column: "score".into(),
                column_type: ColumnType::Double,
                default: Value::Double(default),
            }]),
        };
        let error = block_on(db.apply_catalogue(CatalogueChange {
            put: CataloguePut {
                lenses: vec![lens],
                ..CataloguePut::default()
            },
            ..CatalogueChange::default()
        }))
        .unwrap_err();
        assert_eq!(error.code, jazz::db::ErrorCode::Schema);
    }
    assert_eq!(db.catalogue().unwrap(), before);
}

/// Reference oracle matching the pre-optimization `canonical_json` pipeline:
/// `serde_json::to_value` -> recursive key sort -> `serde_json::to_string`.
fn reference_canonical_json<T: serde::Serialize>(value: &T) -> String {
    fn sorted(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let entries: BTreeMap<String, serde_json::Value> =
                    map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
                serde_json::Value::Object(entries.into_iter().collect())
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(sorted).collect())
            }
            other => other,
        }
    }
    let json = sorted(serde_json::to_value(value).unwrap());
    serde_json::to_string(&json).unwrap()
}

/// The single-pass `canonical_json` serializer defines the durable,
/// content-addressed encoding of `_jazz_schemas`, `_jazz_lenses`,
/// `_jazz_permissions`, and `_jazz_bundles`. It must match the reference
/// `to_value -> sort -> to_string` output byte for byte across schemas,
/// permissions, lenses, negative zero, `f32` widening, `#[serde(flatten)]`,
/// enum variants, and nested maps, while refusing every non-finite float.
///
/// Calls `jazz::catalogue::canonical_json` directly (lower-level differential
/// test) because byte-for-byte encoding parity across arbitrary serde shapes
/// cannot be exhaustively observed through SQLite store opens alone.
#[test]
fn canonical_json_matches_reference_value_sorting_byte_for_byte() {
    use jazz::catalogue::canonical_json;
    use jazz::tools::public_schema::HistoryRetention;
    use std::collections::HashMap;

    // 1. Complex PublicSchema with unsorted JSON schema keys, defaults, negative zero,
    //    escaped text, bytea, composite indexes, branch columns, and history.
    let mut complex_schema = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("workspaces")
                .column("name", ColumnType::Text)
                .column_with_default(
                    "escaped",
                    ColumnType::Text,
                    Value::Text("a\"b\\c\n\t\u{0001}🦀".into()),
                )
                .column_with_default("neg_zero", ColumnType::Double, Value::Double(-0.0))
                .column_with_default("pos_zero", ColumnType::Double, Value::Double(0.0))
                .column_with_default("ratio", ColumnType::Double, Value::Double(1.25))
                .column_with_default("min_big", ColumnType::BigInt, Value::BigInt(i64::MIN))
                .column_with_default("raw", ColumnType::Bytea, Value::Bytea(vec![0, 127, 255]))
                .column(
                    "meta",
                    ColumnType::Json {
                        schema: Some(serde_json::json!({
                            "type": "object",
                            "required": ["z", "a"],
                            "properties": {
                                "z": { "type": "string", "minLength": 1 },
                                "a": { "type": "number", "minimum": 0 }
                            }
                        })),
                    },
                )
                .composite_index(["name", "ratio"]),
        )
        .table(
            TableSchemaBuilder::new("items")
                .fk_column("workspace_id", "workspaces")
                .column("owner_id", ColumnType::Uuid)
                .column(
                    "tags",
                    ColumnType::Array {
                        element: Box::new(ColumnType::Text),
                    },
                )
                .column(
                    "nested",
                    ColumnType::Row {
                        columns: Box::new(RowDescriptor::new(vec![
                            ColumnDescriptor::new("z_col", ColumnType::Integer),
                            ColumnDescriptor::new("a_col", ColumnType::Boolean),
                        ])),
                    },
                )
                .column(
                    "status",
                    ColumnType::Enum {
                        variants: vec!["open".into(), "closed".into()],
                    },
                ),
        )
        .build();
    let workspaces = complex_schema
        .get_mut(&TableName::from("workspaces"))
        .unwrap();
    workspaces.history = HistoryRetention::Latest;
    workspaces.columns.columns.push(
        ColumnDescriptor::new("notes", ColumnType::Text)
            .merge_strategy(ColumnMergeStrategy::Markdown),
    );

    assert_eq!(
        canonical_json(&complex_schema).unwrap(),
        reference_canonical_json(&complex_schema)
    );

    // 2. Complex Permissions with all PolicyExpr variants.
    let permissions: Permissions = BTreeMap::from([
        (
            TableName::from("workspaces"),
            subject_policies()
                .with_update(
                    Some(PolicyExpr::And(vec![
                        PolicyExpr::SessionCmp {
                            path: vec!["claims".into(), "role".into()],
                            op: CmpOp::Eq,
                            value: Value::Text("admin".into()),
                        },
                        PolicyExpr::SessionInList {
                            path: vec!["claims".into(), "tier".into()],
                            values: vec![
                                Value::Text("pro".into()),
                                Value::Text("enterprise".into()),
                            ],
                        },
                        PolicyExpr::Not(Box::new(PolicyExpr::IsNull {
                            column: "name".into(),
                        })),
                    ])),
                    PolicyExpr::True,
                )
                .with_delete(PolicyExpr::False),
        ),
        (
            TableName::from("items"),
            TablePolicies::new()
                .with_select(PolicyExpr::Or(vec![
                    PolicyExpr::Cmp {
                        column: "owner_id".into(),
                        op: CmpOp::Eq,
                        value: PolicyValue::SessionRef(vec!["user".into()]),
                    },
                    PolicyExpr::Inherits {
                        operation: Operation::Select,
                        via_column: "workspace_id".into(),
                        max_depth: None,
                    },
                    PolicyExpr::Exists {
                        table: "workspaces".into(),
                        condition: Box::new(PolicyExpr::Cmp {
                            column: "id".into(),
                            op: CmpOp::Eq,
                            value: PolicyValue::TableIdentity {
                                table: "workspaces".into(),
                            },
                        }),
                    },
                ]))
                .with_insert(PolicyExpr::InsertedByThisTransaction)
                .with_delete(PolicyExpr::InheritsFrom {
                    operation: Operation::Delete,
                    table_column: "workspace_id".into(),
                    id_column: "owner_id".into(),
                    tables: vec!["workspaces".into()],
                    branch_column: None,
                }),
        ),
    ]);
    assert_eq!(
        canonical_json(&permissions).unwrap(),
        reference_canonical_json(&permissions)
    );

    // 3. LensTransform with multiple ops.
    let lens_transform = LensTransform::with_ops(vec![
        LensOp::RenameColumn {
            table: "workspaces".into(),
            old_name: "name".into(),
            new_name: "title".into(),
        },
        LensOp::AddColumn {
            table: "items".into(),
            column: "weight".into(),
            column_type: ColumnType::Double,
            default: Value::Double(-0.0),
        },
    ]);
    assert_eq!(
        canonical_json(&lens_transform).unwrap(),
        reference_canonical_json(&lens_transform)
    );

    // 4. Custom serde shapes: #[serde(flatten)], f32 widening, enum variants,
    //    nested maps with unsorted keys, integer/char keys.
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    enum VariantSample {
        Unit,
        Newtype(f32),
        Tuple(i32, bool),
        Struct { z: String, a: f32 },
    }

    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct FlattenedInner {
        z_flat: i64,
        a_flat: f32,
    }

    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct CustomSample {
        #[serde(flatten)]
        flat: FlattenedInner,
        b_field: Vec<VariantSample>,
        int_map: HashMap<i32, String>,
        char_map: BTreeMap<char, f32>,
        nested: HashMap<String, HashMap<String, i32>>,
    }

    let sample = CustomSample {
        flat: FlattenedInner {
            z_flat: -42,
            a_flat: 0.1_f32,
        },
        b_field: vec![
            VariantSample::Unit,
            VariantSample::Newtype(-0.0_f32),
            VariantSample::Tuple(7, true),
            VariantSample::Struct {
                z: "last".into(),
                a: 0.3_f32,
            },
        ],
        int_map: HashMap::from([(10, "ten".into()), (2, "two".into()), (-1, "neg".into())]),
        char_map: BTreeMap::from([('z', 1.5_f32), ('a', -2.25_f32)]),
        nested: HashMap::from([
            (
                "outer_z".into(),
                HashMap::from([("k2".into(), 2), ("k1".into(), 1)]),
            ),
            (
                "outer_a".into(),
                HashMap::from([("m".into(), 3), ("a".into(), 4)]),
            ),
        ]),
    };
    assert_eq!(
        canonical_json(&sample).unwrap(),
        reference_canonical_json(&sample)
    );

    // 5. Non-finite f64 and f32 values are refused with ErrorCode::Schema.
    for bad_f64 in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = canonical_json(&Value::Double(bad_f64)).unwrap_err();
        assert_eq!(err.code, jazz::db::ErrorCode::Schema);
        assert!(err.to_string().contains("non-finite"), "{err}");
    }
    for bad_f32 in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let err = canonical_json(&VariantSample::Newtype(bad_f32)).unwrap_err();
        assert_eq!(err.code, jazz::db::ErrorCode::Schema);
        assert!(err.to_string().contains("non-finite"), "{err}");
    }
}
