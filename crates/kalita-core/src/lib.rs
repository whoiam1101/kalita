/*!
 * Public entry point of `kalita-core`: pure state machine, journal records,
 * context unloading planner, terminal sanitizer, and port contracts.
 */
pub mod machine;
pub mod plan;
pub mod ports;
pub mod record;
pub mod sanitize;

pub use machine::*;
pub use plan::{Piece, Plan, Price, plan};
pub use record::*;
