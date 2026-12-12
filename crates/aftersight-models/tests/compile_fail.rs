//! `VerifiedModelPath` cannot be made outside `aftersight-models`: not by a
//! struct literal, a constructor, a conversion, `Default`, or deserializing.
//! Each file in `tests/ui` must fail to compile with the error in its
//! `.stderr` file. Regenerate with `TRYBUILD=overwrite` and review the diff.

#[test]
fn verified_model_path_cannot_be_built_outside_the_crate() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
}
