//! Windows counterpart of `midulive-platform`.
//!
//! Exposes the same module and function names the app uses on macOS, so shared
//! code calls `platform::process::…` on both systems. Everything `unsafe` lives
//! in this crate.

pub mod aac;
pub mod camera;
pub mod capture;
pub mod cg;
pub mod crash;
pub mod cv;
pub mod d3d;
pub mod fs;
pub mod input;
pub mod iokit;
pub mod locale;
pub mod media;
pub mod mf;
pub mod ml;
pub mod process;
pub mod text;
pub mod wasapi;
pub mod web;
pub mod wic;
