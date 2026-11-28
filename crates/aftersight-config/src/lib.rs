//! Typed settings, validation, and secure defaults for Aftersight.
//!
//! # Purpose
//!
//! Load, validate, and save the daemon's settings. Defaults are the private choice,
//! and unknown keys are rejected so a typo cannot silently weaken a control.
//!
//! # Invariants
//!
//! - Defaults exclude password managers and skip private browser windows.
//! - Environment and CLI overrides can only make privacy settings stricter.
//! - There is no setting that turns off API authentication.
//!
//! # Must never
//!
//! - Offer a switch that disables encryption at rest or API authentication.
//! - Accept an environment variable that removes a default exclusion.

#![forbid(unsafe_code)]
