//! The library mirror (phase 3c): books from WebDAV directories in the tablet's cloud library.

pub mod book;
pub mod mirror;
pub mod removal;

pub use mirror::{Mirror, PassReport, pass, run};
