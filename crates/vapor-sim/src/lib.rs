//! Deterministic Simulation Testing (DST) engine for Vapor.
//!
//! Inspired by TigerBeetle and FoundationDB, `vapor-sim` drives `vapor-core`'s
//! `PoolLedger` and `InPlaceRotation` together with `vapor-vt`'s `VtScreen` and
//! classifiers across a multi-host virtual mesh under seeded fault injection.

pub mod clock;
pub mod faults;
pub mod world;

pub use clock::SimClock;
pub use faults::{FaultConfig, FaultInjector};
pub use world::{SimReport, SimWorld, run_seed, write_trace_jsonl};
