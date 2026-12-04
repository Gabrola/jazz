//! Authority-side identity-scoped serializable validation, RAII scoped claims,
//! and view-scoped permission advice.

use crate::common;

#[path = "common/duplex_transport.rs"]
mod duplex_transport;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use jazz::db::{
    Db, DbConfig, DbIdentity, ErrorCode, InsertOptions, ReadOpts, WriteIdentity, block_on,
};
use jazz::ids::{AuthorSubject, NodeUuid, RowUuid};
use jazz::protocol::{PermissionAdvice, PermissionAdviceAction};
use jazz::query::Query;
use jazz::records::Value;
use jazz::schema::JazzSchema;
use jazz::tools::public_schema::{
    CmpOp, ColumnType, PolicyExpr, PolicyValue, TablePolicies, Value as PublicValue,
};
use jazz::tools::{OpenTransactionId, SchemaBuilder, TableSchemaBuilder};

use common::compile_schema;

fn provider_claim(name: &str) -> String {
    format!("\0claims:{name}")
}

fn claim_map(key: &str, value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([(provider_claim(key), Value::String(value.to_owned()))])
}

fn subject(author: AuthorSubject) -> Value {
    Value::String(author.principal_parts().1)
}

fn owned_by_session() -> PolicyExpr {
    PolicyExpr::Cmp {
        column: "owner".to_owned(),
        op: CmpOp::Eq,
        value: PolicyValue::SessionRef(vec!["identity".to_owned(), "subject".to_owned()]),
    }
}

fn claim_eq(claim: &str, expected: &str) -> PolicyExpr {
    PolicyExpr::SessionCmp {
        path: vec!["claims".to_owned(), claim.to_owned()],
        op: CmpOp::Eq,
        value: PublicValue::Text(expected.to_owned()),
    }
}

fn open_authority(schema: JazzSchema, node: u8) -> Db {
    let db = block_on(Db::open(DbConfig::new(
        schema,
        DbIdentity {
            node: NodeUuid::from_bytes([node; 16]),
            author: AuthorSubject::SYSTEM,
        },
    )))
    .unwrap();
    block_on(db.set_authority()).unwrap();
    db
}

/// Authority-side serializable read validation re-evaluates each recorded read
/// under the same `AuthorSubject` that produced it:
///
/// ```text
/// Case A (invisible concurrent write must not cause a false conflict):
///   alice ─ begin_serializable ─ read(notes, as=alice) ──► sees [alice_note]
///   bob   ─────────────────────── insert(bob_note)     ──► invisible to alice
///   alice ─ stage(alice_note_2) ─ commit               ──► OK
///
/// Case B (concurrent access grant changes alice's visible set -> conflict):
///   alice ─ begin_serializable ─ read(notes, as=alice) ──► sees [alice_note]
///   admin ─────────────────────── insert(grants: alice->bob_note)
///   alice ─ stage(alice_note_3) ─ commit               ──► TransactionConflict
/// ```
#[test]
fn authority_serializable_read_validation_respects_identity() {
    let alice = AuthorSubject::for_test_uuid(uuid::uuid!("a1000000-0000-0000-0000-000000000001"));
    let bob = AuthorSubject::for_test_uuid(uuid::uuid!("b2000000-0000-0000-0000-000000000002"));

    let granted = PolicyExpr::Exists {
        table: "grants".to_owned(),
        condition: Box::new(PolicyExpr::And(vec![
            PolicyExpr::Cmp {
                column: "note_id".to_owned(),
                op: CmpOp::Eq,
                value: PolicyValue::SessionRef(vec![
                    "__jazz_outer_row".to_owned(),
                    "id".to_owned(),
                ]),
            },
            PolicyExpr::Cmp {
                column: "reader".to_owned(),
                op: CmpOp::Eq,
                value: PolicyValue::SessionRef(vec!["identity".to_owned(), "subject".to_owned()]),
            },
        ])),
    };

    let schema = compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("notes")
                    .column("owner", ColumnType::Text)
                    .column("title", ColumnType::Text)
                    .policies(
                        TablePolicies::new()
                            .with_select(PolicyExpr::Or(vec![owned_by_session(), granted]))
                            .with_insert(owned_by_session()),
                    ),
            )
            .table(
                TableSchemaBuilder::new("grants")
                    .fk_column("note_id", "notes")
                    .column("reader", ColumnType::Text)
                    .policies(TablePolicies::new().with_select(PolicyExpr::True)),
            )
            .build(),
    );

    let db = open_authority(schema, 1);

    let alice_note_id = RowUuid::from_bytes([1; 16]);
    let bob_note_id = RowUuid::from_bytes([2; 16]);
    block_on(db.insert(
        "notes",
        BTreeMap::from([
            ("owner".to_owned(), subject(alice)),
            ("title".to_owned(), Value::String("alice-1".to_owned())),
        ]),
        InsertOptions {
            row_id: Some(alice_note_id),
            ..Default::default()
        },
    ))
    .unwrap();

    let all_notes = db.prepare_query(&Query::from("notes")).unwrap();

    // Case A: Bob concurrently writes an invisible note while Alice's
    // serializable transaction is open. Alice's commit must still succeed.
    let tx_a = OpenTransactionId::new();
    block_on(db.begin_serializable(tx_a)).unwrap();
    let seen = block_on(
        db.tx_ref(tx_a)
            .all_prepared_as(&all_notes, false, Some(alice)),
    )
    .unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].row_uuid(), alice_note_id);

    block_on(db.insert(
        "notes",
        BTreeMap::from([
            ("owner".to_owned(), subject(bob)),
            ("title".to_owned(), Value::String("bob-1".to_owned())),
        ]),
        InsertOptions {
            row_id: Some(bob_note_id),
            ..Default::default()
        },
    ))
    .unwrap();

    block_on(db.tx_ref(tx_a).insert(
        "notes",
        BTreeMap::from([
            ("owner".to_owned(), subject(alice)),
            ("title".to_owned(), Value::String("alice-2".to_owned())),
        ]),
        InsertOptions {
            identity: WriteIdentity::Session(alice),
            ..Default::default()
        },
    ))
    .unwrap();
    block_on(db.commit_serializable_handle(tx_a)).unwrap();

    // Case B: A grant row makes Bob's existing note visible to Alice while
    // Alice's serializable transaction is open. No row in `notes` changed,
    // yet Alice's visible set grew -> commit must report TransactionConflict.
    let tx_b = OpenTransactionId::new();
    block_on(db.begin_serializable(tx_b)).unwrap();
    let seen = block_on(
        db.tx_ref(tx_b)
            .all_prepared_as(&all_notes, false, Some(alice)),
    )
    .unwrap();
    assert_eq!(seen.len(), 2);

    block_on(db.insert(
        "grants",
        BTreeMap::from([
            ("note_id".to_owned(), Value::Uuid(bob_note_id.0)),
            ("reader".to_owned(), subject(alice)),
        ]),
        InsertOptions::default(),
    ))
    .unwrap();

    block_on(db.tx_ref(tx_b).insert(
        "notes",
        BTreeMap::from([
            ("owner".to_owned(), subject(alice)),
            ("title".to_owned(), Value::String("alice-3".to_owned())),
        ]),
        InsertOptions {
            identity: WriteIdentity::Session(alice),
            ..Default::default()
        },
    ))
    .unwrap();
    let err = block_on(db.commit_serializable_handle(tx_b)).unwrap_err();
    assert_eq!(err.code, ErrorCode::TransactionConflict);
}

/// `Db::with_scoped_claims` temporarily overrides an author's claims and
/// restores the previous claims on normal completion, error return, and
/// cancelled/dropped futures without affecting ambient sessions.
#[test]
fn with_scoped_claims_isolates_and_restores_across_errors_and_cancellation() {
    let alice = AuthorSubject::for_test_uuid(uuid::uuid!("a1000000-0000-0000-0000-000000000011"));

    let admin_insert = PolicyExpr::And(vec![owned_by_session(), claim_eq("role", "admin")]);
    let schema = compile_schema(
        &SchemaBuilder::new()
            .table(
                TableSchemaBuilder::new("notes")
                    .column("owner", ColumnType::Text)
                    .column("title", ColumnType::Text)
                    .policies(
                        TablePolicies::new()
                            .with_select(admin_insert.clone())
                            .with_insert(admin_insert),
                    ),
            )
            .build(),
    );

    let db = open_authority(schema, 2);
    block_on(db.set_identity_claims(alice, claim_map("role", "viewer")));

    let try_insert = |title: &str| {
        block_on(db.insert(
            "notes",
            BTreeMap::from([
                ("owner".to_owned(), subject(alice)),
                ("title".to_owned(), Value::String(title.to_owned())),
            ]),
            InsertOptions {
                identity: WriteIdentity::Session(alice),
                ..Default::default()
            },
        ))
    };

    // Ambient viewer claims deny insert.
    assert_eq!(
        try_insert("denied-ambient").unwrap_err().code,
        ErrorCode::WriteRejected
    );

    // Scoped admin claims allow insert, then restore viewer on completion.
    block_on(
        db.with_scoped_claims(Some((alice, claim_map("role", "admin"))), async || {
            db.insert(
                "notes",
                BTreeMap::from([
                    ("owner".to_owned(), subject(alice)),
                    (
                        "title".to_owned(),
                        Value::String("allowed-scoped".to_owned()),
                    ),
                ]),
                InsertOptions {
                    identity: WriteIdentity::Session(alice),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }),
    );
    assert_eq!(
        try_insert("restored-after-ok").unwrap_err().code,
        ErrorCode::WriteRejected
    );

    // Error inside scope still restores prior claims.
    let err: Result<(), &str> = block_on(
        db.with_scoped_claims(Some((alice, claim_map("role", "admin"))), async || {
            Err("boom")
        }),
    );
    assert_eq!(err, Err("boom"));
    assert_eq!(
        try_insert("restored-after-err").unwrap_err().code,
        ErrorCode::WriteRejected
    );

    // Dropping a pending future mid-await restores prior claims via RAII Drop.
    {
        let mut fut = pin!(
            db.with_scoped_claims(Some((alice, claim_map("role", "admin"))), async || {
                std::future::pending::<()>().await
            },)
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        // Future is dropped here while pending.
    }
    assert_eq!(
        try_insert("restored-after-cancel").unwrap_err().code,
        ErrorCode::WriteRejected
    );

    // Explicitly empty claims isolate from ambient admin claims, then restore them.
    block_on(db.set_identity_claims(alice, claim_map("role", "admin")));
    let denied_inside = block_on(db.with_scoped_claims(
        Some((alice, BTreeMap::new())),
        async || {
            db.insert(
                "notes",
                BTreeMap::from([
                    ("owner".to_owned(), subject(alice)),
                    ("title".to_owned(), Value::String("denied-empty".to_owned())),
                ]),
                InsertOptions {
                    identity: WriteIdentity::Session(alice),
                    ..Default::default()
                },
            )
            .await
        },
    ));
    assert_eq!(denied_inside.unwrap_err().code, ErrorCode::WriteRejected);
    try_insert("restored-ambient-admin").unwrap();
}

/// `Db::advise_for_view` evaluates read/insert/update/delete policies under
/// scoped claims, rolls back dry-run mutations, honors pinned bundle views,
/// and answers `Unknown` on a replica.
#[test]
fn advise_for_view_checks_policies_rolls_back_and_honors_pinned_bundle() {
    let alice = AuthorSubject::for_test_uuid(uuid::uuid!("a1000000-0000-0000-0000-000000000021"));
    let bob = AuthorSubject::for_test_uuid(uuid::uuid!("b2000000-0000-0000-0000-000000000022"));

    let pro_owner = PolicyExpr::And(vec![owned_by_session(), claim_eq("tier", "pro")]);
    let bundle_a_schema = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("notes")
                .column("owner", ColumnType::Text)
                .column("title", ColumnType::Text)
                .policies(
                    TablePolicies::new()
                        .with_select(pro_owner.clone())
                        .with_insert(pro_owner.clone())
                        .with_update(Some(pro_owner.clone()), pro_owner.clone())
                        .with_delete(pro_owner),
                ),
        )
        .build();

    let deny_all = SchemaBuilder::new()
        .table(
            TableSchemaBuilder::new("notes")
                .column("owner", ColumnType::Text)
                .column("title", ColumnType::Text)
                .policies(
                    TablePolicies::new()
                        .with_select(PolicyExpr::False)
                        .with_insert(PolicyExpr::False)
                        .with_update(Some(PolicyExpr::False), PolicyExpr::False)
                        .with_delete(PolicyExpr::False),
                ),
        )
        .build();

    let compiled_a = compile_schema(&bundle_a_schema);
    let version = compiled_a.version_id();
    let db = open_authority(compiled_a, 3);
    let bundle_a = block_on(db.publish_bundle(&bundle_a_schema)).unwrap();

    // Seed one note owned by Alice.
    let note_id = RowUuid::from_bytes([9; 16]);
    block_on(db.insert(
        "notes",
        BTreeMap::from([
            ("owner".to_owned(), subject(alice)),
            ("title".to_owned(), Value::String("original".to_owned())),
        ]),
        InsertOptions {
            row_id: Some(note_id),
            ..Default::default()
        },
    ))
    .unwrap();

    // Set ambient claims to `pro` and verify scoped `free` denies without clobbering ambient.
    block_on(db.set_identity_claims(alice, claim_map("tier", "pro")));

    let insert_action = PermissionAdviceAction::Insert {
        table: "notes".to_owned(),
        cells: BTreeMap::from([
            ("owner".to_owned(), subject(alice)),
            (
                "title".to_owned(),
                Value::String("dry-run-insert".to_owned()),
            ),
        ]),
    };
    let read_action = PermissionAdviceAction::Read {
        table: "notes".to_owned(),
        row: note_id,
    };
    let update_action = PermissionAdviceAction::Update {
        table: "notes".to_owned(),
        row: note_id,
        patch: BTreeMap::from([(
            "title".to_owned(),
            Value::String("dry-run-update".to_owned()),
        )]),
    };
    let delete_action = PermissionAdviceAction::Delete {
        table: "notes".to_owned(),
        row: note_id,
    };

    assert_eq!(
        block_on(db.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "pro")),
            insert_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Allowed
    );
    assert_eq!(
        block_on(db.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "free")),
            insert_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Denied
    );
    assert_eq!(
        block_on(db.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "pro")),
            read_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Allowed
    );
    assert_eq!(
        block_on(db.advise_for_view(
            Some(bob),
            Some(claim_map("tier", "pro")),
            read_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Denied
    );
    assert_eq!(
        block_on(db.advise_for_view(Some(alice), Some(claim_map("tier", "pro")), update_action,))
            .unwrap(),
        PermissionAdvice::Allowed
    );
    assert_eq!(
        block_on(db.advise_for_view(Some(alice), Some(claim_map("tier", "pro")), delete_action,))
            .unwrap(),
        PermissionAdvice::Allowed
    );
    // System (None or AuthorSubject::SYSTEM) is always allowed on valid ops.
    assert_eq!(
        block_on(db.advise_for_view(None, None, read_action.clone())).unwrap(),
        PermissionAdvice::Allowed
    );
    assert_eq!(
        block_on(db.advise_for_view(Some(AuthorSubject::SYSTEM), None, read_action.clone()))
            .unwrap(),
        PermissionAdvice::Allowed
    );

    // Dry runs must leave the table completely untouched (still 1 row titled "original").
    let all_notes = db.prepare_query(&Query::from("notes")).unwrap();
    let rows = block_on(db.all(&all_notes, ReadOpts::default())).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].row_uuid(), note_id);
    assert_eq!(
        rows[0].cell("title"),
        Some(Value::String("original".to_owned()))
    );

    // Publish bundle B (`deny_all`). A `pinned_view` to bundle B denies Alice,
    // while a `pinned_view` to bundle A still allows Alice.
    let bundle_b = block_on(db.publish_bundle(&deny_all)).unwrap();
    let pinned_b = block_on(db.pinned_view(version, Some(&bundle_b)))
        .unwrap()
        .expect("bundle B pinned view");
    assert_eq!(
        block_on(pinned_b.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "pro")),
            read_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Denied
    );
    let pinned_a = block_on(db.pinned_view(version, Some(&bundle_a)))
        .unwrap()
        .expect("bundle A pinned view");
    assert_eq!(
        block_on(pinned_a.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "pro")),
            read_action.clone(),
        ))
        .unwrap(),
        PermissionAdvice::Allowed
    );
    assert_eq!(
        block_on(pinned_a.advise_for_view(
            Some(alice),
            Some(claim_map("tier", "pro")),
            insert_action,
        ))
        .unwrap(),
        PermissionAdvice::Allowed
    );

    // A replica connected to an upstream answers Unknown.
    let replica = block_on(Db::open(DbConfig::new(
        compile_schema(&bundle_a_schema),
        DbIdentity {
            node: NodeUuid::from_bytes([4; 16]),
            author: alice,
        },
    )))
    .unwrap();
    let (client_side, _server_side) = duplex_transport::duplex();
    block_on(replica.connect_upstream(client_side));
    assert_eq!(
        block_on(
            replica.advise_for_view(Some(alice), Some(claim_map("tier", "pro")), read_action,)
        )
        .unwrap(),
        PermissionAdvice::Unknown
    );
}
