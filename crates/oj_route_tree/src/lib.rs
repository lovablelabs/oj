// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Router's file-based route tree generator
//! (`@tanstack/router-generator`), in Rust: the routes directory is crawled,
//! each route file's `createFileRoute` call is given its id, and the
//! generated tree is written the way the package writes it, formatted as
//! Prettier would format it.
//!
//! What the port does not cover (scaffolding of empty route files, generator
//! plugins, a virtual route config that is not statically evaluable, a route
//! file that parses as TypeScript but not under the TSX grammar, an ignore
//! pattern the regex crate cannot say the same way) comes back as
//! [`Error::Unsupported`], so a caller can fall back to the package.

pub mod config;
mod emit;
mod footer;
mod format;
mod generator;
mod node;
mod paths;
mod physical;
mod transform;
mod virtual_routes;

pub use config::Config;
pub use generator::{Failure, Output, generate};
pub use paths::{AddExtensions, remove_ext};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The port cannot do what the package would; its message says what.
    #[error("{0}")]
    Unsupported(String),
    /// The error the package would report, with its message.
    #[error("{0}")]
    Route(String),
}

pub type Result<T> = std::result::Result<T, Error>;
