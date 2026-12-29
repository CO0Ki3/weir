//! Weir finds slow SQL queries before they are deployed.
//!
//! `catalog` reads the schema, `chunk` splits a script into
//! statements, `lower` turns statements into the logical plan in `plan`,
//! `facts` derives keys and functional dependencies, `access` finds usable indexes,
//! `analyze` reports diagnostics, `diff` compares them across two schemas, and
//! `ignore` holds those that people know not to matter. `suggest` finds indexes
//! that solve one, and `redundant` those that nothing needs. `breaks` finds queries of the running version that a new schema
//! rejects, and `migration` what a schema change does to users of a table. `shape` tells the statements of a log apart quickly.

pub mod access;
pub mod analyze;
pub mod breaks;
pub mod catalog;
pub mod changelog;
pub mod chunk;
pub mod collect;
pub mod diff;
pub mod facts;
pub mod ignore;
pub mod liquibase;
pub mod lower;
pub mod map;
pub mod migration;
pub mod mybatis;
pub mod origin;
pub mod plan;
pub mod postgres;
pub mod print;
pub mod redundant;
pub mod replay;
pub mod rules;
pub mod shape;
pub mod suggest;
mod words;
