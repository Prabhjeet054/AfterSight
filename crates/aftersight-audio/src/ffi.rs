//! The only place in this crate where unsafe code may appear: bindings to
//! native audio libraries. Every unsafe block needs a `SAFETY` comment.
//! Empty until a binding lands.

#![deny(unsafe_op_in_unsafe_fn)]
