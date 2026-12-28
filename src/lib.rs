//! Weir finds slow SQL queries before they are deployed.
//!
//! `catalog` reads the schema, `mysql` lowers MySQL statements into the logical plan in `plan`,
//! `facts` derives keys and functional dependencies, `access` finds usable indexes,
//! `analyze` reports diagnostics, and `diff` compares them across two schemas.

pub mod access;
pub mod analyze;
pub mod catalog;
pub mod collect;
pub mod diff;
pub mod facts;
pub mod map;
pub mod mysql;
pub mod plan;
pub mod print;
pub mod rules;
