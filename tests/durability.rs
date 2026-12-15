use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use graphite::{CheckpointPolicy, Database, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "graphite-durability-test-{}-{nanos}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        TempDirectory(path)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("wal.log")
    }

    fn snapshot(&self) -> PathBuf {
        self.0.join("snapshot.gql")
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scalar(db: &mut Database, query: &str) -> Value {
    db.execute(query)
        .unwrap()
        .remove(0)
        .rows
        .remove(0)
        .remove(0)
}

#[test]
fn a_failed_statement_leaves_the_graph_unchanged() {
    let mut db = Database::new();
    db.execute(r#"CREATE (:Person {name: "base"})"#).unwrap();
    assert_eq!(db.graph().node_count(), 1);
    let before = db.dump();

    // The first pattern creates a node; the second fails because `a` is
    // already bound with a label and properties.
    let error = db
        .execute(r#"CREATE (a:Person {name: "A"}), (a:Person {name: "B"}), (:Person {name: "C"})"#)
        .unwrap_err();
    assert!(error.message.contains("already bound"));
    assert_eq!(db.graph().node_count(), 1);
    assert_eq!(db.dump(), before);
}

#[test]
fn transactions_commit_and_roll_back() {
    let mut db = Database::new();

    let mut transaction = db.begin();
    transaction
        .execute(r#"CREATE (:Person {name: "discarded"})"#)
        .unwrap();
    transaction.rollback();
    assert_eq!(db.graph().node_count(), 0);

    let mut transaction = db.begin();
    transaction
        .execute(r#"CREATE (:Person {name: "kept"})"#)
        .unwrap();
    transaction
        .execute(r#"MATCH (p:Person) SET p.seen = true"#)
        .unwrap();
    transaction.commit().unwrap();

    assert_eq!(db.graph().node_count(), 1);
    assert_eq!(
        scalar(&mut db, r#"MATCH (p:Person) RETURN p.seen"#),
        Value::Bool(true)
    );
}

#[test]
fn an_aborted_transaction_cannot_commit() {
    let mut db = Database::new();

    let mut transaction = db.begin();
    assert!(transaction
        .execute(r#"CREATE (a:Person {name: "A"}), (a:Person {name: "B"})"#)
        .is_err());
    assert!(transaction.is_failed());
    assert!(transaction.commit().is_err());
    assert_eq!(db.graph().node_count(), 0);
}

#[test]
fn a_parse_error_aborts_an_explicit_transaction() {
    let mut db = Database::new();
    let mut transaction = db.begin();

    assert!(transaction.execute("MATCH (n RETURN n").is_err());
    assert!(transaction.is_failed());
    assert!(transaction.commit().is_err());
    assert_eq!(db.graph().node_count(), 0);
}

#[test]
fn rollback_restores_deleted_nodes_and_relationships() {
    let mut db = Database::new();
    db.execute(
        r#"CREATE (a:Person {name: "Alice"})-[:KNOWS {since: 2019}]->(b:Person {name: "Bob"})"#,
    )
    .unwrap();
    let before = db.dump();

    let mut transaction = db.begin();
    transaction.execute("MATCH (n) DETACH DELETE n").unwrap();
    let remaining = transaction
        .execute("MATCH (n) RETURN count(*) AS count")
        .unwrap()
        .remove(0)
        .rows
        .remove(0)
        .remove(0);
    assert_eq!(remaining, Value::Int(0));
    transaction.rollback();

    assert_eq!(db.graph().node_count(), 2);
    assert_eq!(db.graph().edge_count(), 1);
    assert_eq!(db.dump(), before);

    // IDs allocated by the rolled-back transaction must be reusable.
    assert_eq!(
        scalar(&mut db, "CREATE (c:Person) RETURN id(c)"),
        Value::Int(3)
    );
}

#[test]
fn rollback_restores_changed_and_added_properties() {
    let mut db = Database::new();
    db.execute(r#"CREATE (:Item {name: "widget", active: true})"#)
        .unwrap();

    let mut transaction = db.begin();
    transaction
        .execute(r#"MATCH (n:Item) SET n.active = false, n.added = 42"#)
        .unwrap();
    transaction.rollback();

    assert_eq!(
        scalar(&mut db, "MATCH (n:Item) RETURN n.active"),
        Value::Bool(true)
    );
    assert_eq!(
        scalar(&mut db, "MATCH (n:Item) RETURN n.added"),
        Value::Null
    );
}

#[test]
fn a_failed_delete_and_create_restores_the_original_graph() {
    let mut db = Database::new();
    db.execute(r#"CREATE (:Person {name: "Alice"})-[:KNOWS]->(:Person {name: "Bob"})"#)
        .unwrap();
    let before = db.dump();

    let error = db
        .execute(
            r#"
            MATCH (n) DETACH DELETE n;
            CREATE (a:Person {name: "A"}), (a:Person {name: "B"}), (:Person {name: "C"});
            "#,
        )
        .unwrap_err();
    assert!(error.message.contains("already bound"));
    assert_eq!(db.dump(), before);
    assert_eq!(db.graph().node_count(), 2);
    assert_eq!(db.graph().edge_count(), 1);
}

#[test]
fn committed_deletes_survive_reopening() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:A)-[:LINK]->(:B)"#).unwrap();
        db.execute("MATCH (n) DETACH DELETE n").unwrap();
    }

    {
        let db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 0);
        assert_eq!(db.graph().edge_count(), 0);
    }
}

#[test]
fn checkpoint_policy_compacts_before_the_next_write() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.set_checkpoint_policy(CheckpointPolicy {
            max_wal_bytes: u64::MAX,
            max_wal_records: 1,
        });

        db.execute(r#"CREATE (:A {name: "first"})"#).unwrap();
        assert_eq!(db.last_sequence(), 1);
        assert!(!directory.snapshot().exists());

        db.execute(r#"CREATE (:B {name: "second"})"#).unwrap();
        assert_eq!(db.last_sequence(), 2);

        let snapshot = fs::read_to_string(directory.snapshot()).unwrap();
        assert!(snapshot.contains("// graphite-snapshot seq=1"));
        assert!(snapshot.contains("first"));
        assert!(!snapshot.contains("second"));
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.last_sequence(), 2);
        assert_eq!(db.graph().node_count(), 2);
        assert_eq!(scalar(&mut db, "MATCH (n) RETURN count(*)"), Value::Int(2));
    }
}

#[test]
fn savepoints_roll_back_part_of_a_transaction() {
    let mut db = Database::new();
    db.execute(r#"CREATE (:Person {name: "Alice"})"#).unwrap();

    let mut transaction = db.begin();
    transaction
        .execute(r#"CREATE (:Person {name: "Bob"})"#)
        .unwrap();
    let savepoint = transaction.savepoint().unwrap();

    transaction
        .execute(r#"CREATE (:Person {name: "Carol"})"#)
        .unwrap();
    transaction
        .execute("MATCH (n) SET n.touched = true")
        .unwrap();
    transaction.rollback_to(savepoint).unwrap();

    transaction
        .execute(r#"CREATE (:Person {name: "Dave"})"#)
        .unwrap();
    transaction.commit().unwrap();

    assert_eq!(
        scalar(&mut db, "MATCH (n:Person) RETURN count(*)"),
        Value::Int(3)
    );
    assert_eq!(
        scalar(
            &mut db,
            r#"MATCH (n:Person {name: "Carol"}) RETURN count(*)"#
        ),
        Value::Int(0)
    );
    assert_eq!(
        scalar(&mut db, "MATCH (n) WHERE n.touched = true RETURN count(*)"),
        Value::Int(0)
    );
}

#[test]
fn rollback_to_a_savepoint_recovers_from_an_aborted_statement() {
    let mut db = Database::new();
    let mut transaction = db.begin();

    transaction.execute("CREATE (:A)").unwrap();
    let savepoint = transaction.savepoint().unwrap();

    assert!(transaction
        .execute(r#"CREATE (a:B {name: "x"}), (a:B {name: "y"})"#)
        .is_err());
    assert!(transaction.is_failed());

    transaction.rollback_to(savepoint).unwrap();
    assert!(!transaction.is_failed());

    transaction.execute("CREATE (:C)").unwrap();
    transaction.commit().unwrap();

    assert_eq!(db.graph().node_count(), 2);
    assert_eq!(
        scalar(&mut db, "MATCH (n:B) RETURN count(*)"),
        Value::Int(0)
    );
}

#[test]
fn savepoints_restore_id_allocation() {
    let mut db = Database::new();
    let mut transaction = db.begin();

    transaction.execute("CREATE (:A)").unwrap();
    let savepoint = transaction.savepoint().unwrap();
    transaction.execute("CREATE (:B)").unwrap();
    transaction.rollback_to(savepoint).unwrap();

    assert_eq!(
        transaction
            .execute("CREATE (c:C) RETURN id(c)")
            .unwrap()
            .remove(0)
            .rows
            .remove(0)
            .remove(0),
        Value::Int(2)
    );
    transaction.commit().unwrap();
}

#[test]
fn savepoints_are_bound_to_their_transaction_and_position() {
    let mut db = Database::new();

    {
        let transaction = db.begin();
        let savepoint = transaction.savepoint().unwrap();
        transaction.rollback();

        let mut other = db.begin();
        assert!(other.rollback_to(savepoint).is_err());
        other.rollback();
    }

    let mut transaction = db.begin();
    transaction.execute("CREATE (:A)").unwrap();
    let first = transaction.savepoint().unwrap();
    transaction.execute("CREATE (:B)").unwrap();
    let second = transaction.savepoint().unwrap();
    transaction.rollback_to(first).unwrap();
    assert!(transaction.rollback_to(second).is_err());
    transaction.rollback();
}

#[test]
fn savepoints_are_invalid_after_the_journal_is_reused() {
    let mut db = Database::new();
    let mut transaction = db.begin();

    let clean = transaction.savepoint().unwrap();
    transaction.execute("CREATE (:A)").unwrap();
    let after_a = transaction.savepoint().unwrap();
    transaction.rollback_to(clean).unwrap();

    transaction.execute("CREATE (:B)").unwrap();
    assert!(transaction.rollback_to(after_a).is_err());

    transaction.rollback_to(clean).unwrap();
    transaction.execute("CREATE (:C)").unwrap();
    transaction.commit().unwrap();

    assert_eq!(db.graph().node_count(), 1);
    assert_eq!(
        scalar(&mut db, "MATCH (n:C) RETURN count(*)"),
        Value::Int(1)
    );
}

#[test]
fn savepoint_rollback_is_reflected_in_the_wal() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        let mut transaction = db.begin();
        transaction.execute("CREATE (:A)").unwrap();
        let savepoint = transaction.savepoint().unwrap();
        transaction.execute("CREATE (:B)").unwrap();
        transaction.rollback_to(savepoint).unwrap();
        transaction.execute("CREATE (:C)").unwrap();
        transaction.commit().unwrap();

        assert_eq!(db.graph().node_count(), 2);
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 2);
        assert_eq!(
            scalar(&mut db, "MATCH (n:B) RETURN count(*)"),
            Value::Int(0)
        );
        assert_eq!(
            scalar(&mut db, "MATCH (n:C) RETURN count(*)"),
            Value::Int(1)
        );
    }
}

#[test]
fn a_corrupt_snapshot_is_rejected_when_reopening() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:A {name: "original"})"#).unwrap();
        db.checkpoint().unwrap();
    }

    let content = fs::read_to_string(directory.snapshot()).unwrap();
    fs::write(
        directory.snapshot(),
        content.replace("\"original\"", "\"tampered\""),
    )
    .unwrap();

    let error = Database::open(&directory.0).unwrap_err();
    assert!(error.message.contains("checksum"));
}

#[test]
fn a_database_directory_is_locked_while_open() {
    let directory = TempDirectory::new();
    let db = Database::open(&directory.0).unwrap();

    let error = Database::open(&directory.0).unwrap_err();
    assert!(error.message.contains("already open"));

    drop(db);
    Database::open(&directory.0).unwrap();
}

#[test]
fn read_only_transactions_do_not_advance_the_sequence() {
    let mut db = Database::new();
    db.execute("CREATE (:Person)").unwrap();
    let sequence = db.last_sequence();

    let mut transaction = db.begin();
    transaction.execute("MATCH (p:Person) RETURN p").unwrap();
    transaction.commit().unwrap();

    assert_eq!(db.last_sequence(), sequence);
}

#[test]
fn committed_writes_survive_reopening() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:Person {name: "Alice"})-[:KNOWS]->(:Person {name: "Bob"})"#)
            .unwrap();
        assert_eq!(db.last_sequence(), 1);
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 2);
        assert_eq!(db.graph().edge_count(), 1);
        assert_eq!(db.last_sequence(), 1);
        assert_eq!(
            scalar(&mut db, r#"MATCH (p:Person {name: "Alice"}) RETURN p.name"#),
            Value::String("Alice".into())
        );
    }

    assert!(directory.snapshot().exists());
}

#[test]
fn multiple_transactions_replay_in_order() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();

        let mut transaction = db.begin();
        transaction
            .execute(r#"CREATE (:Counter {name: "c", value: 1})"#)
            .unwrap();
        transaction.commit().unwrap();

        db.execute(r#"MATCH (c:Counter) SET c.value = c.value + 1"#)
            .unwrap();
        db.execute(r#"MATCH (c:Counter) SET c.value = c.value + 1"#)
            .unwrap();
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(
            scalar(&mut db, "MATCH (c:Counter) RETURN c.value"),
            Value::Int(3)
        );
        assert_eq!(db.graph().node_count(), 1);
    }
}

#[test]
fn checkpoint_and_new_writes_recover_correctly() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:A {name: "snapshotted"})"#).unwrap();
        db.checkpoint().unwrap();
        assert_eq!(db.last_sequence(), 1);

        db.execute(r#"CREATE (:B {name: "in-wal"})"#).unwrap();
        assert_eq!(db.last_sequence(), 2);
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 2);
        assert_eq!(db.last_sequence(), 2);
        assert_eq!(scalar(&mut db, "MATCH (n) RETURN count(*)"), Value::Int(2));
    }
}

#[test]
fn writes_after_reopening_a_checkpointed_database_are_recovered() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:A {name: "before"})"#).unwrap();
        db.checkpoint().unwrap();
    }

    {
        // The WAL is header-only here. Opening it must position appends at the
        // end rather than overwriting the header.
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 1);
        db.execute(r#"CREATE (:B {name: "after"})"#).unwrap();
    }

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 2);
        assert_eq!(scalar(&mut db, "MATCH (n) RETURN count(*)"), Value::Int(2));
    }
}

#[test]
fn a_torn_wal_tail_is_ignored() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute(r#"CREATE (:A {name: "durable"})"#).unwrap();
    }

    let mut bytes = fs::read(directory.wal()).unwrap();
    bytes.extend_from_slice(&[0xff; 32]);
    fs::write(directory.wal(), bytes).unwrap();

    {
        let mut db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 1);
        assert_eq!(
            scalar(&mut db, "MATCH (n:A) RETURN n.name"),
            Value::String("durable".into())
        );
    }
}

#[test]
fn a_corrupt_wal_header_is_rejected() {
    let directory = TempDirectory::new();

    {
        let _db = Database::open(&directory.0).unwrap();
    }
    fs::write(directory.wal(), b"not a graphite wal").unwrap();

    let error = Database::open(&directory.0).unwrap_err();
    assert!(error.message.contains("not a Graphite write-ahead log"));
}

#[test]
fn reopening_compacts_the_wal() {
    let directory = TempDirectory::new();

    {
        let mut db = Database::open(&directory.0).unwrap();
        db.execute("CREATE (:A)").unwrap();
        db.execute("CREATE (:B)").unwrap();
    }
    assert!(fs::metadata(directory.wal()).unwrap().len() > 0);

    {
        let db = Database::open(&directory.0).unwrap();
        assert_eq!(db.graph().node_count(), 2);
    }

    let snapshot = fs::read_to_string(directory.snapshot()).unwrap();
    assert!(snapshot.contains("// graphite-snapshot seq=2"));
    let wal = fs::read_to_string(directory.wal()).unwrap();
    assert_eq!(wal, "GRAPHITE-WAL-1\n");
}
