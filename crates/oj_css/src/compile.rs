//! The lightningcss compile: parse with recovery, lower to targets, print,
//! then rebase urls, append the source map and build the module exports.

use std::sync::{Arc, RwLock};

use base64::Engine as _;
use lightningcss::css_modules;
use lightningcss::dependencies::DependencyOptions;
use lightningcss::error::{Error as CssError, ParserError};
use lightningcss::printer::PrinterOptions;
use lightningcss::stylesheet::{MinifyOptions, ParserFlags, ParserOptions, StyleSheet};

use crate::lightning::LightningOptions;
use crate::modules::{
    composed_sheet, is_css_module, module_exports, module_is_scoped, prepare_module,
    scoped_name_pattern, ComposedSheet, PreparedModule, ScopedNames,
};
use crate::rebase::{css_base_dir, dev_url_of, rewrite_css_image_set, rewrite_dependencies};
use crate::resolve::CssResolve;
use crate::targets::browser_targets;

#[derive(Debug)]
pub struct CssOutput {
    pub css: String,
    /// A CSS module's class map, in postcss-modules' export order; None for
    /// a plain stylesheet.
    pub exports: Option<Vec<(String, String)>>,
}

/// What a compile does beyond parse-and-print.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Mode {
    pub minify: bool,
    /// Rewrite relative urls to server-absolute ones (dev).
    pub rebase: bool,
    /// Append an inline source map (`css.devSourcemap`).
    pub source_map: bool,
    /// The classes are scoped already ([`scope_css_module`]): compile the
    /// sheet as plain CSS.
    pub scoped: bool,
    /// Leave the sheet's syntax as written, whatever the browser targets:
    /// a build compile of a sheet Vite's own compile pass never hands
    /// lightningcss (see [`compile_css_for_build`]).
    pub skip_lowering: bool,
}

pub fn compile_css(url: &str, source: &str, minify: bool) -> Result<CssOutput, String> {
    let mode = Mode {
        minify,
        ..Mode::default()
    };
    compile_css_depth(url, source, None, mode, &CssResolve::default(), 0)
}

/// The build compile: `build.cssMinify` and `build.cssTarget` from `resolve`.
pub fn compile_css_with(
    url: &str,
    source: &str,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify: resolve.minify,
        ..Mode::default()
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// [`compile_css_with`] for a CSS module whose default names hash
/// `scope_source` rather than `source`: a SugarSS sheet's own text, which
/// PostCSS parses, where `source` is its CSS.
pub fn compile_css_with_scope_source(
    url: &str,
    source: &str,
    scope_source: &str,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify: resolve.minify,
        ..Mode::default()
    };
    compile_css_depth(url, source, Some(scope_source), mode, resolve, 0)
}

/// [`compile_css_with`] for a build, `lowered` saying whether Vite's compile
/// pass runs lightningcss on this sheet: it does under `css.transformer:
/// "lightningcss"`, lowering to its `css.lightningcss.targets` (the baseline
/// browsers by default); under its default transformer, PostCSS, it leaves
/// every sheet as written or as PostCSS printed it. The chunk's
/// final minify ([`crate::finalize_chunk_css`]) lowers to `build.cssTarget`
/// either way, so a sheet Vite lowers once is lowered once here too: a
/// lowering adds to a sheet (a vendor-prefixed copy of a declaration beside
/// the one the sheet carries), and a second one adds another. With
/// `build.cssMinify` off, a sheet Vite's compile leaves alone is emitted as
/// written (or as PostCSS printed it), comments, zero units and all: no
/// lightningcss pass touches it; a lowered one is printed by lightningcss.
pub fn compile_css_for_build(
    url: &str,
    source: &str,
    resolve: &CssResolve<'_>,
    lowered: bool,
) -> Result<CssOutput, String> {
    if !resolve.minify && !lowered {
        return Ok(CssOutput {
            css: source.to_string(),
            exports: None,
        });
    }
    let mode = Mode {
        minify: resolve.minify,
        skip_lowering: resolve.minify && !lowered,
        ..Mode::default()
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// [`compile_scoped_css_with`] for a build; `lowered` as in
/// [`compile_css_for_build`].
pub fn compile_scoped_css_for_build(
    url: &str,
    source: &str,
    resolve: &CssResolve<'_>,
    lowered: bool,
) -> Result<CssOutput, String> {
    if !resolve.minify && !lowered {
        return Ok(CssOutput {
            css: source.to_string(),
            exports: None,
        });
    }
    let mode = Mode {
        minify: resolve.minify,
        scoped: true,
        skip_lowering: resolve.minify && !lowered,
        ..Mode::default()
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// A build compile of a CSS module [`scope_css_module`] already scoped.
pub fn compile_scoped_css_with(
    url: &str,
    source: &str,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify: resolve.minify,
        scoped: true,
        ..Mode::default()
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// What Vite's postcss-modules step leaves of a CSS module for the plugins
/// after vite:css: the classes scoped and the class map built, the sheet
/// otherwise as written (not lowered or minified). `scope_source` is the
/// sheet Vite's PostCSS would get, which the default names hash.
pub fn scope_css_module(
    url: &str,
    source: &str,
    scope_source: &str,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let scoped = module_is_scoped(url, resolve);
    let modules = scoped.then(modules_config);
    let mode = Mode::default();
    let prepared = if scoped {
        prepare_module(source, url, resolve, 0, mode)
    } else {
        PreparedModule::unchanged(source)
    };
    let stylesheet = parse_stylesheet(&prepared.css, url, modules, ParserFlags::empty())?;
    let result = stylesheet
        .to_css(PrinterOptions::default())
        .map_err(|err| format!("css print error in {url}: {err}"))?;
    let (exports, composed) = match result.exports {
        Some(map) => module_exports(map, url, resolve, 0, &result.code, &prepared, mode),
        None => (Vec::new(), Vec::new()),
    };
    Ok(named_by_default(
        CssOutput {
            css: format!("{}{}", composed_sheet(&composed), result.code),
            exports: Some(exports),
        },
        scoped.then(|| ScopedNames::new(scope_source, url, resolve)),
        &prepared.globals,
    ))
}

/// What postcss-modules scopes, as Vite runs it: classes, ids and animation
/// names. Grid lines and container names stay global, and a grid line name
/// never fails a pattern that does not end in `[local]`.
fn modules_config() -> css_modules::Config {
    // lightningcss scopes animation references only with `custom_idents` on;
    // the rename keeps the other custom idents global (see
    // [`ScopedNames::rename`]).
    css_modules::Config {
        pattern: scoped_name_pattern(),
        grid: false,
        container: false,
        ..css_modules::Config::default()
    }
}

/// A module's marked locals renamed in its sheet and class map; a
/// `@keyframes` name in `globals` is left as written.
fn named_by_default(
    out: CssOutput,
    names: Option<ScopedNames<'_>>,
    globals: &std::collections::HashSet<String>,
) -> CssOutput {
    let Some(names) = names else {
        return out;
    };
    CssOutput {
        css: names.rename(&out.css, globals),
        exports: out.exports.map(|exports| {
            exports
                .into_iter()
                .map(|(name, value)| (name, names.rename_value(&value)))
                .collect()
        }),
    }
}

pub fn compile_css_rebased(url: &str, source: &str, minify: bool) -> Result<CssOutput, String> {
    let mode = Mode {
        minify,
        rebase: true,
        source_map: false,
        scoped: false,
        skip_lowering: false,
    };
    compile_css_depth(url, source, None, mode, &CssResolve::default(), 0)
}

/// `compile_css_rebased` plus an inline source map back to `url`.
pub fn compile_css_rebased_with_map(
    url: &str,
    source: &str,
    minify: bool,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify,
        rebase: true,
        source_map: true,
        scoped: false,
        skip_lowering: false,
    };
    compile_css_depth(url, source, None, mode, &CssResolve::default(), 0)
}

/// The dev-server compile: urls rebased to server-absolute ones, aliased ones
/// to the url of the file they name, as Vite's url rewriter does.
pub fn compile_css_dev(
    url: &str,
    source: &str,
    source_map: bool,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify: false,
        rebase: true,
        source_map,
        scoped: false,
        skip_lowering: false,
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// [`compile_css_dev`] for a CSS module [`scope_css_module`] already scoped.
pub fn compile_scoped_css_dev(
    url: &str,
    source: &str,
    source_map: bool,
    resolve: &CssResolve<'_>,
) -> Result<CssOutput, String> {
    let mode = Mode {
        minify: false,
        rebase: true,
        source_map,
        scoped: true,
        skip_lowering: false,
    };
    compile_css_depth(url, source, None, mode, resolve, 0)
}

/// Parse with error recovery: like Vite's postcss pipeline, a legacy hack
/// (`*zoom: 1`, IE `filter: progid:...`) or a stray invalid rule is dropped
/// with a warning instead of failing the file.
fn parse_stylesheet<'i>(
    source: &'i str,
    filename: &str,
    css_modules: Option<css_modules::Config>,
    flags: ParserFlags,
) -> Result<StyleSheet<'i>, String> {
    let warnings = Arc::new(RwLock::new(Vec::new()));
    let options = ParserOptions {
        filename: filename.to_string(),
        css_modules,
        flags,
        error_recovery: true,
        warnings: Some(Arc::clone(&warnings)),
        ..ParserOptions::default()
    };
    let sheet = StyleSheet::parse(source, options)
        .map_err(|err| format!("css parse error in {filename}: {err}"))?;
    report_warnings(filename, &warnings);
    Ok(sheet)
}

/// Recovered errors, printed like PostCSS plugin warnings.
fn report_warnings(name: &str, warnings: &RwLock<Vec<CssError<ParserError<'_>>>>) {
    const SHOWN: usize = 5;
    let Ok(list) = warnings.read() else {
        return;
    };
    for w in list.iter().take(SHOWN) {
        eprintln!("oj: css warning in {name}: {w}");
    }
    if list.len() > SHOWN {
        eprintln!("oj: css warning in {name}: {} more", list.len() - SHOWN);
    }
}

/// `scope_source`: the sheet the default module names hash, when it is not
/// `source` (see [`scope_css_module`]).
pub(crate) fn compile_css_depth(
    url: &str,
    source: &str,
    scope_source: Option<&str>,
    mode: Mode,
    resolve: &CssResolve<'_>,
    depth: u8,
) -> Result<CssOutput, String> {
    let (mut out, composed) = compile_css_parts(url, source, scope_source, mode, resolve, depth)?;
    if !composed.is_empty() {
        out.css = format!("{}{}", composed_sheet(&composed), out.css);
    }
    Ok(out)
}

/// [`compile_css_depth`] with the sheets of the files a module's `composes`
/// name apart from its own (postcss-modules prepends them): a module
/// composing from this one writes each file once.
pub(crate) fn compile_css_parts(
    url: &str,
    source: &str,
    scope_source: Option<&str>,
    mode: Mode,
    resolve: &CssResolve<'_>,
    depth: u8,
) -> Result<(CssOutput, Vec<ComposedSheet>), String> {
    let is_module_file = is_css_module(url) && !mode.scoped;
    let scoped = is_module_file && module_is_scoped(url, resolve);
    let modules = scoped.then(modules_config);
    let names = scoped.then(|| ScopedNames::new(scope_source.unwrap_or(source), url, resolve));
    // The values and keyframes pre-pass; the default names still hash and
    // look lines up in the source as written.
    let prepared = if scoped {
        prepare_module(source, url, resolve, depth, mode)
    } else {
        PreparedModule::unchanged(source)
    };
    // `css.lightningcss` belongs to the build minify (Vite's minifyCSS), the
    // only lightningcss pass Vite runs under its default transformer.
    let lightning = mode.minify.then_some(resolve.lightning);
    let flags = lightning.map_or(ParserFlags::empty(), |l| l.parser_flags());
    let mut stylesheet = parse_stylesheet(&prepared.css, url, modules, flags)?;

    // Vite lowers to `build.cssTarget` only in its build minify (minifyCSS),
    // so an unminified build compile keeps the sheet's syntax. No targets (dev)
    // still means the baseline.
    let targets = if mode.skip_lowering {
        lightningcss::targets::Targets::default()
    } else if mode.minify || resolve.targets.is_empty() {
        browser_targets(resolve.targets)
    } else {
        lightningcss::targets::Targets::default()
    };
    let targets = lightning.map_or(targets, |l| l.targets(targets));
    stylesheet
        .minify(MinifyOptions {
            targets,
            unused_symbols: lightning.map(|l| l.unused_symbols()).unwrap_or_default(),
        })
        .map_err(|err| format!("css transform error in {url}: {err}"))?;

    let base = if mode.rebase { css_base_dir(url) } else { None };
    let mut sm = parcel_sourcemap::SourceMap::new("");
    if mode.source_map {
        let idx = sm.add_source(url);
        let _ = sm.set_source_content(idx as usize, source);
    }
    let result = stylesheet
        .to_css(PrinterOptions {
            minify: mode.minify,
            targets,
            pseudo_classes: lightning.and_then(|l| l.pseudo_classes()),
            analyze_dependencies: base.as_ref().map(|_| DependencyOptions::default()),
            source_map: mode.source_map.then_some(&mut sm),
            ..PrinterOptions::default()
        })
        .map_err(|err| format!("css print error in {url}: {err}"))?;

    let mut css = match (base, result.dependencies) {
        (Some(base), Some(deps)) => {
            let css =
                rewrite_dependencies(result.code, deps, |spec| dev_url_of(&spec, &base, resolve));
            // lightningcss prints an `image-set()` candidate as a bare string,
            // which Vite's url rewrite wraps in `url()`; the urls are final.
            if css.contains("image-set(") {
                rewrite_css_image_set(&css, &|url| Some(url.to_string()))
            } else {
                css
            }
        }
        _ => result.code,
    };
    // The marked sheet, which the class map's order and contents follow.
    let mut marked = None;
    if let Some(names) = &names {
        let renamed = names.rename(&css, &prepared.globals);
        marked = Some(std::mem::replace(&mut css, renamed));
    }
    if mode.source_map {
        // `sourceRoot: "/"` makes devtools resolve `src/app.css` to the served url.
        let json = sm
            .to_json(Some("/"))
            .map_err(|err| format!("css sourcemap error in {url}: {err}"))?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json);
        css.push_str(&format!(
            "\n/*# sourceMappingURL=data:application/json;base64,{encoded} */\n"
        ));
    }

    let mut composed = Vec::new();
    let exports = match result.exports {
        Some(map) => {
            let (pairs, sheets) = module_exports(
                map,
                url,
                resolve,
                depth,
                marked.as_deref().unwrap_or(""),
                &prepared,
                mode,
            );
            composed = sheets;
            Some(
                pairs
                    .into_iter()
                    .map(|(name, value)| match &names {
                        Some(names) => (name, names.rename_value(&value)),
                        None => (name, value),
                    })
                    .collect(),
            )
        }
        // A module compiled in global mode still exports an (empty) map.
        None if is_module_file => Some(Vec::new()),
        None => None,
    };
    Ok((CssOutput { css, exports }, composed))
}

#[cfg(not(target_arch = "wasm32"))]
/// `@stylexjs/unplugin`'s pass over its assembled sheet: lightningcss's
/// `transform({ targets: browserslistToTargets(browserslist()),
/// ...lightningcssOptions, code })`. The app's browserslist (see
/// [`crate::browserslist_targets`]) unless the options name `targets`, then
/// their `include`/`exclude`, `drafts`, `nonStandard`, `pseudoClasses`,
/// `unusedSymbols` and `minify` (unminified by default).
pub fn process_for_browserslist(
    filename: &str,
    source: &str,
    root: &std::path::Path,
    env: &str,
    lightningcss_options: &serde_json::Value,
) -> Result<String, String> {
    let browsers = match lightningcss_options.get("targets") {
        Some(targets) if targets.is_object() => crate::targets::browsers_from_json(targets),
        _ => crate::targets::browserslist_targets(root, env)?.browsers,
    };
    let lightning = LightningOptions::from_json(lightningcss_options);
    let targets = lightning.targets(lightningcss::targets::Targets {
        browsers,
        ..lightningcss::targets::Targets::default()
    });
    let mut stylesheet = parse_stylesheet(source, filename, None, lightning.parser_flags())?;
    stylesheet
        .minify(MinifyOptions {
            targets,
            unused_symbols: lightning.unused_symbols(),
        })
        .map_err(|err| format!("css error in {filename}: {err}"))?;
    let result = stylesheet
        .to_css(PrinterOptions {
            minify: lightningcss_options
                .get("minify")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            targets,
            pseudo_classes: lightning.pseudo_classes(),
            ..PrinterOptions::default()
        })
        .map_err(|err| format!("css print error in {filename}: {err}"))?;
    Ok(result.code)
}

/// Vite's build `minifyCSS` (lightningcss, the default `build.cssMinify`):
/// a finished sheet minified for `build.cssTarget` under `css.lightningcss`,
/// nothing else rewritten.
pub fn minify_css(
    filename: &str,
    source: &str,
    targets: &[String],
    lightning: &LightningOptions,
) -> Result<String, String> {
    let mut stylesheet = parse_stylesheet(source, filename, None, lightning.parser_flags())?;
    let targets = lightning.targets(browser_targets(targets));
    stylesheet
        .minify(MinifyOptions {
            targets,
            unused_symbols: lightning.unused_symbols(),
        })
        .map_err(|err| format!("css minify error in {filename}: {err}"))?;
    let result = stylesheet
        .to_css(PrinterOptions {
            minify: true,
            targets,
            pseudo_classes: lightning.pseudo_classes(),
            ..PrinterOptions::default()
        })
        .map_err(|err| format!("css print error in {filename}: {err}"))?;
    Ok(result.code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use std::path::Path;

    #[test]
    fn minify_css_minifies_for_the_css_target() {
        let src = ".a {\n  .b { color: #ff0000 }\n}\n";
        let none = LightningOptions::default();
        assert_eq!(
            minify_css("x.css", src, &[], &none).unwrap(),
            ".a .b{color:red}"
        );
        let modern = ["chrome120".to_string()];
        assert_eq!(
            minify_css("x.css", src, &modern, &none).unwrap(),
            ".a{& .b{color:red}}"
        );
    }

    /// Vite's minifyCSS spreads `css.lightningcss` into the transform.
    #[test]
    fn minify_css_applies_css_lightningcss() {
        let modern = ["chrome120".to_string()];
        let opts = |json: &str| LightningOptions::from_json(&serde_json::from_str(json).unwrap());
        let src =
            ".a {\n  .b { color: red }\n}\n.gone { color: blue }\n.c:hover { color: green }\n";
        // include: Features.Nesting (1) compiles nesting even for chrome120;
        // unusedSymbols drops `.gone`; pseudoClasses rewrites :hover.
        let o =
            opts(r#"{"include":1,"unusedSymbols":["gone"],"pseudoClasses":{"hover":"is-hover"}}"#);
        assert_eq!(
            minify_css("x.css", src, &modern, &o).unwrap(),
            ".a .b{color:red}.c.is-hover{color:green}"
        );
        // exclude: Features.Nesting keeps nesting on the baseline targets.
        let nested = ".a {\n  .b { color: red }\n}\n";
        assert_eq!(
            minify_css("x.css", nested, &[], &opts(r#"{"exclude":1}"#)).unwrap(),
            ".a{& .b{color:red}}"
        );
        // drafts.customMedia parses (and resolves) @custom-media.
        let media =
            "@custom-media --narrow (max-width: 30em);\n@media (--narrow) { .a { color: red } }\n";
        let out = minify_css(
            "x.css",
            media,
            &modern,
            &opts(r#"{"drafts":{"customMedia":true}}"#),
        )
        .unwrap();
        assert_eq!(out, "@media (width<=30em){.a{color:red}}");
        let plain = minify_css("x.css", media, &modern, &LightningOptions::default()).unwrap();
        assert!(plain.contains("--narrow"), "{plain}");
    }

    /// The build compile's minify pass takes `css.lightningcss` too; an
    /// unminified compile never does.
    #[test]
    fn build_compile_applies_css_lightningcss_only_when_minifying() {
        let lightning =
            LightningOptions::from_json(&serde_json::json!({ "unusedSymbols": ["gone"] }));
        let src = ".kept { color: red }\n.gone { color: blue }\n";
        let mut cfg = CssResolveConfig {
            minify: true,
            lightning,
            ..Default::default()
        };
        assert_eq!(
            compile_css_with("/x.css", src, &cfg.as_ref()).unwrap().css,
            ".kept{color:red}"
        );
        cfg.minify = false;
        assert!(compile_css_with("/x.css", src, &cfg.as_ref())
            .unwrap()
            .css
            .contains(".gone"));
    }

    #[test]
    fn plain_css_passes_through_and_minifies() {
        let out = compile_css("/styles.css", "body {\n  color: red;\n}\n", true).unwrap();
        assert_eq!(out.css, "body{color:red}");
        assert!(out.exports.is_none());
    }

    #[test]
    fn css_target_and_minify_settings_drive_the_build_compile() {
        let src = ".a {\n  .b { color: red }\n}\n";
        let modern = CssResolveConfig {
            targets: vec!["chrome120".into(), "safari17.2".into(), "firefox117".into()],
            minify: true,
            ..Default::default()
        };
        let out = compile_css_with("/a.css", src, &modern.as_ref())
            .unwrap()
            .css;
        assert!(
            out.contains(".a{") && out.contains(".b{"),
            "nesting kept for targets that support it: {out}"
        );
        assert!(!out.contains(".a .b"), "{out}");

        let baseline = CssResolveConfig {
            minify: true,
            ..Default::default()
        };
        let out = compile_css_with("/a.css", src, &baseline.as_ref())
            .unwrap()
            .css;
        assert_eq!(
            out, ".a .b{color:red}",
            "baseline (safari16.4) lowers nesting"
        );

        let unminified = CssResolveConfig {
            minify: false,
            ..Default::default()
        };
        let out = compile_css_with("/a.css", src, &unminified.as_ref())
            .unwrap()
            .css;
        assert!(
            out.contains('\n') && out.contains("color: red"),
            "cssMinify false keeps whitespace: {out}"
        );
    }

    /// Vite applies `build.cssTarget` in minifyCSS only: with `cssMinify` off
    /// the build keeps the sheet's syntax, whatever the target.
    #[test]
    fn an_unminified_build_compile_does_not_lower_to_the_css_target() {
        let src = "@media (width >= 48rem) { .a { & .b { color: red } } }";
        let mut cfg = CssResolveConfig {
            targets: vec!["es2022".into()],
            minify: false,
            ..Default::default()
        };
        let out = compile_css_with("/a.css", src, &cfg.as_ref()).unwrap().css;
        assert!(
            out.contains("width >= 48rem") && out.contains("& .b"),
            "{out}"
        );
        cfg.minify = true;
        let out = compile_css_with("/a.css", src, &cfg.as_ref()).unwrap().css;
        assert_eq!(out, "@media (min-width:48rem){.a .b{color:red}}");
    }

    #[test]
    fn rebases_relative_url_and_import_to_server_root() {
        // A stylesheet served at /src/app.css: its relative @import and url()
        // must become server-absolute so an injected <style> resolves them
        // against the server root, not the page URL.
        let src = "@import \"./base.css\";\n.a { background: url(./img/bg.png); }";
        let out = compile_css_rebased("/src/app.css", src, true).unwrap();
        assert!(
            out.css.contains("/src/base.css"),
            "import rebased: {}",
            out.css
        );
        assert!(
            out.css.contains("/src/img/bg.png"),
            "url rebased: {}",
            out.css
        );
        assert!(
            !out.css.contains("./"),
            "no relative refs remain: {}",
            out.css
        );
    }

    #[test]
    fn rebase_resolves_parent_segments_and_skips_external_urls() {
        let src = ".a { background: url(../assets/x.png); }\n\
                   .b { background: url(https://cdn.test/y.png); }\n\
                   .c { background: url(data:image/png;base64,AAAA); }";
        let out = compile_css_rebased("/src/ui/card.css", src, true).unwrap();
        assert!(
            out.css.contains("/src/assets/x.png"),
            "parent rebased: {}",
            out.css
        );
        assert!(
            out.css.contains("https://cdn.test/y.png"),
            "external kept: {}",
            out.css
        );
        assert!(
            out.css.contains("data:image/png;base64,AAAA"),
            "data URI kept: {}",
            out.css
        );
    }

    #[test]
    fn plain_compile_does_not_rebase_urls() {
        // The build/SSR path must be untouched: url() stays relative.
        let src = ".a { background: url(./bg.png); }";
        let out = compile_css("/src/app.css", src, true).unwrap();
        assert!(
            out.css.contains("./bg.png"),
            "non-rebased keeps the relative url: {}",
            out.css
        );
    }

    #[test]
    fn dev_sourcemap_is_appended_inline_and_names_the_source() {
        let out = compile_css_rebased_with_map(
            "/src/app.css",
            ".a {\n  color: red;\n}\n.b { color: blue; }\n",
            false,
        )
        .unwrap();
        let marker = "/*# sourceMappingURL=data:application/json;base64,";
        let at = out.css.find(marker).expect("sourceMappingURL comment");
        let b64_json = out.css[at + marker.len()..]
            .trim_end()
            .trim_end_matches("*/")
            .trim();
        // Decode the base64 back and check the map shape.
        let decoded = {
            let t = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut bits = 0u32;
            let mut n = 0;
            let mut bytes = Vec::new();
            for c in b64_json.bytes().filter(|c| *c != b'=') {
                let v = t.iter().position(|x| *x == c).unwrap() as u32;
                bits = bits << 6 | v;
                n += 6;
                if n >= 8 {
                    n -= 8;
                    bytes.push((bits >> n) as u8);
                    bits &= (1 << n) - 1;
                }
            }
            String::from_utf8(bytes).unwrap()
        };
        assert!(
            decoded.contains("\"sources\":[\"src/app.css\"]")
                && decoded.contains("\"sourceRoot\":\"/\""),
            "{decoded}"
        );
        assert!(
            decoded.contains("sourcesContent"),
            "source embedded: {decoded}"
        );
        assert!(
            decoded.contains("\"mappings\":\"") && !decoded.contains("\"mappings\":\"\""),
            "non-empty mappings: {decoded}"
        );
        // Without the flag nothing is appended.
        assert!(
            !compile_css_rebased("/src/app.css", ".a { color: red; }", false)
                .unwrap()
                .css
                .contains("sourceMappingURL")
        );
    }

    #[test]
    fn dev_compile_rewrites_aliased_urls_and_keeps_root_absolute_ones() {
        let alias = vec![("@".to_string(), "./src".to_string())];
        let r = CssResolve {
            root: Some(Path::new("/proj")),
            public_dir: None,
            alias: &alias,
            ..CssResolve::default()
        };
        let src = ".a { background: url(@/img/bg.png?v=1); }\n\
                   .b { background: url(/src/x.png); }\n\
                   .c { background: url(./y.png); }\n\
                   .d { background: url(/logo.svg#id); }";
        let out = compile_css_dev("/src/ui/card.css", src, false, &r)
            .unwrap()
            .css;
        assert!(
            out.contains("url(\"/src/img/bg.png?v=1\")")
                || out.contains("url(/src/img/bg.png?v=1)"),
            "aliased url -> served url of the file: {out}"
        );
        assert!(out.contains("/src/x.png"), "root-absolute kept: {out}");
        assert!(
            !out.contains("/src/@/"),
            "alias must not be treated as a relative segment: {out}"
        );
        // No /proj on disk: a relative url resolves nowhere and stays, as
        // Vite's dev url resolver leaves a miss.
        assert!(
            out.contains("url(\"./y.png\")"),
            "an unresolved relative url stays as written: {out}"
        );
        assert!(out.contains("/logo.svg#id"), "public url kept: {out}");
        // An alias to a file outside the root is served through /@fs.
        let outside = vec![("~ui".to_string(), "/elsewhere/ui".to_string())];
        let r2 = CssResolve {
            root: Some(Path::new("/proj")),
            public_dir: None,
            alias: &outside,
            ..CssResolve::default()
        };
        let out = compile_css_dev(
            "/src/a.css",
            ".a { background: url(~ui/i.png) }",
            false,
            &r2,
        )
        .unwrap()
        .css;
        assert!(out.contains("/@fs/elsewhere/ui/i.png"), "{out}");
    }

    #[test]
    fn parse_errors_are_recovered_not_panicked() {
        // Vite's postcss pipeline never fails a stylesheet over garbage it
        // cannot parse; the invalid rule is dropped and nothing else is lost.
        let out = compile_css("/x.css", "!!not-css!! {}\n.ok { color: red }", true).unwrap();
        assert_eq!(out.css, ".ok{color:red}");
    }

    #[test]
    fn legacy_hacks_do_not_fail_the_stylesheet() {
        // Bootstrap-3 era vendor CSS: `*zoom`, `_height` and IE `filter:
        // progid:` are declaration-level hacks postcss keeps and Vite serves.
        // lightningcss keeps `_height` and `progid:` verbatim but cannot parse
        // the star hack; with error recovery it drops just that declaration
        // and the rest of the rule (and file) survives.
        let src = ".clearfix { *zoom: 1; _height: 1px; color: red; }\n\
                   .g { filter: progid:DXImageTransform.Microsoft.gradient(startColorstr='#fff', endColorstr='#000'); background: blue; }\n\
                   .b { color: green; }";
        let out = compile_css("/vendor.css", src, true).unwrap();
        assert!(
            out.css.contains(".clearfix{_height:1px;color:red}"),
            "{}",
            out.css
        );
        assert!(
            out.css.contains("progid:DXImageTransform") && out.css.contains("background:#00f"),
            "{}",
            out.css
        );
        assert!(out.css.contains(".b{color:green}"), "{}", out.css);
        // The rebased (dev) path parses the same way.
        assert!(compile_css_rebased("/src/vendor.css", src, false).is_ok());
    }
}
