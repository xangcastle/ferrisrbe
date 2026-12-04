//! FerrisRBE: a Remote Execution API server for Bazel.
//!
//! The crate provides the REAPI services (CAS, Action Cache, ByteStream,
//! Execution, Remote Asset), the Build Event Service with its web UI and
//! MCP endpoint, the pull-through download proxy, and the worker runtime.

pub mod server;
