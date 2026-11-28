# ADR 0010: Retention shreds the segment key before the rows

## Status

Accepted.

## Context

A segment's media key is what makes its screenshots readable. Deleting image files first, or deleting them in the same transaction as the key, leaves a window where a crash still has both the key and the file. A forget that dies halfway must not start over from an empty request, and a capture insert must not wait behind a multi-day delete.

## Decision

Each frame's hour is one segment, `[hour, hour + 1h)`. The writer wraps a random media key under the media root and stores that blob in `segments.wrapped_key`. The plaintext segment key is not kept.

Shredding a segment is four committed steps, in this order:

1. Set `wrapped_key` to NULL and `shredded_at`, then `PRAGMA wal_checkpoint(TRUNCATE)`. The media cannot be opened after this commit.
2. Delete frame rows and FTS entries, at most 128 rows per transaction. Media paths are inserted into `media_deletions` in that same transaction.
3. Unlink those files through `MediaCleanup`. A failure increments `attempts` and the path stays queued. The next retention or process start tries again. Paths that contain `..` or are absolute are refused.
4. Append an audit row (`segment.shred` or `forget`) whose HMAC continues the previous row under the audit key.

The actor runs one of those steps, then takes any queued frame inserts, then the next step. The open hour is not shredded by retention or by the storage cap. The cap uses decimal gigabytes (1_000_000_000 bytes). When usage is over `max_storage_gb`, oldest segments are shredded until usage is at most 90% of the cap, or until only the open hour remains.

`forget` inserts `forget_requests` and commits it before deleting anything. A restart loads the incomplete row and continues. A segment is crypto-shredded only when its start is inside the range and it has no frames outside the range. `forget_last(minutes)` is that range ending at the caller's clock, for 1 to 1440 minutes.

## Consequences

- A crash after step 1 leaves files on disk that cannot be decrypted. The next open finishes the row and file cleanup.
- Capture inserts wait for at most one 128-row transaction, not for the whole retention pass. A 500-row external-content delete held `InsertFrame` past the 50 ms budget.
- A 15-minute forget does not destroy the rest of that hour's media key.
- The audit HMAC is the chain prompt 23 will verify. The payload is the previous HMAC, the timestamp as 8 big-endian bytes, the action, `0xff`, the target, `0xff`, and the result.

## Alternatives

- Delete the file before the key. A crash then leaves a readable screenshot. Rejected.
- One transaction for the key and every row. That holds the writer for the whole delete and can roll the key clear back. Rejected.
- Shred the open hour to meet the storage cap. New frames in that hour would have no key. Rejected.
