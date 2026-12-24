//! The write half of prov's filesystem port.
//!
//! [`prov_graph::fs`] re-exports [`ReadStorage`] — everything the traversal
//! core needs, and nothing that can change a byte. This module re-exports the
//! other half: [`Storage`], the durability vocabulary a backend answers with
//! ([`Capabilities`], [`Durability`], [`SyncGuarantee`]), and the
//! write-temp-then-rename protocol that makes a replacement crash-atomic.
//!
//! Both halves are defined in [`fs_transaction::fs`], one layer below, where
//! the transaction that drives them lives. The two are re-exported by separate
//! crates so that importing `prov-graph` alone cannot get you the ability to
//! change a workspace.

pub use fs_transaction::fs::{
    Capabilities, Durability, InMemoryFs, ReadStorage, StdFs, Storage, SyncGuarantee, memory,
};
