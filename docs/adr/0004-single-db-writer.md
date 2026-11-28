# ADR 0004: Single database writer

## Status

Accepted.

## Context

The capture pipeline and the API both write: frames, sessions, tokens, audit rows, and retention deletes. SQLite allows many readers and one writer. A second writer blocks, returns `SQLITE_BUSY`, or, with a careless pool, interleaves transactions.

The capture callback must not wait on the database. A write transaction that is held across a file read, a Keychain call, or any other await will stall every reader and can deadlock the actor. A database fault that the daemon quietly retries can persist corrupt frames or start a second schema over a bad file.

## Decision

Exactly one task owns the only read-write connection. That task is `DbWriter` in `aftersight-db`. Callers send `WriteCmd` values on a bounded channel (capacity 1024). The capture path uses `try_send`. When the channel is full, the caller receives backpressure, drops that processing work, and increments `frames_dropped_backpressure`. It does not block. API writes may wait, with a timeout.

The writer batches up to 64 frame inserts, or 250 ms, into one transaction. The transaction ends before the task does any I/O that is not SQLite. Each command gets a oneshot reply.

Readers use a separate pool (default 4) opened with `PRAGMA query_only=ON`. Dropping a request future interrupts the query and returns the connection to the pool.

`SQLITE_IOERR`, `SQLITE_CORRUPT`, `SQLITE_FULL`, and `SQLITE_NOTADB` move the writer to a terminal `Faulted` state. Further writes are rejected. The supervisor surfaces the fault. Nothing reopens the database until the user recovers explicitly. A lock file in the data directory, held with `flock`, makes a second daemon fail with `AlreadyRunning`.

## Consequences

- Frame order and FTS updates are single-threaded. Search indexes stay in the same transaction as the insert.
- Capture latency under load shows up as counted drops, not as a stuck OS callback.
- A disk-full or corrupt database stops capture. `aftersight doctor` can run `integrity_check`. It does not delete the database on its own.
- Tests can pause the writer and assert that `try_send` returns immediately.
- Retention and forget run on this same queue, in batches of at most 128 rows, so a cleanup cannot hold the writer across a long delete. The prompt ceiling is 500; 128 is what keeps `InsertFrame` under 50 ms while a batch is in progress.

## Alternatives

- A connection pool that writes from any task. SQLite then serializes writers internally, and our timeouts and fault state become guesses about which connection failed.
- One connection shared by capture and the API with a mutex. The mutex is easy to hold across an await. The actor makes that a compile-time-visible boundary: only the task touches the connection.
- Synchronous writes on the capture thread. That blocks the hot path, which the performance budget and the architecture both forbid.
