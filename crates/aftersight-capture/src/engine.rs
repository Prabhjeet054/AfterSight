//! Portable halves of the OS capture backends: the screen engine (timeout,
//! wedge count, monitor choice) and the trigger engine (debounce, idle,
//! lock and sleep holds). The OS crates supply the platform calls.

pub mod screen;
pub mod trigger;
