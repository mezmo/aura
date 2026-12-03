//! Runs outside plugins as processes that speak the `aura.plugin` gRPC contract
//! (`aura-plugin-proto`, whose `SPEC.md` and `spec/` hold the rules). Each
//! `grpc` entry has one process, serving the host services on its `host.sock`
//! and calling the plugin's on `plugin.sock`. An entry that sets `command` starts the
//! process itself with the sockets in a private directory. One that sets
//! `connect` reaches a process something else runs, such as a Kubernetes
//! native sidecar container, through the sockets in that directory, and
//! learns the process has gone when its connection breaks.
//!
//! The `test-support` feature adds `GrpcPlugin::with_test_overrides`, and the
//! host calls `aura.plugin.testing.v1` only for an entry a test hands
//! overrides.

mod backlog;
mod backoff;
mod calls;
mod client;
mod convert;
mod entry;
#[cfg(test)]
mod fixtures;
mod follower;
mod handles;
mod handshake;
mod host;
mod in_flight;
mod limits;
mod log;
mod plugin;
mod process;
mod respond;
mod scope;
mod settings;
mod span;
mod supervisor;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

#[cfg(feature = "test-support")]
pub use aura_plugin_proto::testing::v1::{Overrides, Redirect, RequestTrap, TlsRoot};
pub use plugin::{GrpcPlugin, NAME};
