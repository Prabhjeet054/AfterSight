# ADR 0015: Phase 0 routes, peer token create, and privacy changes

## Status

Accepted.

## Context

The route table already names every Phase 0 path and its scope. The handlers have to return captured data, change capture, and manage tokens without putting a bearer in a URL, a log line, or a plaintext file.

The CLI cannot read `secrets.db` or the keychain. Its only dependencies are `aftersight-core` and `aftersight-api`. `POST /v1/tokens` is an admin route, so a CLI that has no token yet cannot call it with a bearer.

A settings change can remove an exclusion or turn a privacy flag off. Environment variables cannot do that. The API is the place an operator can, and that action has to be explicit.

Frame images are decrypted JPEG. A token that starts many of those at once holds media keys and plaintext longer than a metadata read.

## Decision

Search, timeline, frame metadata, apps, pause, resume, forget, tokens, and settings are the handlers behind the existing route table. Search and frame JSON include `"untrusted": true`. Health does not include captured content. Websocket events are a separate enum of ids, times, and static reasons. A pipeline variant that later carries text does not become a websocket field by itself.

`GET /v1/events` reads the bearer from `Sec-WebSocket-Protocol`. The client must also offer the protocol `aftersight`. The server selects `aftersight` and does not echo the bearer. A query parameter named `token` is `AS-API-400` on every route, and the value is not copied into the error.

On a Unix socket, `POST /v1/tokens` with no `Authorization` header is the local user. The peer uid was already checked at accept, and the socket is mode `0600`. The audit actor is empty. TCP still requires an admin bearer. The exception is this one route. List, delete, settings, and every data route still require a token.

The daemon creates an admin token named `desktop` when `desktop.admin` is missing from the secrets store or the stored bearer does not match an active admin row. The bearer is sealed in `secrets.db`. It is not written to a file beside the database. The token HMAC key is derived before the master key is dropped.

`PATCH /v1/settings` may only make privacy, retention, and capture breadth stricter unless the body sets `confirm_weaken` to true. A confirmed weakening appends an audit row whose target is the field names, not the new values. The file is what the next start loads.

`GET /v1/frames/{id}/image` decrypts through the segment key, refuses a path that escapes the media directory, and allows one in-flight decrypt per token. The response is `image/jpeg` and already carries `Cache-Control: no-store`.

## Consequences

- Any process running as the same user can create a token. That matches the threat model of a mode `0600` socket. A second macOS user is rejected before HTTP.
- A confirmed weaken is durable. The running capture pipeline keeps the settings it started with until the next start. Pause takes effect on the next gate check.
- The desktop token is an admin bearer. The CLI never reads it. Superseded by [ADR 0018](0018-desktop-app.md): the desktop app does not open the secrets store either; it asks the daemon for the bearer over the socket.

## Alternatives

- Put the bearer in the websocket query string. Access logs and crash reports would keep it. The subprotocol header is not the request target.
- Let the CLI open `secrets.db`. That would pull the keychain and the secrets crate into a process whose job is to send HTTP.
- Apply a weaken as soon as the file is written, inside the running screen filter. The filter is built at start. Doing it live is a later change. Saving the file and auditing the field names is the fail-closed step this phase can do.
