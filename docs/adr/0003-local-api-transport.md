# ADR 0003: Local API transport

## Status

Accepted.

## Context

The CLI, the MCP server, and the desktop app all read captured history through a local API. Anything that can open that API can read the user's screen history. Browsers on the same machine can open TCP ports on `127.0.0.1`. A malicious page can use DNS rebinding so a name the page controls resolves to loopback, then issue requests whose Host header is still the attacker's name. Loopback TCP is also reachable by other local accounts on macOS.

The API always requires a bearer token. Transport choice decides whether a browser can attempt the request at all, and whether we can prove the caller is the same uid as the daemon.

## Decision

The default listener is a Unix domain socket at `<data_dir>/run/aftersight.sock`. The socket is created mode `0600`. The parent directory is `0700`. On accept, the daemon reads the peer uid and rejects any peer that is not the daemon's user.

TCP is off unless the user enables it. When it is on, it binds `127.0.0.1` and that address only. It refuses `0.0.0.0`, a non-loopback address, and IPv6 unspecified. Every TCP request must carry a Host header of exactly `127.0.0.1:<port>` or `localhost:<port>`. Anything else is rejected with status 421.

Authentication applies on both transports. `GET /v1/ping` is the only unauthenticated route, and it returns no captured data. TCP requests with a foreign `Origin` are rejected. No permissive CORS headers are sent. Request bodies must be `application/json`. There is no setting that disables authentication.

The desktop webview does not hold the token and does not call TCP. Rust commands in the Tauri process call the daemon over the Unix socket.

## Consequences

- A browser cannot connect to the default listener. DNS rebinding and form posts to localhost do not reach a socket they cannot open.
- Enabling TCP is an explicit choice. The Host check is mandatory in that mode, not a recommended header.
- Other local users fail the socket mode and the peer-uid check. They still cannot use TCP unless they possess a bearer token.
- Clients that are not written in Rust use the Unix socket or, if a user has enabled it, TCP with a token and a legal Host.
- Tests for this decision live with the API server: bad Host, foreign Origin, non-JSON content type, non-loopback bind, socket mode `0600`, and a mismatched peer uid.

## Alternatives

- TCP on `127.0.0.1` as the only transport. Simpler for clients, and reachable by every browser and every local account. Rejected as the default.
- TCP with authentication and no Host check. A rebound DNS name still arrives as a request the browser is allowed to send. The Host check is the control that makes rebinding fail.
- A world-accessible socket in `/tmp`. Any local user could connect. The socket lives under the data directory and is mode `0600`.
