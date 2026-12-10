//! Runtime for compiled MicroTS views.
//!
//! A MicroTS view is compiled ahead of time into View IR and linked into a
//! [`Program`]: names become slot indices, struct fields become positions, and
//! every value slot keeps its [`Type`] so callers can convert their own data
//! into [`Value`]s. A program travels as a BVIR file ([`format`]) and runs in a
//! [`Document`], which owns the PocketJS UI tree for one view.

#![no_std]

extern crate alloc;

#[cfg(feature = "compiler")]
pub mod compiler;
mod document;
pub mod format;
mod program;
mod scroll;
mod value;
mod view;

pub use document::{Document, DocumentAssets, DocumentError, ViewEvent};
pub use microts::pocketjs_core::text::SharedBytes;
pub use microts::{NodeId, Ui, pocketjs_core};
pub use program::{
    BinaryOp, Branch, Cast, Element, Expr, ForEach, Handler, Layout, MAX_NODES, Node, Program,
    Slot, TextPart,
};
pub use value::{Key, StructType, Type, Value, ValueError};
