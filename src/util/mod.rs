//! Generic utility layer (`util`).
//!
//! Houses domain-agnostic helpers: CLI argument parsing ([`args`]), short unique
//! ID generation ([`id`]), render-mode probing ([`json_mode`]), leveled logging
//! setup ([`logging`]), and the data-directory / SQLite pool plumbing shared by
//! every store ([`db`]).
//!
//! Distinguished from `crate::shared` (which holds the app-wide config, output
//! and error contracts): `util` holds helpers with no module-level policy.

pub mod args;
pub mod datetime;
pub mod db;
pub mod fs_atomic;
pub mod id;
pub mod json_mode;
pub mod logging;
pub mod strings;
