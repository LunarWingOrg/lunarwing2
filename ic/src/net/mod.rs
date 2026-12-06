//! Network-layer helpers shared across subsystems.
//!
//! Currently the outbound TLS KEX policy and its algorithm-only telemetry
//! (WI#1051), which several client families share so the policy scale and log
//! shape cannot drift per call site.

pub mod tls_kex;
