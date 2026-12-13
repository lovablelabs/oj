// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Start app's Tailwind sheet is compiled by the server's CSS engine,
//! which boots off the serving gate's path: the first sheet requested finds
//! it ready or spawning, and the first page is not held for it.
//!
//! The app is the Start fixture (see `start_app`), whose `styles/app.css`
//! imports tailwindcss and `@apply`s a utility in `.fixture-heading`.

#[allow(dead_code)]
mod start_app;

use start_app::{app, Server};

#[test]
fn the_first_page_is_served_before_the_tailwind_engine_and_the_sheet_is_compiled_after() {
    let Some(app) = app("sheet-compile") else {
        return;
    };
    let root = &app.0;
    // The phase lines name the engine's boot.
    let dev = Server::oj_dev_with(root, &[("DEBUG", "oj:boot")]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(status, 200, "the page\n{}", dev.output());
    assert!(html.contains("<html"), "{html}");

    let sheet = format!("/@oj-start/fs{}/styles/app.css", root.display());
    let (status, css) = dev.request("GET", &sheet, &[]);
    assert_eq!(status, 200, "the sheet\n{}", dev.output());
    assert!(
        css.contains(".fixture-heading") && !css.contains("@apply"),
        "the sheet was served as written, not compiled by Tailwind:\n{css}\n{}",
        dev.output()
    );
    assert!(
        css.contains("font-weight") || css.contains("--tw-"),
        "the applied utilities are not in the compiled sheet:\n{css}"
    );
    assert!(
        dev.logs("tailwind engine ready"),
        "no phase line for the engine's boot\n{}",
        dev.output()
    );
}
