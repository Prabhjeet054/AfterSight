# ADR 0014: API token lookup and peer rejection

## Status

Accepted.

## Context

The local API stores only an HMAC of each bearer token. A lookup that scans every token and compares HMACs would make authentication time depend on how many tokens exist, and a missing row could return before the compare. The schema's token id is the primary key. The bearer string has to carry that id or the server cannot load one row.

TCP is optional and bound to `127.0.0.1` only. Settings have a port, not a bind address, so `0.0.0.0` and `::` are not representable. The Unix socket is the default. Other local users must fail before the server reads an HTTP request.

Audit rows are appended by the single database writer, which already holds the audit key. Computing the chain outside that task would let two requests fork `prev_hmac`.

## Decision

A bearer credential is `as_<scope>_<id>_<base64url of 32 random bytes>`. `<id>` is the `api_tokens` row id and is the lookup prefix. The parser takes the scope and the id from the first two underscores after `as_`, and treats the remainder as the secret, because base64url includes `_`. The stored value is `HMAC-SHA256(token_hmac_key, credential)` and is compared with `subtle` in constant time. A missing, malformed, or revoked credential gets the same `AS-API-401` body. The database is consulted and a MAC is computed for a malformed credential as well, so those failures do not return before the compare.

`read` may call read routes. `control` may call read and control routes. `admin` may call all three. The route table in `aftersight-api` is the only place a route's scope, timeout, and audit action are declared.

The socket is created with umask `0177`, then checked to be mode `0600`. (P2-08: `chmod 0600` right after the bind replaces the umask, which is process-wide and gave directories other threads created meanwhile no search bit; the `0700` parent keeps other users out until the chmod.) On accept, `peer_cred` (the macOS `LOCAL_PEERCRED` / `getpeereid` path inside the standard library) must match this process's effective uid. Any other uid, or a failed credential lookup, drops the connection before HTTP.

The writer command `append_chained_audit` reads the previous HMAC and writes the next one on the writer connection. The MAC covers the previous HMAC, the timestamp, the actor token id, the action, the target, and the result. `verify_audit_chain` reports the id of the first row that does not match.

## Consequences

- Creating a token inserts a row, formats the credential with the new id, then replaces the placeholder HMAC. A crash between those steps leaves a token that matches no credential.
- Higher scopes include lower ones. A read token that calls pause receives `AS-API-403`, which is distinct from `AS-API-401`.
- TCP still requires a token. The peer-uid check is the Unix-socket control. A second macOS user is rejected by mode `0600` and by the uid check; confirming that with `sudo -u` is a manual test.
- IPv6 is not a bind address, including `::1`.

## Alternatives

- HMAC the 32 secret bytes only, and keep the id outside the MAC. A captured secret could be replayed under another id if a row were rewritten. The MAC covers the whole credential.
- Scan every token. Authentication time would grow with the table, which is the timing leak the constant-time compare is there to avoid.
- Put the peer check in `unsafe` in this crate. The standard library already performs `LOCAL_PEERCRED`. This crate stays `forbid(unsafe_code)`.
