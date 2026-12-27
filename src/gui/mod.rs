//! The DataArc window: object tree, query tabs, results. Plain Win32 and GDI.

mod app;
mod draw;
mod editor;
mod grid;
mod tree;
mod win;
mod work;

pub use app::{run, Look};
