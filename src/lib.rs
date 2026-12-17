//! Library surface for `saehrimnir`.
//!
//! Everything lives here, the process entry included ([`run::run`];
//! `main.rs` only calls it), so integration tests can drive the router
//! via `tower::ServiceExt::oneshot` without binding a port, and a
//! consumer depending on this crate can build the binary itself.

// `unwrap_used` is denied at the crate level for production safety, but
// in test code panicking is the assertion mechanism - keep it
// idiomatic.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod addr_spec;
pub mod announce;
pub mod b64;
pub mod caldav;
pub mod carddav;
pub mod cli;
pub mod cloud;
mod collation;
pub mod connection_id;
mod dav;
pub mod delta_rounds;
pub mod discovery;
pub mod downloads;
pub mod ews;
pub mod fixture;
pub mod gcal;
pub mod gmail;
pub mod graph;
pub mod imap;
pub mod jmap;
pub mod jmap_calendar;
pub mod jmap_contacts;
mod jmap_filter;
pub mod jmap_headers;
pub mod jmap_identity;
pub mod jmap_limits;
pub mod jmap_principals;
mod jmap_query;
pub mod jmap_scope;
pub mod jmap_submission;
pub mod latency;
pub mod listener;
pub mod lua;
mod mailbox_tree;
pub mod mime;
pub mod oauth;
pub mod open_fault;
pub mod people;
pub mod push;
pub mod recurrence;
pub mod request_log;
pub mod routes;
pub mod run;
pub mod scenario;
pub mod sending_identity;
pub mod sentinel;
pub mod shared;
pub mod shutdown;
pub mod smtp;
pub mod smtp_path;
pub mod smtp_spool;
pub mod templates;
pub mod test_admin;
pub mod timeutil;
pub mod tls;
mod windows_zones;
