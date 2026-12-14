// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An extensionless relative import probes `resolve.extensions` in the
//! config's order, as Vite's tryFsResolve does, so a platform variant wins
//! over the plain file beside it: `./theme` with `[".web.js", ".js"]` is
//! `theme.web.js` even with a `theme.js` next to it.

use crate::{App, INDEX_HTML};

#[tokio::test(flavor = "multi_thread")]
async fn relative_import_probes_resolve_extensions_in_order() {
    let app = App::new(&[
        ("package.json", r#"{"name":"ext-order","version":"1.0.0"}"#),
        (
            "vite.config.js",
            "export default { resolve: { extensions: [\".web.js\", \".js\"] } };\n",
        ),
        (
            "src/main.js",
            "import { platform } from \"./theme\";\nwindow.__PLATFORM = platform;\n",
        ),
        ("src/theme.js", "export const platform = \"native\";\n"),
        ("src/theme.web.js", "export const platform = \"web\";\n"),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    server.text("/").await;

    let main = server.text("/src/main.js").await;
    assert!(
        main.contains("/src/theme.web.js"),
        "the first listed extension wins over a sibling .js:\n{main}"
    );
}
