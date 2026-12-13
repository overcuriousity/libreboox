//! The tablet's cloud library (phase 3c): books uploaded in the web app and books from WebDAV
//! directories (the mirror), the books catalog, and removing books.

pub mod book;
pub mod catalog;
pub mod mirror;
pub mod removal;
pub mod tablet_books;
pub mod upload;

pub use mirror::{Mirror, PassReport, pass, run};
