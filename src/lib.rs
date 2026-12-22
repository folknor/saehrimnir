//! Library surface for `saehrimnir`.
//!
//! Everything lives here, the process entry included ([`run::run`];
//! `main.rs` only calls it), so integration tests can drive the router
//! via [`web::Router::oneshot`] without binding a port, and a
//! consumer depending on this crate can build the binary itself (Cargo
//! builds only a dependency's library; `main.rs` is a one-line call).
//!
//! Module map for the core and cross-cutting layer:
//!
//! - [`run`]: process entry. Parses argv ([`cli`]), loads the scenario,
//!   binds every listener from one table in readiness-sentinel order,
//!   writes the sentinel and serves until SIGTERM / SIGINT with a
//!   one-second graceful budget. `--listeners` drops entries from that
//!   table (JMAP always stays).
//! - [`fixture`]: canonical types, validation, change logs. [`scenario`]
//!   pairs a loaded fixture with the optional [`lua`] dispatcher;
//!   [`shared`] holds the process handles and the locking contract.
//! - [`web`], [`listener`], [`request_log`], [`latency`], [`announce`],
//!   [`oauth`], [`push`], [`test_admin`]: the cross-protocol plumbing
//!   every listener shares.
//! - [`discovery`], [`downloads`]: unauthenticated routes on the JMAP
//!   listener. [`mime`], [`timeutil`], [`templates`]: shared helpers.
//!
//! Per-protocol wire contracts live in `docs/protocols/`.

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
pub mod web;
mod windows_zones;
