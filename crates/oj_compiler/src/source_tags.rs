// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Source tags: every JSX element of an app module a serve compiles (under
//! `--source-tags`, or with the plugin in a development-mode config) gets a
//! `data-tsd-source="<file>:<line>:<column>"` attribute, the one
//! TanStack Devtools' Vite plugin writes (`@tanstack/devtools-vite`'s
//! `injectSource`, `addSourceToJsx` in `@tanstack/devtools-bundler-core`), so
//! an editor can map a rendered element back to the element in its source.
//! A module nothing else transforms is tagged on the AST the compile parsed
//! anyway, before the JSX transform ([`apply`]): no second parse, no splice,
//! no source map to compose. A module another transform reads before oj's
//! compile (StyleX's reprint, a hosted plugin's transform, a Start app's
//! server-function rewrite, the client bundle's plugin chain) is tagged in
//! its text first ([`tag_text`]), as the plugin runs ahead of every other
//! transform; the compile's own pass then finds the elements tagged and
//! leaves them.
//!
//! The plugin's rules, kept exactly. Only JSX inside a function body is
//! tagged, and a function is a boundary: an inner function's elements go by
//! the inner function's props, and JSX in a parameter's default is nobody's.
//! `Fragment` and `React.Fragment` are not tagged, nor an element that
//! already carries the attribute, nor one that spreads the enclosing
//! function's props (`(props) => <div {...props} />`, or the rest of a
//! destructured first parameter), so the caller's tag is the one on the
//! rendered node. JSX inside an element's attributes is not tagged either,
//! unless a function inside them owns it. `file` is the path from the root
//! with a leading slash (the plugin strips the cwd, which is the root under
//! an editor); line and column are 1-based and counted in UTF-16 code
//! units, as the plugin's offset mapping counts them. Files under
//! `node_modules`, `dist` or `build` are left alone (the plugin's id
//! filter), oj's own files under its cache are too, and so is a file that
//! uses react-three-fiber when `ignore_react_three` is set: R3F reads a
//! dashed prop as a nested path, and an editor's config lists such files in
//! the plugin's `ignore.files`. Other `ignore` patterns of a config are not
//! read.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, Expression, FormalParameters, Function,
    JSXAttributeItem, JSXAttributeName, JSXAttributeValue, JSXElement, JSXElementName,
    JSXMemberExpressionObject, JSXOpeningElement, Program,
};
use oxc_ast::builder::AstBuilder;
use oxc_ast_visit::{walk_mut, VisitMut};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, SPAN};
use oxc_syntax::scope::ScopeFlags;
use regex::Regex;

/// The attribute TanStack Devtools reads.
pub const DEFAULT_ATTRIBUTE: &str = "data-tsd-source";

/// What to tag with.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTags {
    /// The app root the tagged path is written from.
    pub root: PathBuf,
    /// The attribute's name.
    pub attribute: String,
    /// Leave a file that uses react-three-fiber alone.
    pub ignore_react_three: bool,
    /// A directory whose files are never tagged: oj's own cache, where it
    /// writes the modules it serves an app with (a Start app's client entry).
    pub exclude: Option<PathBuf>,
}

impl SourceTags {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        SourceTags {
            root: root.into(),
            attribute: DEFAULT_ATTRIBUTE.to_string(),
            ignore_react_three: false,
            exclude: None,
        }
    }
}

/// A file that uses react-three-fiber: an import of `@react-three/*` or
/// `three`, or one of R3F's intrinsic elements. Its lights are named one by
/// one: a `Light` suffix would take SVG's lighting filter primitives
/// (`<fePointLight>`, `<feSpotLight>`, `<feDistantLight>`) for R3F's, and
/// leave a DOM file that draws a glow untagged. The name ends at a space, a
/// slash or the `>`: a custom element (`<color-picker>`) is no R3F one.
static REACT_THREE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\bfrom|\bimport)\s*["'](?:@react-three/|three["'/])|<(?:mesh|group|color|fog|fogExp2|instancedMesh|points|lineSegments|primitive|ambientLight|directionalLight|pointLight|spotLight|hemisphereLight|rectAreaLight|lightProbe|[a-z]\w*(?:Geometry|Material|Camera|Helper))(?:[\s/>]|$)"#,
    )
    .expect("a valid pattern")
});

/// Whether the plugin's transform filter lets a file through (an id under
/// `node_modules`, `dist` or `build` is excluded). The plugin asks it of the
/// absolute id; oj asks it of the path as the attribute names it, so a root
/// that sits under such a directory is no reason to leave its files alone.
fn tags_file(path: &str) -> bool {
    !path.contains("node_modules") && !path.contains("/dist/") && !path.contains("/build/")
}

/// The file as the attribute names it: from the root with a leading slash,
/// else the whole path, forward slashes either way.
fn location(root: &Path, path: &Path) -> String {
    let forward = |p: &Path| p.to_string_lossy().replace('\\', "/");
    match path.strip_prefix(root) {
        Ok(rel) => format!("/{}", forward(rel)),
        Err(_) => forward(path),
    }
}

/// Whether `tags` apply to the file at `path` with `source_text` at all.
fn applies(source_text: &str, path: &Path, tags: &SourceTags) -> bool {
    tags_file(&location(&tags.root, path))
        && !tags
            .exclude
            .as_ref()
            .is_some_and(|dir| path.starts_with(dir))
        && !(tags.ignore_react_three && REACT_THREE.is_match(source_text))
}

/// Whether `tags` leave the file alone for what it uses (react-three-fiber),
/// asked of its text as the author wrote it: a rewrite that moved its imports
/// (the CJS interop's) no longer shows the plugin's pattern.
pub fn leaves_text(source_text: &str, tags: &SourceTags) -> bool {
    tags.ignore_react_three && REACT_THREE.is_match(source_text)
}

/// Whether a rewrite that keeps every line's number (the CJS interop's: a
/// statement replaced in place, the bindings on the first line) may have
/// moved an element: a line it changed holds a `<` (JSX allows a space, a
/// line break or a letter outside ASCII after it, so any `<` counts; a
/// comparison taken for a tag costs the text form, no more). When it did
/// not, the AST pass over the rewritten text finds every element at its
/// source line and column, and the text form's second parse is spared.
pub fn rewrite_may_move_an_element(source_text: &str, rewritten: &str) -> bool {
    let (mut before, mut after) = (source_text.split('\n'), rewritten.split('\n'));
    loop {
        match (before.next(), after.next()) {
            (None, None) => return false,
            (Some(was), Some(now)) if was == now || !was.contains('<') => {}
            // A changed line with a tag on it, or a line count that differs.
            _ => return true,
        }
    }
}

/// Tags the program's JSX elements on the AST. Returns how many were tagged.
pub fn apply<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    source_text: &str,
    path: &Path,
    tags: &SourceTags,
) -> usize {
    // No walk for a text with no `<`.
    if !source_text.contains('<') || !applies(source_text, path, tags) {
        return 0;
    }
    let file = location(&tags.root, path);
    let mut tagger = Tagger {
        allocator,
        source: source_text,
        attribute: allocator.alloc_str(&tags.attribute),
        file: &file,
        lines: None,
        ctx: Vec::new(),
        self_closing: Vec::new(),
        tagged: 0,
        insertions: None,
    };
    tagger.visit_program(program);
    tagger.tagged
}

/// A module tagged in its text ([`tag_text`]).
pub struct Tagged {
    /// The text with the attributes in.
    pub code: String,
    /// Where they went, in the original's lines and UTF-16 columns.
    insertions: Vec<Insertion>,
}

/// One attribute written into the text.
struct Insertion {
    /// Byte offset in the original.
    at: u32,
    /// 0-based line of the original.
    line: u32,
    /// 0-based UTF-16 column of the original.
    column: u32,
    /// UTF-16 length of what went in.
    len: u32,
    /// Its length in bytes: the walk over the generated text is by byte.
    bytes: u32,
}

impl Tagged {
    /// The segments of a map from the tagged text to the original, in
    /// generated order. A lookup takes the nearest token before a position
    /// and its column as is (a composer's `lookup_token_approx`), so one
    /// token per line would map every position of the line to column 0:
    /// there is a token at every word start of every line, with its exact
    /// original column, and one at each insertion, mapped to where it went
    /// in. One pass over the text, the insertions (ASCII, in order) skipped
    /// by their length.
    fn segments(&self, emit: &mut dyn FnMut(u32, u32, u32, u32)) {
        let mut insertions = self.insertions.iter().peekable();
        for (line, generated) in self.code.split('\n').enumerate() {
            let line = line as u32;
            emit(line, 0, line, 0);
            // Where the walk is: byte and UTF-16 column of the generated
            // line, the inserted units passed so far, the char before.
            // The first line's columns leave a byte order mark out (`line_col`):
            // the walk starts past it, uncounted.
            let bom =
                (line == 0 && generated.starts_with('\u{FEFF}')) as usize * '\u{FEFF}'.len_utf8();
            let (mut at, mut col, mut shifted) = (bom, 0u32, 0u32);
            let (mut prev, mut after_insertion) = (None::<char>, false);
            while at < generated.len() {
                if let Some(insertion) =
                    insertions.next_if(|i| i.line == line && i.column + shifted == col)
                {
                    emit(line, col, line, insertion.column);
                    at += insertion.bytes as usize;
                    col += insertion.len;
                    shifted += insertion.len;
                    after_insertion = true;
                    continue;
                }
                let Some(c) = generated[at..].chars().next() else {
                    break;
                };
                let word_start = !c.is_whitespace()
                    && prev.is_none_or(|p| {
                        !crate::sourcemap::is_word(c) || !crate::sourcemap::is_word(p)
                    });
                if (word_start || after_insertion) && col > 0 {
                    emit(line, col, line, col - shifted);
                }
                after_insertion = false;
                prev = Some(c);
                at += c.len_utf8();
                col += c.len_utf16() as u32;
            }
        }
    }

    /// The map as JSON, with the original as the source's content.
    pub fn map_json(&self, name: &str, original: &str) -> String {
        let mut mappings = String::new();
        let (mut at_line, mut prev_gen_col, mut prev_src_line, mut prev_src_col) =
            (0u32, 0i64, 0i64, 0i64);
        let mut first_segment = true;
        self.segments(&mut |line, gen_col, src_line, src_col| {
            while at_line < line {
                mappings.push(';');
                at_line += 1;
                prev_gen_col = 0;
                first_segment = true;
            }
            if !first_segment {
                mappings.push(',');
            }
            first_segment = false;
            crate::sourcemap::vlq(&mut mappings, i64::from(gen_col) - prev_gen_col);
            crate::sourcemap::vlq(&mut mappings, 0);
            crate::sourcemap::vlq(&mut mappings, i64::from(src_line) - prev_src_line);
            crate::sourcemap::vlq(&mut mappings, i64::from(src_col) - prev_src_col);
            prev_gen_col = i64::from(gen_col);
            prev_src_line = i64::from(src_line);
            prev_src_col = i64::from(src_col);
        });
        let mut json = String::with_capacity(name.len() + original.len() + mappings.len() + 80);
        json.push_str("{\"version\":3,\"sources\":[");
        crate::scan::push_json_string(&mut json, name);
        json.push_str("],\"sourcesContent\":[");
        crate::scan::push_json_string(&mut json, original);
        json.push_str("],\"names\":[],\"mappings\":");
        crate::scan::push_json_string(&mut json, &mappings);
        json.push('}');
        json
    }

    /// The map as oxc's own value, for a bundler hook.
    pub fn map(&self, name: &str, original: &str) -> oxc_sourcemap::SourceMap<'static> {
        let mut builder = oxc_sourcemap::SourceMapBuilder::default();
        let source = builder.add_source_and_content(name, original);
        self.segments(&mut |line, gen_col, src_line, src_col| {
            builder.add_token(line, gen_col, src_line, src_col, Some(source), None);
        });
        builder.into_sourcemap().into_owned()
    }
}

/// Tags the JSX elements of `source_text` in the text, as the plugin does
/// (` data-tsd-source="…"` before the element's `>` or `/>`), for a module
/// that another transform reads before oj's compile. None when nothing was
/// tagged, or the text does not parse (the plugin bails too).
pub fn tag_text(source_text: &str, path: &Path, tags: &SourceTags) -> Option<Tagged> {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx());
    // No parse for a file that carries no JSX (a `.ts`, a text with no `<`).
    if !source_type.is_jsx() || !source_text.contains('<') || !applies(source_text, path, tags) {
        return None;
    }
    let allocator = Allocator::default();
    let mut parsed = Parser::new(&allocator, source_text, source_type).parse();
    if parsed.diagnostics.errors().next().is_some() {
        return None;
    }
    let file = location(&tags.root, path);
    // The text form writes the file between double quotes, unescaped, as the
    // plugin does; a name with one in it is left alone (the AST form escapes).
    if file.contains('"') {
        return None;
    }
    let mut tagger = Tagger {
        allocator: &allocator,
        source: source_text,
        attribute: allocator.alloc_str(&tags.attribute),
        file: &file,
        lines: None,
        ctx: Vec::new(),
        self_closing: Vec::new(),
        tagged: 0,
        insertions: Some(Vec::new()),
    };
    tagger.visit_program(&mut parsed.program);
    let mut insertions = tagger.insertions.take().unwrap_or_default();
    if insertions.is_empty() {
        return None;
    }
    // An element inside another's attributes (a function's there) ends
    // before the outer's `>`: by offset, not by the walk's order.
    insertions.sort_by_key(|(insertion, _)| insertion.at);
    let mut code = String::with_capacity(source_text.len() + insertions.len() * 48);
    let mut from = 0usize;
    for (insertion, text) in &insertions {
        let at = insertion.at as usize;
        code.push_str(&source_text[from..at]);
        code.push_str(text);
        from = at;
    }
    code.push_str(&source_text[from..]);
    Some(Tagged {
        code,
        insertions: insertions
            .into_iter()
            .map(|(insertion, _)| insertion)
            .collect(),
    })
}

/// The source's lines, for the positions of its elements.
struct Lines {
    /// Byte offsets where each line starts.
    starts: Vec<u32>,
    /// All ASCII: a column is a byte offset.
    ascii: bool,
    /// The last position counted: line, byte offset, 0-based UTF-16 column.
    last: (usize, u32, usize),
}

/// Where the walk is: inside a function body (elements are tagged, and the
/// function's props name decides the spread rule) or not.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    tagging: bool,
    props: Option<&'a str>,
}

const OUTSIDE: Ctx<'static> = Ctx {
    tagging: false,
    props: None,
};

struct Tagger<'a, 'b> {
    allocator: &'a Allocator,
    source: &'b str,
    /// The attribute's name, in the arena (one copy for every element).
    attribute: &'a str,
    file: &'b str,
    /// The lines of the source, built on the first tag.
    lines: Option<Lines>,
    ctx: Vec<Ctx<'a>>,
    /// Whether each element being walked closes itself (`<a />`).
    self_closing: Vec<bool>,
    tagged: usize,
    /// Text mode: the attributes and where they go, in place of a change to
    /// the AST.
    insertions: Option<Vec<(Insertion, String)>>,
}

/// The plugin's `getPropsName`: a plain identifier first parameter, or the
/// rest of a destructured one. A default value or a rest parameter is
/// neither.
fn props_name<'a>(params: &FormalParameters<'a>) -> Option<&'a str> {
    let first = params.items.first()?;
    // A default value makes the parameter an AssignmentPattern to the plugin,
    // and an accessibility modifier or `readonly` a TSParameterProperty:
    // neither is an Identifier it reads a name from.
    if first.initializer.is_some() || first.has_modifier() {
        return None;
    }
    match &first.pattern {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
        BindingPattern::ObjectPattern(pattern) => {
            let rest = pattern.rest.as_ref()?;
            match &rest.argument {
                BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `Fragment` or `React.Fragment` (the plugin's `getNameOfElement` check).
fn is_fragment(name: &JSXElementName<'_>) -> bool {
    match name {
        JSXElementName::Identifier(id) => id.name == "Fragment",
        JSXElementName::IdentifierReference(id) => id.name == "Fragment",
        JSXElementName::MemberExpression(member) => {
            member.property.name == "Fragment"
                && matches!(
                    &member.object,
                    JSXMemberExpressionObject::IdentifierReference(id) if id.name == "React"
                )
        }
        _ => false,
    }
}

impl<'a> Tagger<'a, '_> {
    fn current(&self) -> Ctx<'a> {
        self.ctx.last().copied().unwrap_or(OUTSIDE)
    }

    /// The plugin's `shouldTransform`.
    fn should_tag(&self, element: &JSXOpeningElement<'a>, props: Option<&str>) -> bool {
        if is_fragment(&element.name) {
            return false;
        }
        for item in &element.attributes {
            match item {
                JSXAttributeItem::Attribute(attribute) => {
                    if let JSXAttributeName::Identifier(id) = &attribute.name {
                        if id.name == self.attribute {
                            return false;
                        }
                    }
                }
                JSXAttributeItem::SpreadAttribute(spread) => {
                    if let Expression::Identifier(id) = &spread.argument {
                        if props == Some(id.name.as_str()) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// 1-based line and 1-based UTF-16 column of a byte offset. The
    /// elements come in source order, so the units are counted on from the
    /// last position on the same line, not from the line's start each time
    /// (a long line with many elements would be quadratic).
    fn line_col(&mut self, offset: u32) -> (usize, usize) {
        let source = self.source;
        let lines = self.lines.get_or_insert_with(|| {
            let mut starts = vec![0u32];
            starts.extend(
                source
                    .bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i as u32 + 1),
            );
            Lines {
                starts,
                ascii: source.is_ascii(),
                last: (0, 0, 0),
            }
        });
        let line = lines.starts.partition_point(|&start| start <= offset);
        let mut start = lines.starts[line - 1];
        // A byte order mark is no column of the first line: the plugin counts
        // it (Vite hands a pre transform the text as read), an editor does
        // not, and the tag is for the editor. The first
        // line's columns count past it.
        if line == 1 && source.starts_with('\u{FEFF}') {
            start = '\u{FEFF}'.len_utf8() as u32;
        }
        let column = if lines.ascii {
            offset.saturating_sub(start) as usize
        } else {
            let (from, from_column) = match lines.last {
                (last_line, last_offset, last_column)
                    if last_line == line && last_offset <= offset =>
                {
                    (last_offset, last_column)
                }
                _ => (start, 0),
            };
            let column = from_column
                + source[from as usize..offset as usize]
                    .encode_utf16()
                    .count();
            lines.last = (line, offset, column);
            column
        };
        (line, column + 1)
    }

    fn tag(&mut self, element: &mut JSXOpeningElement<'a>) {
        let (line, column) = self.line_col(element.span.start);
        self.tagged += 1;
        if self.insertions.is_some() {
            // Before `>`, or before the `/` of a self-closing element (the
            // plugin's `/>`; `<a / >` keeps its spacing), as the plugin
            // appends it.
            let end = element.span.end as usize;
            let at = if self.self_closing.last().copied().unwrap_or(false) {
                self.closing_slash(element).unwrap_or(end - 1)
            } else {
                end - 1
            };
            let text = format!(" {}=\"{}:{line}:{column}\"", self.attribute, self.file);
            let (line, column) = self.line_col(at as u32);
            let insertion = Insertion {
                at: at as u32,
                line: line as u32 - 1,
                column: column as u32 - 1,
                len: text.encode_utf16().count() as u32,
                bytes: text.len() as u32,
            };
            if let Some(insertions) = self.insertions.as_mut() {
                insertions.push((insertion, text));
            }
            return;
        }
        let ast = AstBuilder::new(self.allocator);
        let value: &'a str = self
            .allocator
            .alloc_str(&format!("{}:{line}:{column}", self.file));
        let name = JSXAttributeName::new_identifier(SPAN, self.attribute, &ast);
        let value = JSXAttributeValue::new_string_literal(SPAN, value, None, &ast);
        element.attributes.push(JSXAttributeItem::new_attribute(
            SPAN,
            name,
            Some(value),
            &ast,
        ));
    }

    /// The byte offset of the `/` of a self-closing element: forward from
    /// its last attribute (or its name), past whitespace and comments.
    fn closing_slash(&self, element: &JSXOpeningElement<'a>) -> Option<usize> {
        let from = element
            .attributes
            .last()
            .map(|attribute| attribute.span().end)
            .or_else(|| element.type_arguments.as_ref().map(|t| t.span.end))
            .unwrap_or_else(|| element.name.span().end) as usize;
        let end = element.span.end as usize - 1;
        let mut at = from;
        while at < end {
            let rest = &self.source[at..end];
            let c = rest.chars().next()?;
            let skip = if c.is_whitespace() {
                c.len_utf8()
            } else if rest.starts_with("//") {
                rest.find('\n')?
            } else if let Some(comment) = rest.strip_prefix("/*") {
                comment.find("*/")? + 4
            } else if c == '/' {
                return Some(at);
            } else {
                return None;
            };
            at += skip;
        }
        None
    }

    /// A function: its parameters are nobody's (the plugin collects from
    /// the body alone), its body is its own. `this_param`: a TypeScript
    /// `this` parameter, which the plugin reads as the first parameter.
    fn visit_params_and_body(
        &mut self,
        params: &mut FormalParameters<'a>,
        this_param: bool,
        body: impl FnOnce(&mut Self),
    ) {
        let props = if this_param {
            Some("this")
        } else {
            props_name(params)
        };
        self.ctx.push(Ctx {
            tagging: false,
            props,
        });
        self.visit_formal_parameters(params);
        self.ctx.pop();
        self.ctx.push(Ctx {
            tagging: true,
            props,
        });
        body(self);
        self.ctx.pop();
    }
}

impl<'a> VisitMut<'a> for Tagger<'a, '_> {
    fn visit_function(&mut self, it: &mut Function<'a>, _flags: ScopeFlags) {
        let Function {
            params,
            body,
            this_param,
            ..
        } = it;
        self.visit_params_and_body(params, this_param.is_some(), |tagger| {
            if let Some(body) = body {
                tagger.visit_function_body(body);
            }
        });
    }

    fn visit_arrow_function_expression(&mut self, it: &mut ArrowFunctionExpression<'a>) {
        let ArrowFunctionExpression { params, body, .. } = it;
        self.visit_params_and_body(params, false, |tagger| {
            tagger.visit_arrow_function_body(body)
        });
    }

    fn visit_jsx_element(&mut self, it: &mut JSXElement<'a>) {
        self.self_closing.push(it.closing_element.is_none());
        walk_mut::walk_jsx_element(self, it);
        self.self_closing.pop();
    }

    fn visit_jsx_opening_element(&mut self, it: &mut JSXOpeningElement<'a>) {
        let ctx = self.current();
        if ctx.tagging && self.should_tag(it, ctx.props) {
            self.tag(it);
        }
        // The plugin collects no element from inside an element's
        // attributes; a function in there is a boundary of its own.
        self.ctx.push(Ctx {
            tagging: false,
            props: ctx.props,
        });
        walk_mut::walk_jsx_opening_element(self, it);
        self.ctx.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_ast::ast::JSXMemberExpression;
    use oxc_ast_visit::{walk, Visit};

    fn member_object_name(object: &JSXMemberExpressionObject<'_>) -> String {
        match object {
            JSXMemberExpressionObject::IdentifierReference(id) => id.name.to_string(),
            JSXMemberExpressionObject::MemberExpression(member) => member_name(member),
            JSXMemberExpressionObject::ThisExpression(_) => "this".to_string(),
        }
    }

    fn member_name(member: &JSXMemberExpression<'_>) -> String {
        format!(
            "{}.{}",
            member_object_name(&member.object),
            member.property.name
        )
    }

    /// The plugin's `getNameOfElement`.
    fn element_name(name: &JSXElementName<'_>) -> String {
        match name {
            JSXElementName::Identifier(id) => id.name.to_string(),
            JSXElementName::IdentifierReference(id) => id.name.to_string(),
            JSXElementName::NamespacedName(ns) => {
                format!("{}:{}", ns.namespace.name, ns.name.name)
            }
            JSXElementName::MemberExpression(member) => member_name(member),
            JSXElementName::ThisExpression(_) => "this".to_string(),
        }
    }

    /// `(element name, attribute value)` of every tagged element, in source
    /// order, after tagging `source` as `/app/<file>`.
    fn tagged(source: &str, file: &str, tags: &SourceTags) -> Vec<(String, String)> {
        let allocator = Allocator::default();
        let path = Path::new("/app").join(file);
        let source_type = SourceType::from_path(&path).unwrap();
        let mut parsed = Parser::new(&allocator, source, source_type).parse();
        assert_eq!(parsed.diagnostics.errors().count(), 0, "{source}");
        apply(&allocator, &mut parsed.program, source, &path, tags);
        struct Collect(Vec<(String, String)>);
        impl<'a> Visit<'a> for Collect {
            fn visit_jsx_element(&mut self, it: &JSXElement<'a>) {
                for item in &it.opening_element.attributes {
                    if let JSXAttributeItem::Attribute(attribute) = item {
                        if let (
                            JSXAttributeName::Identifier(id),
                            Some(JSXAttributeValue::StringLiteral(lit)),
                        ) = (&attribute.name, &attribute.value)
                        {
                            if id.name == DEFAULT_ATTRIBUTE {
                                self.0.push((
                                    element_name(&it.opening_element.name),
                                    crate::lit_str(lit.value).to_string(),
                                ));
                            }
                        }
                    }
                }
                walk::walk_jsx_element(self, it);
            }
        }
        let mut collect = Collect(Vec::new());
        collect.visit_program(&parsed.program);
        collect.0
    }

    fn app() -> SourceTags {
        SourceTags::new("/app")
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    // The vectors below are the plugin's own test cases
    // (`inject-source.test.ts` of @tanstack/devtools-bundler-core), with the
    // file written from the root as the plugin writes it under a cwd.

    #[test]
    fn fragments_are_not_tagged_but_their_children_are() {
        let source =
            "\n      function test() {\n        return <><div>Hello</div></>\n      }\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:3:18")])
        );
        let source = "\n      function test() {\n        return <Fragment><div>Hello</div></Fragment>\n      }\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:3:26")])
        );
        let source = "\n      function test() {\n        return <React.Fragment><div>Hello</div></React.Fragment>\n      }\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:3:32")])
        );
    }

    #[test]
    fn a_function_expression_in_a_call_is_tagged_by_its_own_props() {
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function() { return <div>Hello World</div> },\n      })\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:3:38")])
        );
        // Its props spread onto the element: the caller's tag is the one.
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function(props) { return <div {...props}>Hello World</div> },\n      })\n        ";
        assert_eq!(tagged(source, "test.jsx", &app()), pairs(&[]));
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function({ ...props }) { return <div {...props}>Hello World</div> },\n      })\n        ";
        assert_eq!(tagged(source, "test.jsx", &app()), pairs(&[]));
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function({ ...rest }) { return <div {...rest}>Hello World</div> },\n      })\n        ";
        assert_eq!(tagged(source, "test.jsx", &app()), pairs(&[]));
        // Another spread is not the props.
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function({ ...rest }) { return <div {...other}><span {...rest} /></div> },\n      })\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:3:49")])
        );
    }

    #[test]
    fn nested_functions_keep_their_own_props_and_an_element_is_tagged_once() {
        let source = "\n      function Parent({ ...props }) {\n        function Child({ ...props }) {\n          return <div   />\n        }\n        return <Child {...props} />\n      }\n        ";
        assert_eq!(
            tagged(source, "test.jsx", &app()),
            pairs(&[("div", "/test.jsx:4:18")])
        );
        let source = "\n\n        import Custom from \"external\";\n\nfunction test({...props })  {\n  return <Custom children={props.children} />\n}\n  ";
        assert_eq!(
            tagged(source, "test.tsx", &app()),
            pairs(&[("Custom", "/test.tsx:6:10")])
        );
        // The inner arrow forwards its own props: the outer function's name
        // does not reach it, so nothing is tagged.
        let source = "\nconst Outer = (props) => {\n  const Inner = (innerProps) => <span {...innerProps} />\n  return <Inner {...props} />\n}\n        ";
        assert_eq!(tagged(source, "nested.jsx", &app()), pairs(&[]));
    }

    #[test]
    fn the_props_rule_reads_the_first_parameter_as_the_plugin_does() {
        // A default value is no props name (an AssignmentPattern), so the
        // spread is tagged; `this.props` is never the props name.
        let source = "function A({ ...rest } = {}) { return <div {...rest} />; }\nclass B { render() { return <p {...this.props} />; } }\n";
        assert_eq!(
            tagged(source, "a.jsx", &app()),
            pairs(&[("div", "/a.jsx:1:39"), ("p", "/a.jsx:2:29")])
        );
        // JSX in a parameter's default is no function's: not tagged.
        let source = "function Button({ icon = <DefaultIcon />, label }) {\n  return <b>{icon}{label}</b>;\n}\n";
        assert_eq!(
            tagged(source, "b.jsx", &app()),
            pairs(&[("b", "/b.jsx:2:10")])
        );
    }

    #[test]
    fn every_kind_of_function_is_a_body_to_tag_in() {
        let source = "class A {\n  render = () => <div />;\n  get view() { return <i />; }\n}\nconst o = { m() { return <u />; } };\nasync function f() { return <s />; }\nfunction* g() { yield <q />; }\n";
        assert_eq!(
            tagged(source, "k.jsx", &app()),
            pairs(&[
                ("div", "/k.jsx:2:18"),
                ("i", "/k.jsx:3:23"),
                ("u", "/k.jsx:5:26"),
                ("s", "/k.jsx:6:29"),
                ("q", "/k.jsx:7:23"),
            ])
        );
    }

    #[test]
    fn module_level_jsx_and_jsx_in_attributes_are_not_tagged() {
        let source = "const x = <div />;\nfunction A() {\n  return <Foo icon={<Icon />} render={() => <b />} />;\n}\n";
        assert_eq!(
            tagged(source, "a.jsx", &app()),
            pairs(&[("Foo", "/a.jsx:3:10"), ("b", "/a.jsx:3:45")])
        );
    }

    #[test]
    fn an_element_already_tagged_keeps_its_tag_and_classes_and_members_count() {
        let source = "class A extends React.Component {\n  render() {\n    return <Menu.Item data-tsd-source=\"kept\"><ui:x /></Menu.Item>;\n  }\n}\n";
        assert_eq!(
            tagged(source, "a.tsx", &app()),
            pairs(&[("Menu.Item", "kept"), ("ui:x", "/a.tsx:3:46")])
        );
    }

    #[test]
    fn columns_count_utf16_units_and_lines_are_one_based() {
        let source = "\nconst label = \"🚀 launch\"\nfunction Comp() {\n  return <div />\n}\n";
        assert_eq!(
            tagged(source, "emoji.jsx", &app()),
            pairs(&[("div", "/emoji.jsx:4:10")])
        );
        let source = "\n// 中文注释\nfunction Comp() {\n  return <button />\n}\n";
        assert_eq!(
            tagged(source, "cjk.jsx", &app()),
            pairs(&[("button", "/cjk.jsx:4:10")])
        );
        // On the line itself: an emoji is two units, so the column moves by two.
        let source = "function Comp() {\n  return [\"🚀\", <i />];\n}\n";
        assert_eq!(
            tagged(source, "line.jsx", &app()),
            pairs(&[("i", "/line.jsx:2:17")])
        );
        // CRLF: a line ends at `\n`, the `\r` before it is the line's.
        let source = "function A() {\r\n  return <div />;\r\n}\r\n";
        assert_eq!(
            tagged(source, "crlf.jsx", &app()),
            pairs(&[("div", "/crlf.jsx:2:10")])
        );
    }

    #[test]
    fn files_the_plugins_filter_excludes_and_react_three_files_are_left_alone() {
        let source = "function A() { return <div />; }\n";
        for file in ["node_modules/pkg/a.jsx", "dist/a.jsx", "build/a.jsx"] {
            assert_eq!(tagged(source, file, &app()), pairs(&[]), "{file}");
        }
        assert_eq!(
            tagged(source, "src/dist-info.jsx", &app()),
            pairs(&[("div", "/src/dist-info.jsx:1:23")])
        );
        let three =
            "import { Canvas } from \"@react-three/fiber\";\nfunction A() { return <mesh />; }\n";
        assert_eq!(
            tagged(three, "src/Scene.jsx", &app()),
            pairs(&[("mesh", "/src/Scene.jsx:2:23")])
        );
        let mut ignoring = app();
        ignoring.ignore_react_three = true;
        assert_eq!(tagged(three, "src/Scene.jsx", &ignoring), pairs(&[]));
        assert_eq!(
            tagged(source, "src/A.jsx", &ignoring),
            pairs(&[("div", "/src/A.jsx:1:23")])
        );
        // By its elements alone: R3F's lights, not SVG's lighting filter
        // primitives, which a DOM file draws a glow with.
        let light = "function A() { return <pointLight />; }\n";
        assert_eq!(tagged(light, "src/Light.jsx", &ignoring), pairs(&[]));
        let glow = "function A() { return <filter><feDistantLight /></filter>; }\n";
        assert_eq!(
            tagged(glow, "src/Glow.jsx", &ignoring),
            pairs(&[
                ("filter", "/src/Glow.jsx:1:23"),
                ("feDistantLight", "/src/Glow.jsx:1:31")
            ])
        );
        let custom = "function A() { return <color-picker />; }\n";
        assert_eq!(
            tagged(custom, "src/Pick.jsx", &ignoring),
            pairs(&[("color-picker", "/src/Pick.jsx:1:23")])
        );
        // oj's own files, under its cache.
        let mut excluding = app();
        excluding.exclude = Some(PathBuf::from("/app/.oj-cache"));
        assert_eq!(
            tagged(source, ".oj-cache/v1/start/client-entry.jsx", &excluding),
            pairs(&[])
        );
        assert_eq!(
            tagged(source, "src/A.jsx", &excluding),
            pairs(&[("div", "/src/A.jsx:1:23")])
        );
    }

    #[test]
    fn the_text_form_writes_what_the_plugin_writes() {
        let strip = |s: &str| s.split_whitespace().collect::<String>();
        let source = "\n      export const Route = createFileRoute(\"/test\")({\n      component: function() { return <div>Hello World</div> },\n      })\n        ";
        let tagged = tag_text(source, Path::new("/app/test.jsx"), &app()).unwrap();
        assert_eq!(
            strip(&tagged.code),
            strip("\n      export const Route = createFileRoute(\"/test\")({\n      component: function() { return <div data-tsd-source=\"/test.jsx:3:38\">Hello World</div> },\n      })\n        ")
        );
        // Before the `/` of a self-closing element, as the plugin appends
        // it; a space before the `/` stays where it was.
        let tagged = tag_text(
            "function A() { return <b />; }\n",
            Path::new("/app/a.jsx"),
            &app(),
        )
        .unwrap();
        assert_eq!(
            tagged.code,
            "function A() { return <b  data-tsd-source=\"/a.jsx:1:23\"/>; }\n"
        );
        let tagged = tag_text(
            "function A() { return <b / >; }\n",
            Path::new("/app/a.jsx"),
            &app(),
        )
        .unwrap();
        assert_eq!(
            tagged.code,
            "function A() { return <b  data-tsd-source=\"/a.jsx:1:23\"/ >; }\n"
        );
        assert!(tag_text("const x = <div />;\n", Path::new("/app/a.jsx"), &app()).is_none());
    }

    #[test]
    fn the_text_forms_map_keeps_every_column_after_an_insertion() {
        // Two tags on one line, an emoji before an element on another, an
        // untouched line: every word keeps its own column, and a position
        // inside a tag is the tag's.
        let source = "function A() { return <div><b>x</b></div>; }\nconst later = \"🚀\", el = () => <i />;\nconst last = 1;\n";
        let tagged = tag_text(source, Path::new("/app/a.jsx"), &app()).unwrap();
        let col16 = |text: &str, needle: &str| {
            let at = text
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} in {text:?}"));
            text[..at].encode_utf16().count() as u32
        };
        let src: Vec<&str> = source.lines().collect();
        assert_eq!(
            tagged.code,
            format!(
                "function A() {{ return <div data-tsd-source=\"/a.jsx:1:23\"><b data-tsd-source=\"/a.jsx:1:28\">x</b></div>; }}\nconst later = \"🚀\", el = () => <i  data-tsd-source=\"/a.jsx:2:{}\"/>;\nconst last = 1;\n",
                col16(src[1], "<i") + 1
            )
        );
        let json = tagged.map_json("/app/a.jsx", source);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let table = map.generate_lookup_table();
        let at = |line: u32, col: u32| {
            let token = map.lookup_token(&table, line, col).unwrap();
            (token.get_src_line(), token.get_src_col())
        };
        let gen: Vec<&str> = tagged.code.lines().collect();
        // Line 1: before, between and after the two tags, each word its own.
        for (in_tagged, in_source) in [
            ("return", "return"),
            ("<div", "<div"),
            ("<b ", "<b>"),
            ("x</b>", "x</b>"),
            ("</div>", "</div>"),
            ("; }", "; }"),
        ] {
            assert_eq!(
                at(0, col16(gen[0], in_tagged)),
                (0, col16(src[0], in_source)),
                "{in_source} ({json})"
            );
        }
        // Inside a tag: where it went in, the `>` it stands before.
        let tag = col16(gen[0], " data-tsd-source");
        assert_eq!(at(0, tag + 5), (0, col16(src[0], "><b>")));
        // Line 2, after an emoji: UTF-16 columns. Line 3 untouched.
        for needle in ["el", "=>", "<i", "/>;"] {
            assert_eq!(
                at(1, col16(gen[1], needle)),
                (1, col16(src[1], needle)),
                "{needle}"
            );
        }
        assert_eq!(at(2, col16(gen[2], "last")), (2, col16(src[2], "last")));
        assert_eq!(at(2, col16(gen[2], "1;")), (2, col16(src[2], "1;")));
        // oxc's own value carries the same tokens.
        let tokens = |map: &oxc_sourcemap::SourceMap| {
            map.get_tokens()
                .map(|t| {
                    (
                        t.get_dst_line(),
                        t.get_dst_col(),
                        t.get_src_line(),
                        t.get_src_col(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(tokens(&tagged.map("/app/a.jsx", source)), tokens(&map));
    }

    #[test]
    fn a_file_outside_the_root_is_named_whole_and_the_attribute_name_is_the_options() {
        let source = "function A() { return <div />; }\n";
        let allocator = Allocator::default();
        let path = Path::new("/elsewhere/A.jsx");
        let mut parsed = Parser::new(&allocator, source, SourceType::jsx()).parse();
        let mut tags = app();
        tags.attribute = "data-src".to_string();
        assert_eq!(
            apply(&allocator, &mut parsed.program, source, path, &tags),
            1
        );
        let code = oxc_codegen::Codegen::new().build(&parsed.program).code;
        assert!(
            code.contains("data-src=\"/elsewhere/A.jsx:1:23\""),
            "{code}"
        );
    }

    #[test]
    fn a_spread_of_a_member_or_of_another_name_is_not_the_props() {
        // The plugin's rule reads a spread of the props identifier itself.
        let source = "function A(props) { return <div {...props.x}><b {...props} /><i {...other} /></div>; }\n";
        let col = |needle: &str| source.find(needle).unwrap() + 1;
        assert_eq!(
            tagged(source, "a.jsx", &app()),
            pairs(&[
                ("div", &format!("/a.jsx:1:{}", col("<div"))),
                ("i", &format!("/a.jsx:1:{}", col("<i"))),
            ])
        );
    }

    #[test]
    fn jsx_in_a_nested_function_goes_by_that_functions_props() {
        // The inner arrow's `item` is its props: its spread is left, while a
        // spread of the outer function's props in there is not the inner's.
        let source = "function List(props) {\n  return <ul {...props}>{props.items.map((item) => <li {...item}><i {...props} /></li>)}</ul>;\n}\n";
        let col = |needle: &str| source.lines().nth(1).unwrap().find(needle).unwrap() + 1;
        assert_eq!(
            tagged(source, "l.jsx", &app()),
            pairs(&[("i", &format!("/l.jsx:2:{}", col("<i")))])
        );
    }

    #[test]
    fn the_tag_is_the_last_attribute_after_a_spread_as_the_plugin_appends_it() {
        let source = "function A() { return <div a=\"1\" {...other} />; }\n";
        let path = Path::new("/app/a.jsx");
        // The AST form.
        let allocator = Allocator::default();
        let mut parsed = Parser::new(&allocator, source, SourceType::jsx()).parse();
        assert_eq!(
            apply(&allocator, &mut parsed.program, source, path, &app()),
            1
        );
        let code = oxc_codegen::Codegen::new().build(&parsed.program).code;
        let (spread, tag) = (
            code.find("{...other}").unwrap(),
            code.find("data-tsd-source=").unwrap(),
        );
        assert!(spread < tag, "{code}");
        // The text form.
        assert_eq!(
            tag_text(source, path, &app()).unwrap().code,
            "function A() { return <div a=\"1\" {...other}  data-tsd-source=\"/a.jsx:1:23\"/>; }\n"
        );
    }

    #[test]
    fn typescript_syntax_around_an_element_keeps_its_position() {
        let source = "const A = <T,>(p: T) => <div />;\nfunction B(): JSX.Element { return (<i /> as any)!; }\nclass C { declare x: number; m = (): JSX.Element => <u />; }\n";
        let col =
            |line: usize, needle: &str| source.lines().nth(line).unwrap().find(needle).unwrap() + 1;
        assert_eq!(
            tagged(source, "t.tsx", &app()),
            pairs(&[
                ("div", &format!("/t.tsx:1:{}", col(0, "<div"))),
                ("i", &format!("/t.tsx:2:{}", col(1, "<i"))),
                ("u", &format!("/t.tsx:3:{}", col(2, "<u"))),
            ])
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_left_alone_as_the_plugin_leaves_it() {
        assert!(tag_text(
            "function A( { return <div />; }\n",
            Path::new("/app/a.jsx"),
            &app()
        )
        .is_none());
        // And a file with nothing to tag.
        assert!(tag_text("export const x = 1;\n", Path::new("/app/x.jsx"), &app()).is_none());
    }

    #[test]
    fn a_comment_before_a_self_closing_elements_slash_is_passed_over() {
        let tags = app();
        let path = Path::new("/app/a.jsx");
        let cases = [
            (
                "const A = () => <a / /*c*/ >;\n",
                "const A = () => <a  data-tsd-source=\"/a.jsx:1:17\"/ /*c*/ >;\n",
            ),
            (
                "const A = () => <a /\n//c\n>;\n",
                "const A = () => <a  data-tsd-source=\"/a.jsx:1:17\"/\n//c\n>;\n",
            ),
            (
                "const A = () => <a b=\"1\" /* c */ />;\n",
                "const A = () => <a b=\"1\" /* c */  data-tsd-source=\"/a.jsx:1:17\"/>;\n",
            ),
            (
                "const A = () => <a/>;\n",
                "const A = () => <a data-tsd-source=\"/a.jsx:1:17\"/>;\n",
            ),
        ];
        for (source, expected) in cases {
            let tagged = tag_text(source, path, &tags).unwrap();
            assert_eq!(tagged.code, expected);
            // What came out parses again.
            let allocator = Allocator::default();
            let parsed = Parser::new(&allocator, &tagged.code, SourceType::jsx()).parse();
            assert_eq!(parsed.diagnostics.errors().count(), 0, "{}", tagged.code);
        }
        // A type argument is not the last attribute.
        let tagged = tag_text(
            "const A = () => <B<T> />;\n",
            Path::new("/app/a.tsx"),
            &tags,
        )
        .unwrap();
        assert_eq!(
            tagged.code,
            "const A = () => <B<T>  data-tsd-source=\"/a.tsx:1:17\"/>;\n"
        );
    }

    #[test]
    fn a_typescript_this_parameter_is_the_first_parameter_to_the_plugin() {
        // The plugin reads the parameter list as TypeScript's ESTree prints
        // it, with `this` first: `props` is not the props name here.
        let source = "function f(this: Window, props: P) { return <div {...props} />; }\nfunction g(props: P) { return <div {...props} />; }\n";
        assert_eq!(
            tagged(source, "t.tsx", &app()),
            pairs(&[("div", "/t.tsx:1:45")])
        );
    }

    #[test]
    fn a_byte_order_mark_is_not_a_column_of_the_first_line() {
        let source = "\u{FEFF}const A = () => <a />;\nconst B = () => <b />;\n";
        assert_eq!(
            tagged(source, "bom.jsx", &app()),
            pairs(&[("a", "/bom.jsx:1:17"), ("b", "/bom.jsx:2:17")])
        );
    }

    #[test]
    fn the_text_forms_map_walks_an_insertion_by_its_bytes() {
        // A file name outside ASCII: the insertion is longer in bytes than in
        // UTF-16 units, and the walk after it must not land inside a character.
        let source = "const A = () => <div><i /></div>;\n";
        let path = Path::new("/app/src/コンポーネント.tsx");
        let tagged = tag_text(source, path, &app()).unwrap();
        assert!(
            tagged
                .code
                .contains("<div data-tsd-source=\"/src/コンポーネント.tsx:1:17\">"),
            "{}",
            tagged.code
        );
        let json = tagged.map_json("/app/src/コンポーネント.tsx", source);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let table = map.generate_lookup_table();
        let col16 = |text: &str, needle: &str| {
            text[..text.find(needle).unwrap()].encode_utf16().count() as u32
        };
        let generated = tagged.code.lines().next().unwrap();
        for needle in ["<i", "</div>", ";"] {
            let token = map
                .lookup_token(&table, 0, col16(generated, needle))
                .unwrap();
            assert_eq!(
                (token.get_src_line(), token.get_src_col()),
                (0, col16(source, needle)),
                "{needle} ({json})"
            );
        }
    }

    #[test]
    fn a_rewrite_that_keeps_the_lines_moves_an_element_only_on_a_changed_line_with_one() {
        let hoisted_above = (
            "import kit from \"plain-cjs\";\nexport const App = () => <div>{kit.a}</div>;\n",
            "import __ojcjs from \"/deps/plain-cjs.js\"; const kit = __ojcjs.default;\nexport const App = () => <div>{kit.a}</div>;\n",
        );
        assert!(!rewrite_may_move_an_element(
            hoisted_above.0,
            hoisted_above.1
        ));
        let same_line = (
            "import kit from \"plain-cjs\"; export const App = () => <div>{kit.a}</div>;\n",
            "import __ojcjs from \"/deps/plain-cjs.js\"; const kit = __ojcjs.default; export const App = () => <div>{kit.a}</div>;\n",
        );
        assert!(rewrite_may_move_an_element(same_line.0, same_line.1));
        // A comparison passes for a tag: the text form, never an element missed.
        assert!(rewrite_may_move_an_element(
            "import a from \"b\"; if (a <b) {}\n",
            "import __ojcjs from \"b\"; if (a <b) {}\n"
        ));
        // A line count that differs moves every later line.
        assert!(rewrite_may_move_an_element(
            "import a from \"b\";\nconst el = <div />;\n",
            "const a = 1;\nimport a from \"b\";\nconst el = <div />;\n"
        ));
        assert!(!rewrite_may_move_an_element(
            "const x = 1;\n",
            "const x = 1;\n"
        ));
    }

    #[test]
    fn the_filter_reads_the_path_from_the_root_and_a_name_the_text_form_cannot_quote_is_left() {
        // A root under a `build` directory: its files are tagged, its own
        // `dist` is not; a file name with a double quote has no text form.
        let under_build = SourceTags::new("/home/u/build/app");
        let source = "const A = () => <div />;\n";
        assert!(tag_text(
            source,
            Path::new("/home/u/build/app/src/A.tsx"),
            &under_build
        )
        .is_some());
        assert!(tag_text(
            source,
            Path::new("/home/u/build/app/dist/A.tsx"),
            &under_build
        )
        .is_none());
        assert!(tag_text(source, Path::new("/app/src/a\"b.tsx"), &app()).is_none());
        let mut r3f = app();
        r3f.ignore_react_three = true;
        assert!(leaves_text(
            "import { Canvas } from \"@react-three/fiber\";\n",
            &r3f
        ));
        assert!(!leaves_text(
            "import { Canvas } from \"@react-three/fiber\";\n",
            &app()
        ));
    }

    #[test]
    fn a_file_with_no_jsx_is_not_parsed_in_the_text_form() {
        // A TypeScript file has no JSX, whatever its `<`; a text with no
        // `<` has none either: no parse, no insertion. (A `.js` is parsed
        // without JSX by oj's compile as well.)
        let tags = app();
        assert!(tag_text(
            "export const x = <T,>(v: T) => v;\nconst y = a < b;\n",
            Path::new("/app/x.ts"),
            &tags
        )
        .is_none());
        assert!(tag_text("export const x = 1;\n", Path::new("/app/x.tsx"), &tags).is_none());
    }
    // Paste into `mod tests` of crates/oj_compiler/src/source_tags.rs.

    // ---- bugs (fail today) ----

    #[test]
    fn a_typescript_parameter_property_is_no_props_name_to_the_plugin() {
        // `constructor(private props)` is a TSParameterProperty in the ESTree
        // the plugin reads, not an Identifier: `getPropsName` is null and the
        // spread of `props` is tagged (the real plugin: 1:53 and 2:54).
        let source = "class K { constructor(private props: P) { this.el = <div {...props} />; } }\nclass R { constructor(readonly props: P) { this.el = <div {...props} />; } }\n";
        assert_eq!(
            tagged(source, "k.tsx", &app()),
            pairs(&[("div", "/k.tsx:1:53"), ("div", "/k.tsx:2:54")])
        );
    }

    #[test]
    fn the_text_forms_map_passes_a_byte_order_mark_as_the_tags_columns_do() {
        // The tag's columns leave the mark out of the first line; the map's walk
        // over the generated text must count it the same way, or the first
        // insertion is never met and every insertion after it stays pending.
        let source = "\u{FEFF}const A = () => <a />;\r\nconst B = () => <b />;\r\n";
        let tagged = tag_text(source, Path::new("/app/bom.jsx"), &app()).unwrap();
        assert!(
            tagged
                .code
                .contains("<a  data-tsd-source=\"/bom.jsx:1:17\"/>")
                && tagged
                    .code
                    .contains("<b  data-tsd-source=\"/bom.jsx:2:17\"/>"),
            "{}",
            tagged.code
        );
        let json = tagged.map_json("/app/bom.jsx", source);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let table = map.generate_lookup_table();
        let col16 = |text: &str, needle: &str| {
            text[..text.find(needle).unwrap()].encode_utf16().count() as u32
        };
        let at = |line: u32, col: u32| {
            let token = map.lookup_token(&table, line, col).unwrap();
            (token.get_src_line(), token.get_src_col())
        };
        let (src, gen): (Vec<&str>, Vec<&str>) =
            (source.lines().collect(), tagged.code.lines().collect());
        // The second line, which the mark has nothing to do with.
        for needle in ["const B", "<b", "/>;"] {
            assert_eq!(
                at(1, col16(gen[1], needle)),
                (1, col16(src[1], needle)),
                "{needle} ({json})"
            );
        }
        // The first line: what follows the tag is three columns from the `<a`,
        // whichever way the mark is counted.
        let (open, close) = (at(0, col16(gen[0], "<a")).1, at(0, col16(gen[0], "/>;")).1);
        assert_eq!(
            close - open,
            col16(src[0], "/>;") - col16(src[0], "<a"),
            "{json}"
        );
    }

    #[test]
    fn a_tag_the_rewrite_moves_is_seen_whatever_follows_its_angle_bracket() {
        // The interop puts its bindings on the first line. JSX allows a space,
        // a line break or a letter outside ASCII after `<` (the plugin tags each
        // at the `<`): such a line, changed, moves the element.
        let bindings = "import __ojcjs from \"/deps/cjs.js\"; const k = __ojcjs.default;";
        for tail in [
            " const A = () => < div />;\n",
            " const A = () => <Ünterschrift />;\n",
            " const A = () => <\n  div/>;\n",
        ] {
            let source = format!("import k from \"cjs\";{tail}");
            let rewritten = format!("{bindings}{tail}");
            assert!(
                rewrite_may_move_an_element(&source, &rewritten),
                "{source:?}"
            );
        }
    }

    // ---- coverage (pass today) ----

    #[test]
    fn only_a_line_feed_ends_a_line_as_in_the_plugins_offset_mapping() {
        // The plugin counts lines by `\n` alone: a file with `\r` or U+2028 line
        // terminators is one line to it, its columns counted across them.
        assert_eq!(
            tagged("function A() {\r  return <div />;\r}\r", "cr.jsx", &app()),
            pairs(&[("div", "/cr.jsx:1:25")])
        );
        assert_eq!(
            tagged(
                "function A() {\u{2028}  return <div />;\u{2028}}\n",
                "ls.jsx",
                &app()
            ),
            pairs(&[("div", "/ls.jsx:1:25")])
        );
    }

    #[test]
    fn only_fragment_and_react_fragment_are_fragments_to_the_plugin() {
        // The plugin compares the element's printed name: `R.Fragment` and
        // `this.Fragment` are tagged, a `Fragment` spreading the props is not.
        let source = "import * as R from 'react'; function A() { return <R.Fragment><div/></R.Fragment>; }\nfunction B(props) { return <this.Fragment><Fragment {...props}><i/></Fragment></this.Fragment>; }\n";
        assert_eq!(
            tagged(source, "f.tsx", &app()),
            pairs(&[
                ("R.Fragment", "/f.tsx:1:51"),
                ("div", "/f.tsx:1:63"),
                ("this.Fragment", "/f.tsx:2:28"),
                ("i", "/f.tsx:2:64"),
            ])
        );
    }

    #[test]
    fn a_class_field_and_a_static_block_are_tagged_only_inside_a_function() {
        // Neither is a function body: at the module's level their JSX is
        // nobody's; inside a function it is that function's.
        let source = "class A { x = <div/>; static { const y = <i/>; } }\n";
        assert_eq!(tagged(source, "c.jsx", &app()), pairs(&[]));
        let source = "function f() { class A { x = <div/>; static { const y = <i/>; } } }\n";
        assert_eq!(
            tagged(source, "c.jsx", &app()),
            pairs(&[("div", "/c.jsx:1:30"), ("i", "/c.jsx:1:57")])
        );
    }

    #[test]
    fn the_text_form_finds_the_closing_slash_past_an_attribute_holding_one() {
        // A regex or a string in the last attribute may hold `/`, `/>` or `>`:
        // the slash is sought from the attribute's end, not in the text.
        let tagged = tag_text(
            "const A = () => <a re={/\\/>/} href=\"/x/>\" />;\nconst B = () => <a title=\">\">x</a>;\n",
            Path::new("/app/a.jsx"),
            &app(),
        )
        .unwrap();
        assert_eq!(
            tagged.code,
            "const A = () => <a re={/\\/>/} href=\"/x/>\"  data-tsd-source=\"/a.jsx:1:17\"/>;\nconst B = () => <a title=\">\" data-tsd-source=\"/a.jsx:2:17\">x</a>;\n"
        );
    }

    #[test]
    fn a_line_outside_ascii_counts_an_element_inside_anothers_attributes_right() {
        // The walk meets the outer element's closing slash before the function
        // in its attributes: the column count steps back on the line (the
        // UTF-16 path, which the ASCII fast path hides).
        let source = "const s = \"é\"; function A() { return <Foo icon={<Icon />} render={() => <b />} />; }\n";
        assert_eq!(
            tagged(source, "n.jsx", &app()),
            pairs(&[("Foo", "/n.jsx:1:38"), ("b", "/n.jsx:1:73")])
        );
        assert_eq!(
            tag_text(source, Path::new("/app/n.jsx"), &app()).unwrap().code,
            "const s = \"é\"; function A() { return <Foo icon={<Icon />} render={() => <b  data-tsd-source=\"/n.jsx:1:73\"/>}  data-tsd-source=\"/n.jsx:1:38\"/>; }\n"
        );
    }
}
