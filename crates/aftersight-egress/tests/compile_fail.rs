//! Type-level proof (ADR 0046): outside this crate, an `OutboundBody` with
//! bytes cannot be built from a `String`, bytes, a frame's text or a struct
//! literal, and an `ApprovalToken` cannot be minted at all. An
//! `OutboundPayload` cannot be built but by the outbound pipeline, and becomes
//! a body only inside the broker (ADR 0047). A request's reverse pseudonym
//! map cannot be cloned or used after it is dropped (ADR 0048).

#[test]
fn outbound_bodies_and_approvals_cannot_be_forged() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
}
