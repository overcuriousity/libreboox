//! Server backup and restore: a database snapshot without sign-in and device credentials, the
//! files the database names, and the Sync Gateway documents, packed into one archive.

pub mod archive;
pub mod gateway_docs;
pub mod restore;
pub mod snapshot;
