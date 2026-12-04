// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj's config: the `oj.config.*` / Vite config loader and the typed
//! accessors the dev server and build read it through.

mod build;
mod css;
mod js_regex;
mod jsx;
mod load;
mod optimize;
mod package;
mod resolve;
mod schema;
mod server;
mod ssr;
mod start;

pub use build::{
    assets_dir_path, build_assets_dir, build_chunk_size_warning_limit, build_css_minify,
    build_css_targets, build_css_targets_opt, build_inputs, build_manifest_name, build_minifier,
    build_minify, build_out_dir, build_report_compressed_size, build_sourcemap, build_ssr_entries,
    build_ssr_entry, build_targets, build_targets_opt, environment_build_bool,
    environment_build_minify, environment_build_sourcemap, environment_build_targets_opt,
    environment_css_code_split, environment_css_minify, environment_css_targets,
    environment_css_targets_opt, environment_empty_out_dir, environment_manifest_name,
    json_options, module_preload_links, module_preload_polyfill, render_built_url_fn,
    resolve_build_input, rolldown_options, ssr_emit_assets, ssr_manifest_name, JsonOptions,
    JsonStringify, Minifier, Sourcemap, BASELINE_WIDELY_AVAILABLE, MODULES_TARGET,
};
pub use css::{
    css_additional_data, css_load_paths, css_modules, css_preprocessor_json, CssModulesSettings,
};
pub use js_regex::{inline_flags, js_regex_of};
pub use jsx::{jsx_settings, JsxSettings};
pub use load::{load, load_with, ConfigError};
pub use optimize::{
    optimize_deps_bundler_options, optimize_deps_force, optimize_deps_lists,
    optimize_deps_needs_interop,
};
pub use package::{
    common_directory, js_extension, named_entries, normalized_formats, package_builds,
    package_name_of_specifier, CopyEntry, PackageBuild, PackageExternals, PackagePlatform,
    PackagePlugins, Pattern,
};
pub use resolve::{
    environment_dedupe, environment_extensions, environment_main_fields,
    environment_resolve_conditions, node_server_conditions, node_server_external_conditions,
    reported_conditions, resolve_alias, resolve_conditions, resolve_conditions_for, resolve_dedupe,
    resolve_extensions, resolve_main_fields, resolve_preserve_symlinks, ssr_external_conditions,
    ssr_resolve_main_fields, top_level_alias, user_external_conditions, user_resolve_conditions,
};
pub use schema::*;
pub use server::{
    cache_dir, config_defines, env_dir, env_prefixes, environment_defines, html_csp_nonce,
    manifest_type, nearest_package_dir, nearest_package_type, public_dir, resolve_env_prefix,
    server_fs_deny, server_strict_port, server_warmup_files,
};
pub use ssr::{package_name_of, ssr_externals, ssr_runner_backed, SsrExternals};
pub use start::{start_route_tree, start_routes_dir, StartRouterPaths};
