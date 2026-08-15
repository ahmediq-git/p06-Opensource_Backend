//! CouchDB backend.

pub mod client;
pub mod store;

pub use client::{ChangeEvent, CouchClient, CouchConfig, FindRequest, FindResponse};
pub use store::CouchStore;
