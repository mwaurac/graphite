# Graphite — Milestone 2a: Atomicity & Durability

**Version:** 0.1.0  
**Status:** Complete for the single-writer, single-process slice  
**Scope:** Make acknowledged writes survive a crash, make scripts atomic, and add
an explicit transaction API. Concurrency, isolation levels, and a query planner
are still out of scope.

---

## 1. What changed

Milestone 1 was an in-memory database with an explicit snapshot command. A crash
lost everything since the last `:save`, and a script that failed halfway could
leave a partial graph.

Milestone 2a adds:

1. **Atomic scripts.** `Database::execute` treats every call as one transaction.
   If any statement fails, no statement in that call is applied.
2. **Explicit transactions.** `Database::begin()` returns a `Transaction` with
   `execute`, `commit`, and `rollback`. Writes are applied to the live graph and an
   undo journal reverts them on rollback or failure. A failed transaction is
   aborted and cannot be committed.
3. **Durable commits.** `Database::open(dir)` enables a write-ahead log. A commit
   returns only after its WAL record has been written and `fsync`ed.
4. **Crash recovery.** On startup Graphite loads the snapshot, replays valid WAL
   records with a sequence greater than the snapshot's, and checkpoints.
5. **Torn-tail tolerance.** A partial or corrupt final WAL record is ignored,
   treating it as a transaction that never acknowledged a commit.
6. **Atomic snapshots.** Checkpoints write `snapshot.gql.tmp`, `fsync` it, rename
   it over `snapshot.gql`, and `fsync` the directory. The WAL is truncated only
   after the new snapshot is durable.
7. **Persistent CLI mode.** `graphite --db <dir>` opens or creates a database
   directory. `:checkpoint` forces a snapshot and WAL truncation.
8. **Process locking.** An exclusive advisory lock on `<dir>/db.lock` is held for
   the lifetime of the database handle, so a second process cannot append to or
   recover the same directory concurrently.
9. **Checkpoint policy.** Before the first write of a transaction, Graphite
   checkpoints automatically when the WAL reaches 4 MiB or 10,000 records. The
   limits are configurable with `CheckpointPolicy`.
10. **Savepoints.** A transaction can mark a point with `Transaction::savepoint`,
    roll back to it with `rollback_to`, and continue. This also recovers a
    transaction after a failed statement.
11. **Snapshot checksums and format versioning.** New snapshots record a format
    version and CRC32 of the sequence plus script body. A corrupt or unrecognised
    snapshot is rejected instead of being silently replayed.

The language, graph model, and query results are unchanged.

---

## 2. Transaction semantics

```rust
let mut db = Database::open("data/social")?;

let mut tx = db.begin();
tx.execute(r#"CREATE (:Person {name: "Alice"})"#)?;
tx.execute(r#"CREATE (:Person {name: "Bob"})"#)?;
tx.commit()?;
```

A transaction can roll back only the work done after a savepoint:

```rust
let mut tx = db.begin();
tx.execute(r#"CREATE (:Person {name: "Alice"})"#)?;
let savepoint = tx.savepoint()?;

tx.execute(r#"CREATE (:Person {name: "Discarded"})"#)?;
tx.rollback_to(savepoint)?;

tx.execute(r#"CREATE (:Person {name: "Bob"})"#)?;
tx.commit()?;
```

- Writes are applied to the live graph and recorded in an **undo journal**.
  Read-only transactions record nothing and do not copy the graph.
- `commit` appends one WAL record for the transaction and then discards the undo
  journal. If the WAL append fails, the journal reverts the in-memory changes.
- Dropping a transaction without committing rolls it back by replaying the undo
  journal in reverse. `rollback` does the same explicitly and consumes the
  transaction.
- `savepoint` records the current journal position, source list, and ID counters.
  `rollback_to` reverts everything after that point and lets the transaction
  continue. A savepoint is bound to the transaction that created it.
- Any execution error aborts the transaction. An aborted transaction cannot be
  committed, but it can be restored with `rollback_to` if the caller created a
  savepoint before the failure; otherwise it must be rolled back.
- `Database::execute` is a convenience wrapper that begins, executes, and commits
  one transaction. Multiple `;`-separated statements in one call are therefore
  all-or-nothing.
- There is one writer at a time because the API requires `&mut Database`.
  Transactions do not provide isolation between processes or threads.

---

## 3. On-disk layout

A persistent database is a directory:

```text
data/social/
  db.lock           advisory exclusive lock held while the database is open
  snapshot.gql      graph as of a sequence number, written atomically
  wal.log           append-only records for commits after the snapshot
```

`snapshot.gql` begins with a comment that stores the sequence, format version, and
checksum:

```cypher
// graphite-snapshot seq=42 format=1 crc32=1a2b3c4d
// Graphite snapshot
CREATE (:Person {name: "Alice"});
...
```

The checksum covers the sequence number and the script body after the header. A
missing or mismatched checksum is a startup error. Snapshots written before
format versioning (with only `// graphite-snapshot seq=N`) are still accepted and
verified by parsing, but files without a snapshot header are rejected.

The snapshot body is still a normal Graphite script, so it remains inspectable
and importable.

### WAL record format

Each record is:

```text
[sequence: u64 little-endian]
[payload length: u64 little-endian]
[crc32(sequence || payload): u32 little-endian]
[payload: UTF-8 Graphite statements]
```

The file starts with `GRAPHITE-WAL-1\n`. A transaction's sources are joined with
`\n;\n` into one payload, so replay applies the whole transaction or nothing.

Recovery reads records from the start and stops at the first record that is
truncated, too large, or fails its checksum. A record at or below the snapshot
sequence is skipped. After replay, Graphite writes a fresh snapshot and truncates
the WAL.

### Durability ordering

Commit:

1. Append the WAL record.
2. `fsync` the WAL.
3. Discard the undo journal (the in-memory graph already contains the changes).
4. Return success.

If step 1 or 2 fails, the undo journal reverts the in-memory changes.

### Automatic checkpoint policy

A persistent database has a `CheckpointPolicy`:

```rust
use graphite::{CheckpointPolicy, Database};

let mut db = Database::open("data/social")?;
db.set_checkpoint_policy(CheckpointPolicy {
    max_wal_bytes: 8 * 1024 * 1024,
    max_wal_records: 20_000,
});
```

Before the first write of a transaction, Graphite checkpoints if either limit has
been reached. This is safe because no uncommitted writes are in the graph at that
point. A transaction can therefore push the WAL past a limit by at most its own
size. The default is 4 MiB or 10,000 records.

Checkpoint errors are returned before the new transaction starts, so the caller
does not receive a false success for a write that was never logged.

### Checkpoint ordering

Checkpoint:

1. Write `snapshot.gql.tmp` with the new sequence.
2. `fsync` the file.
3. Rename over `snapshot.gql`.
4. `fsync` the directory.
5. Truncate the WAL and write its header.
6. `fsync` the WAL.

The ordering makes the interesting crash windows safe:

| Crash point | Recovery result |
| --- | --- |
| During WAL append | Partial record is ignored; transaction is lost as unacknowledged |
| After WAL `fsync`, before commit returns | Record is replayed; transaction survives |
| During snapshot write | Old snapshot remains; WAL replays |
| After snapshot rename, before WAL truncation | WAL records at or below snapshot sequence are skipped |
| After WAL truncation | New snapshot is already durable |

---

## 4. Process safety

A persistent database is protected by an exclusive advisory file lock on
`db.lock`. `Database::open` acquires the lock before it reads the snapshot or WAL,
so recovery cannot race another process. The lock is released when the `Database`
(and its `Storage` handle) is dropped or the process exits.

A second `Database::open` for the same directory returns:

```text
database `data/social` is already open by another process
```

The lock is advisory: it only protects programs that cooperate with it. It also
excludes concurrent readers, because Graphite does not yet have a read-only mode
or MVCC. Filesystems that do not support locking report an error rather than
silently running unprotected.

---

## 5. Tests added

`tests/durability.rs` covers:

- A statement that fails midway leaves the graph byte-for-byte unchanged.
- Explicit `commit` and `rollback`.
- Rolling back deletes restores nodes, relationships, labels, properties, and ID
  allocation.
- Rolling back `SET` restores changed and newly added properties.
- A failed delete-and-create script restores the original graph.
- Committed deletes survive reopening.
- An aborted transaction cannot commit.
- Rolling back to a savepoint discards later writes and restores property changes.
- A failed statement can be recovered by rolling back to a savepoint.
- Savepoints restore ID allocation and are bound to their transaction and position.
- A savepoint rollback is reflected in the durable WAL after reopening.
- Read-only transactions do not advance the sequence.
- Committed nodes and relationships survive reopening.
- Multiple transactions replay in order.
- Snapshot plus later WAL records recover together.
- The configured checkpoint policy compacts the WAL before the next write.
- Writing after reopening a checkpointed database appends to the WAL correctly.
- A torn WAL tail is ignored.
- A corrupt WAL header is rejected.
- A corrupt snapshot checksum is rejected when reopening.
- Legacy snapshots without a format version still load.
- Snapshot files without a header or with an unknown format are rejected.
- Reopening compacts the WAL and preserves the snapshot sequence.
- A database directory cannot be opened twice while a handle is alive.
- The lock is released when the handle is dropped.

`src/storage.rs` unit tests cover WAL round-trips, appending after reopening an
existing log, torn tails, header repair, checksum corruption, snapshot sequence
parsing, snapshot checksum and format validation, checkpoint truncation, and
directory locking. `tests/cli.rs` adds
persistent CLI round-trips and checks that a failed CLI query does not persist
partial writes.

---

## 6. Known limitations

These are deliberate cuts for this slice, not accidental omissions:

### Storage and performance

- **The WAL can exceed its checkpoint threshold by one transaction.** Checkpoints
  happen before the first write of a transaction, so a very large transaction can
  overshoot the configured limit. Checkpointing is synchronous and blocks writes;
  there is no background checkpoint thread or group commit.
- **Full snapshot checkpoints.** Every checkpoint serialises the entire graph.
  Transactions are incremental, but a production design still needs incremental
  checkpoints or a log-structured store.
- **Exclusive advisory locking only.** The lock excludes concurrent readers as
  well as writers, and it relies on programs cooperating with the lock. There is
  no read-only or shared-lock mode yet.
- **No snapshot encryption or authentication.** CRC32 detects accidental
  corruption, not deliberate tampering.
- **No migration tooling between format versions.** New snapshots carry a format
  version, and unknown versions are rejected, but there is no upgrade path yet.
- **`fsync` of a directory is Unix-oriented.** The implementation targets macOS
  and Linux.

### Transactions and concurrency

- **Single writer, no concurrent readers.** `&mut Database` prevents sharing
  within Rust, and the directory lock excludes other processes entirely; there is
  no MVCC or read-only mode.
- **No isolation levels.** A transaction sees its own uncommitted writes because
  it operates on the live graph; other transactions cannot run concurrently
  because of the mutable borrow.
- **No automatic statement savepoints.** Savepoints are explicit. A failed
  statement aborts the transaction unless the caller had already created a
  savepoint and invokes `rollback_to`.
- **No durability level configuration.** Every commit pays for `fsync`.
- **No transaction timeout or deadlock handling.** Deadlocks cannot occur without
  concurrency, but the API has no policy for future locking.
- **Commit errors can be ambiguous.** If a WAL `fsync` fails after bytes reached
  the file, `commit` returns an error but recovery may still apply the
  transaction. The database is not poisoned after an I/O error; a production
  system should fail closed and require an explicit reopen.

### Correctness and semantics

- **No semantic-analysis pass.** Some errors are discovered after earlier
  statements in the same transaction have mutated the graph. Atomicity prevents
  those changes from being committed, but a pre-execution validation pass would be
  cheaper and clearer.
- **No constraints or uniqueness.** Duplicate logical entities are still allowed.
- **No parameters.** Queries are re-parsed and re-logged as source text.
- **Replay depends on deterministic query execution.** IDs and iteration order are
  deterministic today; future nondeterministic functions would need a physical
  redo log instead of a logical one.

---

## 7. Recommended next steps

In priority order:

1. **Incremental, online checkpointing** so large graphs are not fully serialised
   while writes are blocked.
2. **Semantic analysis before mutation** to reject invalid label/property updates
   and bound-variable reuse up front.
3. **Constraints and unique indexes**, especially uniqueness on a chosen identity
   property.
4. **Parameterised queries**, then property indexes and `EXPLAIN`.
5. **Read-only/shared locking, multi-process server mode, and MVCC** after the
   single-node storage layer is efficient.
6. **Format-migration tooling** for future snapshot and WAL versions.

---

## 8. How this changes the Milestone 1 assessment

The Milestone 1 gap analysis listed statement atomicity, WAL durability, crash
recovery, and a transaction API as the top four recommendations. This slice
implements the single-process versions of all four, adds an exclusive directory
lock so separate processes cannot corrupt the same WAL, replaced whole-graph
transaction copies with an undo journal, added a WAL-size/record checkpoint
policy, added intra-transaction savepoints, and added snapshot checksums and
format versioning. The remaining top gap is **incremental online checkpointing**,
followed by constraints and semantic validation.
