// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The generated tree the way Prettier 3 prints it (`printWidth` 80, two
//! spaces, trailing commas, `semi` and `singleQuote` from the generator's
//! config): each statement built as a Prettier document following the
//! printers the tree's syntax reaches (assignments, member chains, call
//! arguments, arrows, objects, interfaces, unions, imports, `declare
//! module`), then printed.

pub mod doc;
mod js;

use crate::config::Config;
use crate::emit::Item;

/// The formatted file: statements separated by one newline, a blank line
/// wherever the generator's joins left one, a final newline.
pub fn render(items: &[Item], config: &Config) -> String {
    let mut out = String::new();
    let mut pending = 0usize;
    let mut first = true;
    for item in items {
        match item {
            Item::Nl(n) => pending += n,
            Item::Stmt(s) => {
                if !first {
                    out.push('\n');
                    if pending >= 2 {
                        out.push('\n');
                    }
                }
                first = false;
                pending = 0;
                out.push_str(&js::print_stmt(s, config));
            }
        }
    }
    if !first {
        out.push('\n');
    }
    out
}
