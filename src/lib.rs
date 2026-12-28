//! Weir finds slow SQL queries before they are deployed.
//!
//! `catalog` reads the schema, `mysql` lowers MySQL statements into the logical plan in `plan`,
//! `facts` derives keys and functional dependencies, and `analyze` reports diagnostics.

pub mod analyze;
pub mod catalog;
pub mod facts;
pub mod mysql;
pub mod plan;
pub mod print;
