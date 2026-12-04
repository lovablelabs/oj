// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj's stylesheet pipeline: lightningcss for CSS (modules, lowering, url
//! rebasing), grass for Sass, and postcss-import style `@import` inlining,
//! each resolving specifiers the way Vite does.

mod chunk;
mod compile;
mod generic_names;
mod imports;
mod lightning;
mod modules;
mod path;
mod rebase;
mod resolve;
mod sass;
mod scope;
mod targets;

pub use chunk::{finalize_chunk_css, hoist_at_rules};
pub use compile::{
    compile_css, compile_css_dev, compile_css_for_build, compile_css_rebased,
    compile_css_rebased_with_map, compile_css_with, compile_css_with_scope_source,
    compile_scoped_css_dev, compile_scoped_css_for_build, compile_scoped_css_with, minify_css,
    scope_css_module, scope_css_module_opts, CssOutput,
};
pub use imports::{
    inline_imports, inline_imports_collecting, inline_imports_preprocessing,
    inline_imports_tracing, inline_imports_with, resolve_css_import, resolve_css_import_tracing,
    resolve_css_import_with,
};
pub use lightning::LightningOptions;
pub use modules::{css_modules_esm, is_css_module};
pub use path::{node_modules_load_paths, normalize};
pub use rebase::{rewrite_css_asset_urls, rewrite_css_image_set, rewrite_style_attribute_dev};
pub use resolve::{CssModulesOptions, CssResolve, CssResolveConfig, Missing};
pub use sass::{
    compile_sass, compile_sass_collecting, compile_sass_opts, compile_sass_tracing,
    compile_sass_with, is_sass, SassOptions,
};
pub use targets::browser_targets;
#[cfg(not(target_arch = "wasm32"))]
pub use {compile::process_for_browserslist, targets::browserslist_targets};
