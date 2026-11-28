# ADR 0001: License

## Status

Accepted. Placeholder. Revisit before any public release.

## Context

The repository needs a license so contributors know the terms they are offering
code under, and so dependency policy can name an allowed license later. Phase 0
is a private, local-first product. The public-release license is a separate
decision and should not be rushed just to fill in `Cargo.toml`.

Aftersight is specified in this repository. Other screen-memory products,
including screenpipe, are source-available. Their terms do not grant the right
to copy their implementation into this tree, and doing so would mix a
clean-room design with someone else's code.

## Decision

License the project under the Apache License, Version 2.0, for now.

This is a placeholder. It is not the final product-license decision. Changing it
requires a later ADR, written before a public release.

No code may be copied from source-available projects such as screenpipe.
Aftersight is clean-room only. Behavior is written from the architecture and
the prompts in this repository. Do not transcribe, translate, or adapt another
project's source while implementing a crate.

## Consequences

- Contributors grant the copyright and patent terms in Apache-2.0.
- A later `cargo-deny` allowlist can include Apache-2.0 with the other
  permissive licenses Phase 0 accepts.
- A license change touches every crate's metadata and needs contributor
  agreement.
- A snippet copied from a source-available project is a defect, whatever its
  size, and has to be removed and rewritten.

## Alternatives

- MIT only. Shorter text, and no patent grant. Apache-2.0 is the more
  conservative placeholder for a project that will ship cryptographic code.
- All rights reserved, with no grant. Matches a closed product, and it is
  premature before the public-release decision.
- Forking a source-available screen recorder and keeping its license. Rejected.
  Phase 0 is a clean-room implementation with its own threat model.
