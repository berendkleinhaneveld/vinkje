//! Vinkje's sync engine.
//!
//! The engine compares three trees per sync folder: the local tree, the
//! remote tree, and the tree as it was after the last successful sync. The
//! [`reconcile`] module turns that comparison into a plan without doing any
//! I/O, and the [`engine`] carries the plan out against a
//! [`Backend`](vinkje_backend::Backend) and a [`LocalStore`](store::LocalStore).

pub mod db;
pub mod engine;
pub mod ignore;
pub mod memstore;
pub mod path;
pub mod reconcile;
pub mod store;

pub use db::Db;
pub use engine::{Engine, Error, Options, PassReport, PathState, Selection, TreeNode};
pub use ignore::IgnoreRules;
pub use store::{LocalEntry, LocalStore, LocalTree, StoreCaps};
