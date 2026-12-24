/*!
 * Public entry point of `kalita-core`: pure state machine, journal records,
 * context unloading planner, and port contracts for the other crates.
 */
pub mod machine;
pub mod plan;
pub mod ports;
pub mod record;

pub use machine::*;
pub use plan::{Piece, Plan, Price, plan};
pub use record::*;
