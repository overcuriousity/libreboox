//! The library mirror (phase 3c): books from WebDAV directories in the tablet's cloud library.

pub mod book;
pub mod mirror;

pub use mirror::{Mirror, PassReport, pass, run};
