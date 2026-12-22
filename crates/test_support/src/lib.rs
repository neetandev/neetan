//! Helpers for tests.
//!
//! [`allocation`] counts the allocations of a function. [`encoded_state`] changes encoded states.
//! [`fm`] holds register writes of FM chips. [`sound`] makes test tones and measures output samples.

#![warn(missing_docs)]

pub mod allocation;
pub mod encoded_state;
pub mod fm;
pub mod sound;
