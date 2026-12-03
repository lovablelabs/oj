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
use oxc_span::{SourceType, SPAN};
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
/// `three`, or one of R3F's intrinsic elements.
static REACT_THREE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\bfrom|\bimport)\s*["'](?:@react-three/|three["'/])|<(?:mesh|group|color|fog|fogExp2|instancedMesh|points|lineSegments|primitive|[a-z]\w*(?:Geometry|Material|Light|Camera|Helper))\b"#,
    )
    .expect("a valid pattern")
});

/// Whether the plugin's transform filter lets a file through (an id under
/// `node_modules`, `dist` or `build` is excluded, wherever in the path).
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
    let shown = path.to_string_lossy().replace('\\', "/");
    tags_file(&shown)
        && !tags
            .exclude
            .as_ref()
            .is_some_and(|dir| path.starts_with(dir))
        && !(tags.ignore_react_three && REACT_THREE.is_match(source_text))
}

/// Tags the program's JSX elements on the AST. Returns how many were tagged.
pub fn apply<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    source_text: &str,
    path: &Path,
    tags: &SourceTags,
) -> usize {
    if !applies(source_text, path, tags) {
        return 0;
    }
    let file = location(&tags.root, path);
    let mut tagger = Tagger {
        allocator,
        source: source_text,
        attribute: allocator.alloc_str(&tags.attribute),
        file: &file,
        line_starts: None,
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
}

impl Tagged {
    /// The segments of a map from the tagged text to the original, in
    /// generated order: every line starts aligned, the text put in maps to
    /// where it went in, and the original text after it keeps its column.
    fn segments(&self, original: &str, emit: &mut dyn FnMut(u32, u32, u32, u32)) {
        let lines = original.split('\n').count() as u32;
        let mut next = self.insertions.iter().peekable();
        for line in 0..lines {
            emit(line, 0, line, 0);
            let mut shift = 0u32;
            while let Some(insertion) = next.next_if(|i| i.line == line) {
                emit(line, insertion.column + shift, line, insertion.column);
                shift += insertion.len;
                emit(line, insertion.column + shift, line, insertion.column);
            }
        }
    }

    /// The map as JSON, with the original as the source's content.
    pub fn map_json(&self, name: &str, original: &str) -> String {
        let mut mappings = String::new();
        let (mut at_line, mut prev_gen_col, mut prev_src_line, mut prev_src_col) =
            (0u32, 0i64, 0i64, 0i64);
        let mut first_segment = true;
        self.segments(original, &mut |line, gen_col, src_line, src_col| {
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
        self.segments(original, &mut |line, gen_col, src_line, src_col| {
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
    if !applies(source_text, path, tags) {
        return None;
    }
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx());
    let allocator = Allocator::default();
    let mut parsed = Parser::new(&allocator, source_text, source_type).parse();
    if parsed.diagnostics.errors().next().is_some() {
        return None;
    }
    let file = location(&tags.root, path);
    let mut tagger = Tagger {
        allocator: &allocator,
        source: source_text,
        attribute: allocator.alloc_str(&tags.attribute),
        file: &file,
        line_starts: None,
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
    /// Byte offsets where each line starts, built on the first tag.
    line_starts: Option<Vec<u32>>,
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
    // A default value makes the parameter an AssignmentPattern to the plugin.
    if first.initializer.is_some() {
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

    /// 1-based line and 1-based UTF-16 column of a byte offset.
    fn line_col(&mut self, offset: u32) -> (usize, usize) {
        let source = self.source;
        let starts = self.line_starts.get_or_insert_with(|| {
            let mut starts = vec![0u32];
            starts.extend(
                source
                    .bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i as u32 + 1),
            );
            starts
        });
        let line = starts.partition_point(|&start| start <= offset);
        let start = starts[line - 1] as usize;
        let column = source[start..offset as usize].encode_utf16().count();
        (line, column + 1)
    }

    fn tag(&mut self, element: &mut JSXOpeningElement<'a>) {
        let (line, column) = self.line_col(element.span.start);
        let value = format!("{}:{line}:{column}", self.file);
        self.tagged += 1;
        if self.insertions.is_some() {
            // Before `>`, or before the `/` of a self-closing element (the
            // plugin's `/>`; `<a / >` keeps its spacing), as the plugin
            // appends it.
            let end = element.span.end as usize;
            let at = if self.self_closing.last().copied().unwrap_or(false) {
                let head = self.source[..end - 1].trim_end();
                if head.ends_with('/') {
                    head.len() - 1
                } else {
                    end - 1
                }
            } else {
                end - 1
            };
            let text = format!(" {}=\"{value}\"", self.attribute);
            let (line, column) = self.line_col(at as u32);
            let insertion = Insertion {
                at: at as u32,
                line: line as u32 - 1,
                column: column as u32 - 1,
                len: text.encode_utf16().count() as u32,
            };
            if let Some(insertions) = self.insertions.as_mut() {
                insertions.push((insertion, text));
            }
            return;
        }
        let ast = AstBuilder::new(self.allocator);
        let value: &'a str = self.allocator.alloc_str(&value);
        let name = JSXAttributeName::new_identifier(SPAN, self.attribute, &ast);
        let value = JSXAttributeValue::new_string_literal(SPAN, value, None, &ast);
        element.attributes.push(JSXAttributeItem::new_attribute(
            SPAN,
            name,
            Some(value),
            &ast,
        ));
    }

    /// A function: its parameters are nobody's (the plugin collects from
    /// the body alone), its body is its own.
    fn visit_params_and_body(
        &mut self,
        params: &mut FormalParameters<'a>,
        body: impl FnOnce(&mut Self),
    ) {
        let props = props_name(params);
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
        let Function { params, body, .. } = it;
        self.visit_params_and_body(params, |tagger| {
            if let Some(body) = body {
                tagger.visit_function_body(body);
            }
        });
    }

    fn visit_arrow_function_expression(&mut self, it: &mut ArrowFunctionExpression<'a>) {
        let ArrowFunctionExpression { params, body, .. } = it;
        self.visit_params_and_body(params, |tagger| tagger.visit_arrow_function_body(body));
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
        // Two tags on one line: the text after each keeps its own column.
        let source = "function A() { return <div><b>x</b></div>; }\n";
        let tagged = tag_text(source, Path::new("/app/a.jsx"), &app()).unwrap();
        assert_eq!(
            tagged.code,
            "function A() { return <div data-tsd-source=\"/a.jsx:1:23\"><b data-tsd-source=\"/a.jsx:1:28\">x</b></div>; }\n"
        );
        let json = tagged.map_json("/app/a.jsx", source);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let segments: Vec<(u32, u32, u32, u32)> = map
            .get_tokens()
            .map(|t| {
                (
                    t.get_dst_line(),
                    t.get_dst_col(),
                    t.get_src_line(),
                    t.get_src_col(),
                )
            })
            .collect();
        let shift = " data-tsd-source=\"/a.jsx:1:23\"".len() as u32;
        let shift2 = " data-tsd-source=\"/a.jsx:1:28\"".len() as u32;
        assert_eq!(
            segments,
            vec![
                (0, 0, 0, 0),
                (0, 26, 0, 26),
                (0, 26 + shift, 0, 26),
                (0, 29 + shift, 0, 29),
                (0, 29 + shift + shift2, 0, 29),
                (1, 0, 1, 0),
            ],
            "{json}"
        );
        // The same segments as oxc's own value.
        let value = tagged.map("/app/a.jsx", source);
        assert_eq!(value.get_tokens().count(), segments.len());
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
}
