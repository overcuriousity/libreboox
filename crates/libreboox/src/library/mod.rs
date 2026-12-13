//! The library mirror (phase 3c): books from WebDAV directories in the tablet's cloud library.

pub mod annotate;
pub mod book;
pub mod ink;
pub mod mirror;
pub mod removal;
pub mod writeback;

pub use mirror::{Mirror, PassReport, pass, run};
