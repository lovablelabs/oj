//! A dev module the StyleX plugin compiles ahead of oj's own transforms, with
//! no other plugin's transform between the two.

use std::borrow::Cow;
use std::path::Path;

use oj_stylex::plugin::{MappedOutput, StylexPlugin};
use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::compile::{compile_text, emit, CompileError, CompileOptions, CompileOutput};
use crate::interop::{
    imports_may_need_interop, may_rewrite, rewrite_cjs_interop_logged, ImporterFormat,
    InteropTarget, LaterTransforms,
};
use crate::sourcemap::InputMap;
use crate::ImportRewriter;

/// The inputs of the CJS interop rewrite (see [`rewrite_cjs_interop_logged`]).
pub struct InteropPass<'a> {
    pub format: ImporterFormat,
    pub later: &'a LaterTransforms,
    pub may_need_interop: &'a dyn Fn(&str) -> bool,
    pub interop: &'a dyn Fn(&str) -> Option<InteropTarget>,
    pub warn: &'a mut dyn FnMut(String),
}

#[derive(Debug, thiserror::Error)]
pub enum StylexModuleError {
    /// The plugin's transform failed: its own message.
    #[error("{0}")]
    Stylex(String),
    #[error(transparent)]
    Compile(#[from] CompileError),
}

/// Compiles a module the StyleX plugin handles as three steps in turn do:
/// the plugin's transform of `source_text`, the CJS interop rewrite of what
/// it wrote, and the compile of that with the plugin's map as its input map
/// (`opts.stylex` is not read).
///
/// A TypeScript module none of whose imports may need interop, before the
/// plugin's compile or after it, takes them in one parse instead: the plugin
/// compiles the program in place and the compile carries on from it. The
/// module it emits is the steps' own, with one difference: its positions
/// (the source map, the `lineNumber` and `columnNumber` of a dev JSX
/// element) are read off `source_text` itself, where the steps read them
/// off the plugin's output and fold the map back. Whatever the one parse
/// cannot answer for (another language, a diagnostic, an import that may
/// need interop, any error) goes through the steps, so an error is always
/// theirs.
pub fn compile_stylex_module(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    stylex: &StylexPlugin,
    interop: InteropPass<'_>,
    rewriter: &mut ImportRewriter,
) -> Result<CompileOutput, StylexModuleError> {
    compile_stylex_module_with_pass(path, source_text, opts, stylex, interop, rewriter)
        .map(|(output, _)| output)
}

/// How [`compile_stylex_module`] took a module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StylexPass {
    /// One parse, which the plugin compiled in place and the compile
    /// carried on from.
    OneParse,
    /// The steps: the plugin's transform (of the module's parse, where one
    /// serves it), the interop rewrite and the compile.
    Steps,
    /// The steps over the source, after the plugin compiled the one parse
    /// in place and left it what the one parse cannot answer for.
    Restarted,
}

/// [`compile_stylex_module`], with the way it took the module.
pub fn compile_stylex_module_with_pass(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    stylex: &StylexPlugin,
    interop: InteropPass<'_>,
    rewriter: &mut ImportRewriter,
) -> Result<(CompileOutput, StylexPass), StylexModuleError> {
    // The parse and its arena end with this block: the steps past the
    // plugin's transform parse what it wrote into arenas of their own, and
    // none of them is held beside this one.
    let (compiled, pass) = {
        let allocator = Allocator::default();
        let module = Module {
            allocator: &allocator,
            path,
            source_text,
            opts,
            stylex,
        };
        match module.parse() {
            Some((program, source_type)) if !module.may_rewrite(&program, &interop) => {
                if let Some(output) = module.in_one_pass(program, source_type, &interop, rewriter) {
                    return Ok((output, StylexPass::OneParse));
                }
                // The plugin compiled the parse in place: the steps start
                // over from the source.
                (None, StylexPass::Restarted)
            }
            Some((program, source_type))
                if opts.source_tags.is_none()
                    || !source_type.is_jsx()
                    || !source_text.contains('<') =>
            {
                (Some(module.stylex_step(&program)), StylexPass::Steps)
            }
            Some(_) | None => (None, StylexPass::Steps),
        }
    };
    let (source_for_steps, tags_map, opts_without_tags);
    let (step_source, step_opts) = match (&opts.source_tags, &compiled) {
        (Some(tags), None) => {
            let (src, map) = match crate::source_tags::tag_text(source_text, path, tags) {
                Some(tagged) => {
                    let map = opts
                        .sourcemap
                        .then(|| tagged.map(&path.to_string_lossy(), source_text));
                    (Cow::Owned(tagged.code), map)
                }
                None => (Cow::Borrowed(source_text), None),
            };
            source_for_steps = src;
            tags_map = map;
            opts_without_tags = CompileOptions {
                source_tags: None,
                ..opts.clone()
            };
            (source_for_steps.as_ref(), &opts_without_tags)
        }
        (Some(_), Some(_)) => {
            tags_map = None;
            opts_without_tags = CompileOptions {
                source_tags: None,
                ..opts.clone()
            };
            (source_text, &opts_without_tags)
        }
        (None, _) => {
            tags_map = None;
            (source_text, opts)
        }
    };
    let compiled = compiled
        .unwrap_or_else(|| stylex.transform_source_mapped(path, step_source, step_opts.sourcemap))
        .map_err(StylexModuleError::Stylex)?;
    finish_steps(
        path,
        step_source,
        step_opts,
        tags_map,
        compiled,
        interop,
        rewriter,
    )
    .map(|output| (output, pass))
}

struct Module<'a> {
    allocator: &'a Allocator,
    path: &'a Path,
    source_text: &'a str,
    opts: &'a CompileOptions,
    stylex: &'a StylexPlugin,
}

impl<'a> Module<'a> {
    /// One parse both the plugin and the compile can read, with the language
    /// the compile takes the path for; `None` when no parse serves both.
    ///
    /// The plugin reads every module as TSX. That is the compile's own parse
    /// of a `.tsx` file, and of a `.ts` file holding no JSX: the two grammars
    /// part only at a `<` that opens an expression, where TSX takes an
    /// element, and a source naming no closing tag (`</`, `/>`) that parses
    /// as TSX holds none. The compile takes no module with a diagnostic, and
    /// reads a file with no module syntax as a script, which the plugin's
    /// output is no longer once it imports its runtime: only what parses as
    /// a module is one either way.
    fn parse(&self) -> Option<(Program<'a>, SourceType)> {
        let source_type = SourceType::from_path(self.path)
            .ok()
            .filter(|t| t.is_typescript() && !t.is_typescript_definition() && t.is_unambiguous())?;
        let markup_free = || !self.source_text.contains("</") && !self.source_text.contains("/>");
        if !source_type.is_jsx() && !markup_free() {
            return None;
        }
        let parsed =
            Parser::new(self.allocator, self.source_text, source_type.with_jsx(true)).parse();
        let shared = !parsed.fatal_error
            && parsed.diagnostics.is_empty()
            && parsed.program.source_type.is_module();
        shared.then_some((parsed.program, source_type))
    }

    /// Whether the interop rewrite could take the module `program` is the
    /// parse of (see [`may_rewrite`]), or the plugin's compile of it, which
    /// may import what may need interop where `program` does not (see
    /// [`StylexPlugin::may_add_import`]). Such a module is decided here,
    /// before the plugin's compile, which would leave nothing of the parse
    /// for the steps to read.
    fn may_rewrite(&self, program: &Program<'_>, interop: &InteropPass<'_>) -> bool {
        may_rewrite(
            program,
            self.source_text,
            interop.later,
            interop.may_need_interop,
        ) || self
            .stylex
            .may_add_import(program, self.source_text, interop.may_need_interop)
    }

    fn in_one_pass(
        &self,
        mut program: Program<'a>,
        source_type: SourceType,
        interop: &InteropPass<'_>,
        rewriter: &mut ImportRewriter,
    ) -> Option<CompileOutput> {
        if source_type.is_jsx() {
            if let Some(tags) = &self.opts.source_tags {
                crate::source_tags::apply(
                    self.allocator,
                    &mut program,
                    self.source_text,
                    self.path,
                    tags,
                );
            }
        }
        let rules = self
            .stylex
            .compile_program(self.allocator, &mut program, self.path, self.source_text)
            .ok()?;
        // The plugin adds static imports only (its runtime's), so the dynamic
        // ones stand as they were checked.
        if rules.is_some()
            && imports_may_need_interop(
                &program,
                self.source_text,
                interop.later,
                interop.may_need_interop,
            )
        {
            return None;
        }
        program.source_type = program.source_type.with_standard(!source_type.is_jsx());
        let mut output = emit(
            self.allocator,
            self.path,
            self.source_text,
            self.opts,
            &mut program,
            Some(rewriter),
            &[],
        )
        .ok()?;
        output.stylex_rules = rules.unwrap_or_default();
        Some(output)
    }

    /// The first of the steps over the module's parse, where
    /// [`Self::parse`] made one the plugin has not touched: its transform,
    /// spared a parse of its own.
    fn stylex_step(&self, program: &Program<'_>) -> Result<Option<MappedOutput>, String> {
        self.stylex
            .transform_parsed(program, self.path, self.source_text, self.opts.sourcemap)
    }
}

/// The steps past the plugin's transform, which made `compiled` of
/// `source_text` (`None`: nothing to compile): the CJS interop rewrite and
/// the compile.
fn finish_steps(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    tags_map: Option<oxc_sourcemap::SourceMap<'static>>,
    compiled: Option<MappedOutput>,
    interop: InteropPass<'_>,
    rewriter: &mut ImportRewriter,
) -> Result<CompileOutput, StylexModuleError> {
    let (code, mappings, rules) = match compiled {
        Some(out) => (Cow::Owned(out.code), out.mappings, out.rules),
        None => (Cow::Borrowed(source_text), None, Vec::new()),
    };
    let interopped = rewrite_cjs_interop_logged(
        &code,
        path,
        interop.format,
        interop.later,
        interop.may_need_interop,
        interop.interop,
        interop.warn,
    );
    let mut input_maps: Vec<InputMap> = Vec::new();
    if let Some(map) = tags_map {
        input_maps.push(InputMap::Parsed(map));
    }
    if let Some(mappings) = mappings {
        input_maps.push(InputMap::Parsed(mappings.into_sourcemap(Some(source_text))));
    }
    let mut output = compile_text(
        path,
        interopped.as_deref().unwrap_or(&code),
        opts,
        Some(rewriter),
        &input_maps,
        None,
    )?;
    output.stylex_rules = rules;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile_module_with_maps;
    use crate::interop::InteropKind;

    const CARD: &str = r#"import * as stylex from '@stylexjs/stylex';
import type { ReactNode } from 'react';

// Styles for the card.
const styles = stylex.create({
  // the root
  root: {
    color: 'red', /* inline */
    backgroundColor: { default: 'white', ':hover': 'blue' },
  },
  title: {
    fontWeight: 700,
  },
});

const fade = stylex.keyframes({
  from: { opacity: 0 },
  to: { opacity: 1 },
});

/** A card. */
export function Card({ title, children }: { title: string; children?: ReactNode }) {
  // spread
  return (
    <section {...stylex.props(styles.root)}>
      <h2 {...stylex.props(styles.title)} style={{ animationName: fade }}>{title}</h2>
      {children}
    </section>
  );
}
"#;

    const COUNTER: &str = r#"import * as stylex from '@stylexjs/stylex';
import { useState } from 'react';

const styles = stylex.create({
  count: {
    color: 'red',
    fontWeight: 700,
  },
});

export function Counter() {
  const [n, setN] = useState(0);
  return <button {...stylex.props(styles.count)} onClick={() => setN(n + 1)}>{n}</button>;
}
"#;

    fn plugin() -> StylexPlugin {
        StylexPlugin::new(&serde_json::json!({}), Path::new("/app"), true, true).unwrap()
    }

    fn opts_under(later: &LaterTransforms) -> CompileOptions {
        let mut opts = CompileOptions::dev();
        opts.class_field_set_semantics = Some(false);
        opts.verbatim_module_syntax = Some(later.keep_value_imports);
        opts
    }

    fn needs_interop(spec: &str) -> bool {
        spec == "react"
    }

    fn interop(spec: &str) -> Option<InteropTarget> {
        needs_interop(spec).then(|| InteropTarget::new("/deps/react.js", InteropKind::PreBundle))
    }

    fn served(spec: &str) -> Option<String> {
        Some(format!("/served/{spec}"))
    }

    fn compile(path: &str, source: &str) -> Result<CompileOutput, String> {
        compile_under(path, source, &LaterTransforms::default())
    }

    fn compile_under(
        path: &str,
        source: &str,
        later: &LaterTransforms,
    ) -> Result<CompileOutput, String> {
        compile_with(&plugin(), path, source, later, &needs_interop).map(|(output, _)| output)
    }

    /// The module `plugin` and the compile make of `source`, where the
    /// specifiers `flagged` holds for may need interop, and the way it took.
    fn compile_with(
        plugin: &StylexPlugin,
        path: &str,
        source: &str,
        later: &LaterTransforms,
        flagged: &dyn Fn(&str) -> bool,
    ) -> Result<(CompileOutput, StylexPass), String> {
        compile_stylex_module_with_pass(
            Path::new(path),
            source,
            &opts_under(later),
            plugin,
            InteropPass {
                format: ImporterFormat::ESM,
                later,
                may_need_interop: flagged,
                interop: &interop,
                warn: &mut |_| {},
            },
            &mut served,
        )
        .map_err(|err| match err {
            StylexModuleError::Stylex(message) => format!("stylex: {message}"),
            StylexModuleError::Compile(err) => format!("compile: {err}"),
        })
    }

    /// The three steps over strings, as the dev server ran them before the
    /// compile took the plugin's transform: the plugin's own serialized map
    /// is the compile's input map.
    fn steps(path: &str, source: &str) -> Result<CompileOutput, String> {
        steps_under(path, source, &LaterTransforms::default())
    }

    fn steps_under(
        path: &str,
        source: &str,
        later: &LaterTransforms,
    ) -> Result<CompileOutput, String> {
        steps_with(&plugin(), path, source, later, &needs_interop)
    }

    fn steps_with(
        plugin: &StylexPlugin,
        path: &str,
        source: &str,
        later: &LaterTransforms,
        flagged: &dyn Fn(&str) -> bool,
    ) -> Result<CompileOutput, String> {
        let path = Path::new(path);
        let pre = plugin
            .transform_source(path, source)
            .map_err(|message| format!("stylex: {message}"))?;
        let (code, maps, rules) = match pre {
            Some(out) => (out.code, out.map.into_iter().collect(), out.rules),
            None => (source.to_string(), Vec::new(), Vec::new()),
        };
        let interopped = rewrite_cjs_interop_logged(
            &code,
            path,
            ImporterFormat::ESM,
            later,
            flagged,
            &interop,
            &mut |_| {},
        );
        let mut output = compile_module_with_maps(
            path,
            interopped.as_deref().unwrap_or(&code),
            &opts_under(later),
            Some(&mut served),
            &maps,
        )
        .map_err(|err| format!("compile: {err}"))?;
        output.stylex_rules = rules;
        Ok(output)
    }

    /// `code` without the positions a dev JSX element carries.
    fn without_jsx_positions(code: &str) -> String {
        let mut out = String::with_capacity(code.len());
        let mut rest = code;
        while let Some(at) = ["lineNumber: ", "columnNumber: "]
            .iter()
            .filter_map(|key| rest.find(key).map(|at| at + key.len()))
            .min()
        {
            out.push_str(&rest[..at]);
            rest = rest[at..].trim_start_matches(|c: char| c.is_ascii_digit());
        }
        out + rest
    }

    fn rules(output: &CompileOutput) -> Vec<String> {
        output
            .stylex_rules
            .iter()
            .map(|rule| format!("{rule:?}"))
            .collect()
    }

    fn assert_same_module(one: &CompileOutput, steps: &CompileOutput) {
        assert_eq!(
            without_jsx_positions(&one.code),
            without_jsx_positions(&steps.code)
        );
        assert_eq!(rules(one), rules(steps));
        assert_eq!(one.imports, steps.imports);
        assert_eq!(one.dynamic_imports, steps.dynamic_imports);
        assert_eq!(one.import_bindings, steps.import_bindings);
        assert_eq!(one.is_refresh_boundary, steps.is_refresh_boundary);
        assert_eq!(one.hot_accept, steps.hot_accept);
    }

    #[test]
    fn one_parse_emits_the_module_the_steps_emit() {
        let one = compile("/app/src/Card.tsx", CARD).unwrap();
        let steps = steps("/app/src/Card.tsx", CARD).unwrap();
        assert_same_module(&one, &steps);
        assert!(!one.stylex_rules.is_empty());
        assert!(!one.code.contains("stylex.create"), "{}", one.code);

        // Its positions are the source's own: the `<section>` on its line
        // there, which the plugin's output (the create call folded onto one
        // line) puts higher up.
        let line = 1 + CARD.lines().position(|l| l.contains("<section")).unwrap();
        assert!(
            one.code.contains(&format!("lineNumber: {line},")),
            "{}",
            one.code
        );
        assert!(!steps.code.contains(&format!("lineNumber: {line},")));
        let map =
            oxc_sourcemap::SourceMap::from_json_string(one.map_json.as_deref().unwrap()).unwrap();
        assert_eq!(map.get_source(0), Some("/app/src/Card.tsx"));
        assert_eq!(map.get_source_content(0), Some(CARD));
    }

    #[test]
    fn one_parse_serves_the_other_shapes_the_steps_do() {
        for (path, source) in [
            (
                "/app/src/styles.ts",
                "import * as stylex from '@stylexjs/stylex';\n\
                 export const styles = stylex.create({\n  row: { display: 'flex' },\n});\n\
                 export const first = <T,>(items: T[]): T | undefined => items[0];\n\
                 export type Row = keyof typeof styles;\n",
            ),
            (
                "/app/src/Plain.tsx",
                "import * as stylex from '@stylexjs/stylex';\n\
                 export const Plain = () => <div />;\n",
            ),
            (
                "/app/src/Lazy.tsx",
                "import * as stylex from '@stylexjs/stylex';\n\
                 const s = stylex.create({\n  a: { color: 'red' },\n});\n\
                 export const load = () => import('./lazy');\n\
                 export const A = () => <i {...stylex.props(s.a)} />;\n\
                 if (import.meta.hot) import.meta.hot.accept();\n",
            ),
        ] {
            let one = compile(path, source).unwrap();
            let steps = steps(path, source).unwrap();
            assert_same_module(&one, &steps);
        }
    }

    #[test]
    fn a_module_whose_imports_need_interop_goes_through_the_steps() {
        for (path, source) in [
            ("/app/src/Counter.tsx", COUNTER.to_string()),
            (
                "/app/src/Lazy.tsx",
                "import * as stylex from '@stylexjs/stylex';\n\
                 const s = stylex.create({\n  a: { color: 'red' },\n});\n\
                 export const load = () => import ( 'react' );\n\
                 export const A = () => <i {...stylex.props(s.a)} />;\n"
                    .to_string(),
            ),
            (
                "/app/src/again.ts",
                "import * as stylex from '@stylexjs/stylex';\n\
                 export const s = stylex.create({\n  a: { color: 'red' },\n});\n\
                 export { useState } from 'react';\n"
                    .to_string(),
            ),
            (
                "/app/src/Card.jsx",
                CARD.replace(": { title: string; children?: ReactNode }", "")
                    .replace("import type { ReactNode } from 'react';\n", ""),
            ),
        ] {
            let module = compile(path, &source).unwrap();
            let steps = steps(path, &source).unwrap();
            assert_eq!(module.code, steps.code);
            assert_eq!(module.map_json, steps.map_json);
            assert!(module.map_json.is_some());
            assert_eq!(rules(&module), rules(&steps));
            assert_eq!(module.imports, steps.imports);
        }
        let counter = compile("/app/src/Counter.tsx", COUNTER).unwrap();
        assert!(counter.code.contains("__ojcjs0"), "{}", counter.code);
    }

    /// A module whose own imports need no interop, where the plugin's
    /// compile adds one that may: it goes through the steps from its parse,
    /// and the plugin compiles it once, not in place first for nothing.
    #[test]
    fn an_import_the_plugin_adds_that_may_need_interop_is_seen_before_it_compiles() {
        const INJECT: &str = "@stylexjs/stylex/lib/stylex-inject";
        // An `sx` prop where the module binds no value of the import source.
        const TYPE_IMPORT_SX: &str = "import type { StyleXStyles } from '@stylexjs/stylex';\n\
             export const Box = ({ s }: { s: StyleXStyles }) => <div sx={s} />;\n";
        const TYPE_NAMESPACE_SX: &str = "import * as stylex from '@stylexjs/stylex';\n\
             export const Box = ({ s }: { s: stylex.StyleXStyles }) => <div sx={s} />;\n";
        let injecting = StylexPlugin::new(
            &serde_json::json!({ "runtimeInjection": true }),
            Path::new("/app"),
            true,
            true,
        )
        .unwrap();
        let plain = plugin();
        let later = LaterTransforms::default();
        for (plugin, path, source, flagged, added) in [
            // Every module with rules imports the runtime injection's module.
            (
                &injecting,
                "/app/src/Card.tsx",
                FLAT_CARD,
                INJECT,
                "import _inject from",
            ),
            // A namespace import the compile adds.
            (
                &plain,
                "/app/src/Box.tsx",
                TYPE_IMPORT_SX,
                "@stylexjs/stylex",
                "import * as _stylex from",
            ),
            // The module's own, which bound a type alone.
            (
                &plain,
                "/app/src/Box.tsx",
                TYPE_NAMESPACE_SX,
                "@stylexjs/stylex",
                "...stylex.props(s)",
            ),
        ] {
            let may_need_interop = |spec: &str| spec == flagged;
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, source, SourceType::tsx()).parse();
            assert!(!may_rewrite(
                &parsed.program,
                source,
                &later,
                &may_need_interop
            ));

            let (module, pass) = compile_with(plugin, path, source, &later, &may_need_interop)
                .unwrap_or_else(|err| panic!("{source}\n{err}"));
            assert_eq!(pass, StylexPass::Steps, "{source}");
            let steps = steps_with(plugin, path, source, &later, &may_need_interop).unwrap();
            assert_eq!(module.code, steps.code, "{source}");
            assert_eq!(module.map_json, steps.map_json, "{source}");
            assert_eq!(rules(&module), rules(&steps));
            assert_eq!(module.imports, steps.imports);
            assert!(module.code.contains(added), "{}", module.code);

            // Where nothing may need interop, the one parse takes it.
            let (one, pass) = compile_with(plugin, path, source, &later, &|_| false).unwrap();
            assert_eq!(pass, StylexPass::OneParse, "{source}");
            let steps = steps_with(plugin, path, source, &later, &|_| false).unwrap();
            assert_same_module(&one, &steps);
        }
    }

    #[test]
    fn a_type_import_of_a_dep_that_needs_interop_keeps_the_one_parse() {
        let allocator = Allocator::default();
        let later = LaterTransforms::default();
        let parsed = Parser::new(&allocator, CARD, SourceType::tsx()).parse();
        assert!(!may_rewrite(&parsed.program, CARD, &later, &needs_interop));
        let parsed = Parser::new(&allocator, COUNTER, SourceType::tsx()).parse();
        assert!(may_rewrite(
            &parsed.program,
            COUNTER,
            &later,
            &needs_interop
        ));
    }

    /// [`CARD`] with its create calls on one line each and every element
    /// ahead of the styles on its line, so the plugin's output has each
    /// where the source does and the two ways agree on the positions too.
    const FLAT_CARD: &str = r#"import * as stylex from '@stylexjs/stylex';
import type { ReactNode } from 'react';

const styles = stylex.create({ root: { color: 'red' }, title: { fontWeight: 700 } });

export function Card({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <section {...stylex.props(styles.root)}>
      <h2 {...stylex.props(styles.title)}>{title}</h2>
      {children}
    </section>
  );
}
"#;

    const TYPE_IMPORT: &str = "import type { ReactNode } from 'react';";

    /// The imports of a dep that needs interop the rewrite never asks about:
    /// the TypeScript transform leaves no binding of them.
    const REMOVED_IMPORTS: &[&str] = &[
        TYPE_IMPORT,
        "import type * as React from 'react'; type ReactNode = React.ReactNode;",
        "import { type ReactNode } from 'react';",
        "import { type ReactNode, type FC as Component } from 'react';",
        // Written as values, used as types or not at all.
        "import { ReactNode } from 'react';",
        "import { ReactNode, useState } from 'react';",
        "import * as R from 'react'; type ReactNode = R.ReactNode;",
        "import Default, { ReactNode } from 'react'; type D = typeof Default;",
    ];

    #[test]
    fn an_import_the_transform_removes_keeps_the_one_parse() {
        let line = 1 + CARD.lines().position(|l| l.contains("<section")).unwrap();
        for import in REMOVED_IMPORTS {
            // The one parse took the module: its positions are the source's.
            let card = CARD.replace(TYPE_IMPORT, import);
            let one = compile("/app/src/Card.tsx", &card).unwrap();
            let steps = steps("/app/src/Card.tsx", &card).unwrap();
            assert!(
                one.code.contains(&format!("lineNumber: {line},")),
                "{import}\n{}",
                one.code
            );
            assert!(!steps.code.contains(&format!("lineNumber: {line},")));
            assert_same_module(&one, &steps);
            assert!(!one.code.contains("react.js"), "{import}\n{}", one.code);

            // And where the positions agree, it is the steps' byte for byte.
            let flat = FLAT_CARD.replace(TYPE_IMPORT, import);
            let one = compile("/app/src/Card.tsx", &flat).unwrap();
            let steps = self::steps("/app/src/Card.tsx", &flat).unwrap();
            assert_eq!(one.code, steps.code, "{import}");
            assert_same_module(&one, &steps);
            assert!(!one.stylex_rules.is_empty());
        }
    }

    #[test]
    fn an_import_the_transform_keeps_goes_through_the_steps() {
        let verbatim = LaterTransforms {
            keep_value_imports: true,
            ..Default::default()
        };
        let default = LaterTransforms::default();
        for (import, later) in [
            // `verbatimModuleSyntax` keeps what is written as a value.
            ("import { type ReactNode } from 'react';", &verbatim),
            ("import { ReactNode } from 'react';", &verbatim),
            // A value refers to one of the bindings.
            (
                "import { ReactNode, useState } from 'react'; export const use = useState;",
                &default,
            ),
            // The JSX transform's `React`.
            (
                "import React from 'react'; type ReactNode = React.ReactNode;",
                &default,
            ),
            // No binding to remove.
            ("import 'react'; type ReactNode = unknown;", &default),
        ] {
            let allocator = Allocator::default();
            let card = FLAT_CARD.replace(TYPE_IMPORT, import);
            let parsed = Parser::new(&allocator, &card, SourceType::tsx()).parse();
            assert!(
                may_rewrite(&parsed.program, &card, later, &needs_interop),
                "{import}"
            );
            let module = compile_under("/app/src/Card.tsx", &card, later).unwrap();
            let steps = steps_under("/app/src/Card.tsx", &card, later).unwrap();
            assert_eq!(module.code, steps.code, "{import}");
            assert_eq!(module.map_json, steps.map_json, "{import}");
            assert_eq!(module.imports, steps.imports);
            assert!(
                module.code.contains("react.js"),
                "{import}\n{}",
                module.code
            );
        }
    }

    /// Uses of an import the search for a plain one does not see (see
    /// `plainly_uses`): the symbols find them, and the module's interop is
    /// the steps'.
    #[test]
    fn a_use_only_the_symbols_find_goes_through_the_steps() {
        const STYLES: &str = "import * as stylex from '@stylexjs/stylex';\n\
             const s = stylex.create({\n  a: { color: 'red' },\n});\n\
             export const A = () => <i {...stylex.props(s.a)} />;\n";
        let later = LaterTransforms::default();
        for (above, below) in [
            // Spread.
            (
                "import defaults from 'react';",
                "export const all = { ...defaults };",
            ),
            (
                "import { items } from 'react';",
                "export const all = [...items];",
            ),
            (
                "import { parts } from 'react';",
                "export const most = Math.max(...parts);",
            ),
            (
                "import * as props from 'react';",
                "export const B = () => <b {...props} />;",
            ),
            // Above the import, called and read.
            (
                "export function made() { return create(); }",
                "import create from 'react';",
            ),
            (
                "export function maker() { return create; }",
                "import create from 'react';",
            ),
            (
                "export const all = () => [...items];",
                "import { items } from 'react';",
            ),
            // Written with an escape.
            (
                "import { useState } from 'react';",
                "export const useCount = () => use\\u0053tate(0);",
            ),
            (
                "import { useState } from 'react';",
                "export const use = use\\u{53}tate;",
            ),
            (
                "import { use\\u0053tate } from 'react';",
                "export const use = { ...useState };",
            ),
        ] {
            let source = format!("{above}\n{STYLES}{below}\n");
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, &source, SourceType::tsx()).parse();
            assert!(parsed.diagnostics.is_empty(), "{source}");
            assert!(
                may_rewrite(&parsed.program, &source, &later, &needs_interop),
                "{source}"
            );
            let module = compile("/app/src/A.tsx", &source).unwrap();
            let steps = steps("/app/src/A.tsx", &source).unwrap();
            assert_eq!(module.code, steps.code, "{source}");
            assert_eq!(module.map_json, steps.map_json, "{source}");
            assert!(module.map_json.is_some());
            assert_eq!(rules(&module), rules(&steps));
            assert_eq!(module.imports, steps.imports);
            assert!(!module.stylex_rules.is_empty());
            // The binding is read off the dep's `module.exports`.
            assert!(
                module.code.contains("__ojcjs0") && module.code.contains("react.js"),
                "{source}\n{}",
                module.code
            );
            assert!(!module.code.contains("from 'react'"), "{}", module.code);
        }
    }

    #[test]
    fn errors_are_the_steps_own() {
        for (path, source) in [
            // The plugin's: a value it cannot evaluate.
            (
                "/app/src/Bad.tsx",
                "import * as stylex from '@stylexjs/stylex';\n\
                 const s = stylex.create({ a: { color: window.color } });\n\
                 export const A = () => <i {...stylex.props(s.a)} />;\n",
            ),
            // The plugin's: no TSX (a type assertion).
            (
                "/app/src/cast.ts",
                "import * as stylex from '@stylexjs/stylex';\n\
                 export const s = stylex.create({ a: { color: 'red' } });\n\
                 export const n = <number>(s as unknown);\n",
            ),
            // The compile's, past the plugin's transform.
            (
                "/app/src/Twice.tsx",
                "import * as stylex from '@stylexjs/stylex';\n\
                 const s = stylex.create({\n  a: { color: 'red' },\n});\n\
                 const twice = 1;\n\
                 const twice = 2;\n\
                 export const A = () => <i {...stylex.props(s.a)} />;\n",
            ),
        ] {
            let module = compile(path, source).unwrap_err();
            let steps = steps(path, source).unwrap_err();
            assert_eq!(module, steps);
        }
        let twice = compile(
            "/app/src/Twice.tsx",
            "import * as stylex from '@stylexjs/stylex';\n\
             const twice = 1;\n\
             const twice = 2;\n",
        )
        .unwrap_err();
        assert!(twice.starts_with("compile: parse error in "), "{twice}");
        let bad = compile(
            "/app/src/Bad.tsx",
            "import * as stylex from '@stylexjs/stylex';\n\
             const s = stylex.create({ a: { color: window.color } });\n",
        )
        .unwrap_err();
        assert!(bad.starts_with("stylex: @stylexjs/unplugin: "), "{bad}");
    }

    #[test]
    fn the_plugin_and_the_compile_read_typescript_alike() {
        // What `Module::parse` rests on: the plugin's TSX is the compile's
        // own language for a `.tsx` path, and for a `.ts` one but for JSX.
        let same_grammar = |a: SourceType, b: SourceType| {
            a.is_typescript() == b.is_typescript()
                && a.is_typescript_definition() == b.is_typescript_definition()
                && a.is_jsx() == b.is_jsx()
                && a.module_kind() == b.module_kind()
        };
        let tsx = SourceType::from_path("a.tsx").unwrap();
        assert!(same_grammar(tsx, SourceType::tsx()));
        let ts = SourceType::from_path("a.ts").unwrap();
        assert!(!ts.is_jsx());
        assert!(same_grammar(ts.with_jsx(true), SourceType::tsx()));
        for other in ["a.js", "a.jsx", "a.mts", "a.cts", "a.d.ts"] {
            let other = SourceType::from_path(other).unwrap();
            assert!(!same_grammar(other.with_jsx(true), SourceType::tsx()));
        }
    }

    #[test]
    fn source_tags_name_the_original_positions_on_every_pass() {
        let later = LaterTransforms::default();
        let tags = std::sync::Arc::new(crate::source_tags::SourceTags::new("/app"));
        let mut opts = opts_under(&later);
        opts.source_tags = Some(tags);
        let stylex = plugin();

        let run = |path: &str, source: &str, opts: &CompileOptions| {
            let mut warn = |_| {};
            let mut rewrite = served;
            compile_stylex_module_with_pass(
                Path::new(path),
                source,
                opts,
                &stylex,
                InteropPass {
                    format: ImporterFormat::ESM,
                    later: &later,
                    may_need_interop: &needs_interop,
                    interop: &interop,
                    warn: &mut warn,
                },
                &mut rewrite,
            )
            .unwrap()
        };

        // OneParse (.tsx with no CJS interop): tags come from the AST before StyleX.
        let (one, pass) = run("/app/src/Card.tsx", CARD, &opts);
        assert_eq!(pass, StylexPass::OneParse);
        assert!(
            one.code
                .contains("\"data-tsd-source\": \"/src/Card.tsx:25:5\"")
                && one
                    .code
                    .contains("\"data-tsd-source\": \"/src/Card.tsx:26:7\""),
            "OneParse positions:\n{}",
            one.code
        );

        // Steps (.tsx with CJS interop): tagged ahead of StyleX's reprint
        // (line 13 in `COUNTER`, where StyleX's reprint moves `<button` to line 8).
        let (steps_tsx, pass) = run("/app/src/Counter.tsx", COUNTER, &opts);
        assert_eq!(pass, StylexPass::Steps);
        assert!(
            steps_tsx
                .code
                .contains("\"data-tsd-source\": \"/src/Counter.tsx:13:10\""),
            "Steps (.tsx) positions:\n{}",
            steps_tsx.code
        );

        // Steps (.jsx, not TypeScript): tagged ahead of StyleX's reprint.
        let jsx = "import * as stylex from \"@stylexjs/stylex\";\nconst styles = stylex.create({ box: { color: \"red\" } });\nexport const App = () => <div {...stylex.props(styles.box)}><span>hi</span></div>;\n";
        let (steps_jsx, pass) = run("/app/src/App.jsx", jsx, &opts);
        assert_eq!(pass, StylexPass::Steps);
        assert!(
            steps_jsx
                .code
                .contains("\"data-tsd-source\": \"/src/App.jsx:3:26\"")
                && steps_jsx
                    .code
                    .contains("\"data-tsd-source\": \"/src/App.jsx:3:61\""),
            "Steps (.jsx) positions:\n{}",
            steps_jsx.code
        );

        // ignore_react_three leaves an R3F StyleX module untagged on OneParse.
        let mut r3f_tags = crate::source_tags::SourceTags::new("/app");
        r3f_tags.ignore_react_three = true;
        let mut r3f_opts = opts.clone();
        r3f_opts.source_tags = Some(std::sync::Arc::new(r3f_tags));
        let r3f_source = "import * as stylex from '@stylexjs/stylex';\nimport * as THREE from 'three';\nconst s = stylex.create({ a: { color: 'red' } });\nexport const Scene = () => <div {...stylex.props(s.a)}>{THREE.REVISION}</div>;\n";
        let (r3f, pass) = run("/app/src/Scene.tsx", r3f_source, &r3f_opts);
        assert_eq!(pass, StylexPass::OneParse);
        assert!(
            !r3f.code.contains("data-tsd-source"),
            "R3F should not be tagged:\n{}",
            r3f.code
        );
    }
}
