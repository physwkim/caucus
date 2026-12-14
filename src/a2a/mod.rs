//! A2A (Agent2Agent v1.0) tasks — how panels hand work to each other
//! (`docs/design.md` §13).
//!
//! [`model`] is the A2A data model on the wire; [`store`] is the single owner
//! and writer of task state (Invariant I-11).

pub mod model;
pub mod store;
