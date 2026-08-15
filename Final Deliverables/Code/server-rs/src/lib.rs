//! EZBase server, Rust/CouchDB port of the Bun/Hono/NeDB original.
//!
//! The HTTP contract is reproduced exactly -- same paths, same request and
//! response shapes, same status codes -- so the published `ezbase-ts` SDK and
//! the existing admin UI work against this server unmodified.

pub mod api;
pub mod auth;
pub mod couchdb;
pub mod config;
pub mod error;
pub mod files;
pub mod jobs;
pub mod mailer;
pub mod middleware;
pub mod migrate;
pub mod query;
pub mod realtime;
pub mod rules;
pub mod state;
pub mod store;
