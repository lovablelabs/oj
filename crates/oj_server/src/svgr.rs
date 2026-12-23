// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

/// Whether `source` is still svg markup rather than a module: what a plugin's
/// `load` or `transform` left of an svg decides if oj's own svgr runs (a
/// `?react` import) or the file is a URL (a plain one). A BOM is not Unicode
/// white space, so it is taken off first: a BOM-prefixed svg is markup too.
pub fn is_svg_markup(source: &str) -> bool {
    source
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
}

/// Compatibility entry point. Invalid XML produces a module which throws,
/// never a partially converted fragment. Callers that need compile-time
/// diagnostics use the checked version instead.
pub fn svg_to_component(svg: &str) -> String {
    try_svg_to_component(svg).unwrap_or_else(|error| {
        format!(
            "throw new Error({});\nexport default null;\n",
            js_string(&error)
        )
    })
}

/// Convert SVG data, not JSX source. The small XML reader deliberately does
/// not resolve DTD entities or fetch external resources. Every value becomes
/// a JS string literal; names which JSX could interpret as a component or
/// member expression become local bindings to string literals instead.
pub fn try_svg_to_component(svg: &str) -> Result<String, String> {
    convert(svg).map_err(|error| format!("invalid SVG: {error}"))
}

type XmlResult<T> = Result<T, &'static str>;

fn js_string(value: &str) -> String {
    serde_json::Value::String(value.to_string()).to_string()
}

struct Xml<'a> {
    rest: &'a str,
}

impl<'a> Xml<'a> {
    fn eat(&mut self, token: &str) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn space(&mut self) -> bool {
        let before = self.rest.len();
        self.rest = self.rest.trim_start_matches(xml_space);
        before != self.rest.len()
    }

    fn through(&mut self, end: &str) -> XmlResult<&'a str> {
        let (text, rest) = self
            .rest
            .split_once(end)
            .ok_or("unterminated XML construct")?;
        self.rest = rest;
        Ok(text)
    }

    fn name(&mut self) -> XmlResult<&'a str> {
        if !self.rest.chars().next().is_some_and(name_start) {
            return Err("expected an XML name");
        }
        let end = self.rest.find(|c| !name_char(c)).unwrap_or(self.rest.len());
        let name = &self.rest[..end];
        self.rest = &self.rest[end..];
        Ok(name)
    }

    fn value(&mut self) -> XmlResult<String> {
        let quote = if self.eat("\"") {
            "\""
        } else if self.eat("'") {
            "'"
        } else {
            return Err("expected a quoted attribute value");
        };
        let value = self.through(quote)?;
        if value.contains('<') {
            return Err("unescaped '<' in attribute value");
        }
        // XML normalizes literal attribute whitespace, but not whitespace
        // written as a character reference.
        decode_entities(&value.replace(['\n', '\t'], " "))
    }

    fn doctype(&mut self) -> XmlResult<()> {
        if !self.space() {
            return Err("invalid DOCTYPE");
        }
        let mut subset = 0usize;
        while !self.rest.is_empty() {
            if self.eat("<!--") {
                self.through("-->")?;
                continue;
            }
            if self.eat("<?") {
                self.through("?>")?;
                continue;
            }
            let c = self.rest.chars().next().unwrap();
            self.rest = &self.rest[c.len_utf8()..];
            match c {
                '\'' => {
                    self.through("'")?;
                }
                '"' => {
                    self.through("\"")?;
                }
                '[' => subset += 1,
                ']' => subset = subset.checked_sub(1).ok_or("invalid DOCTYPE subset")?,
                '>' if subset == 0 => return Ok(()),
                _ => {}
            }
        }
        Err("unterminated DOCTYPE")
    }
}

fn xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

// XML 1.0 NameStartChar / NameChar, independent of JavaScript identifiers.
fn name_start(c: char) -> bool {
    matches!(c, ':' | '_' | 'A'..='Z' | 'a'..='z' | '\u{c0}'..='\u{d6}'
        | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}' | '\u{370}'..='\u{37d}'
        | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}'
        | '\u{2c00}'..='\u{2fef}' | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}'
        | '\u{fdf0}'..='\u{fffd}' | '\u{10000}'..='\u{effff}')
}

fn name_char(c: char) -> bool {
    name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

fn decode_entities(mut text: &str) -> XmlResult<String> {
    let mut out = String::with_capacity(text.len());
    while let Some((before, after)) = text.split_once('&') {
        out.push_str(before);
        let (entity, rest) = after
            .split_once(';')
            .ok_or("unterminated entity reference")?;
        let c = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let (digits, radix) = if let Some(hex) = entity.strip_prefix("#x") {
                    (hex, 16)
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    (decimal, 10)
                } else {
                    return Err("unsupported entity reference");
                };
                if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                    return Err("invalid character reference");
                }
                u32::from_str_radix(digits, radix)
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|c| xml_char(*c))
                    .ok_or("invalid character reference")?
            }
        };
        out.push(c);
        text = rest;
    }
    out.push_str(text);
    Ok(out)
}

fn convert(svg: &str) -> XmlResult<String> {
    let svg = svg
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    if !svg.chars().all(xml_char) {
        return Err("invalid XML character");
    }
    let mut xml = Xml { rest: &svg };
    let mut jsx = String::with_capacity(svg.len());
    let mut bindings = Vec::new();
    let mut open: Vec<(&str, String)> = Vec::new();
    let mut root_seen = false;
    let mut doctype_seen = false;
    while !xml.rest.is_empty() {
        if xml.eat("<!--") {
            if xml.through("-->")?.contains("--") {
                return Err("invalid XML comment");
            }
        } else if xml.eat("<?") {
            xml.through("?>")?;
        } else if xml.eat("<!DOCTYPE") {
            if root_seen || doctype_seen {
                return Err("unexpected DOCTYPE");
            }
            xml.doctype()?;
            doctype_seen = true;
        } else if xml.eat("<![CDATA[") {
            if open.is_empty() {
                return Err("CDATA outside the root element");
            }
            push_text(&mut jsx, xml.through("]]>")?);
        } else if xml.eat("</") {
            let name = xml.name()?;
            xml.space();
            if !xml.eat(">") {
                return Err("invalid closing tag");
            }
            let (expected, tag) = open.pop().ok_or("unexpected closing tag")?;
            if name != expected {
                return Err("mismatched closing tag");
            }
            jsx.push_str(&format!("</{tag}>"));
        } else if xml.eat("<") {
            let name = xml.name()?;
            let root = open.is_empty();
            if root {
                if root_seen || name != "svg" {
                    return Err("expected a single svg root element");
                }
                root_seen = true;
            }
            let tag = jsx_tag_name(name, &mut bindings);
            jsx.push('<');
            jsx.push_str(&tag);
            let mut attrs = Vec::new();
            let mut names = std::collections::HashSet::new();
            let self_closing = loop {
                let spaced = xml.space();
                if xml.eat("/>") {
                    break true;
                }
                if xml.eat(">") {
                    break false;
                }
                if !spaced {
                    return Err("expected whitespace before attribute");
                }
                let key = xml.name()?;
                if !names.insert(key) {
                    return Err("duplicate attribute");
                }
                xml.space();
                if !xml.eat("=") {
                    return Err("expected '=' after attribute name");
                }
                xml.space();
                let value = xml.value()?;
                let value = if key.eq_ignore_ascii_case("style") {
                    format!("{{{}}}", style_to_object(&value))
                } else {
                    js_string(&value)
                };
                let key = if key.eq_ignore_ascii_case("style") {
                    "style".to_string()
                } else {
                    jsx_attr_name(key)
                };
                // Computed string keys also avoid object-literal __proto__
                // semantics. No XML attribute name is JSX syntax.
                attrs.push(format!("[{}]: {value}", js_string(&key)));
            };
            if !attrs.is_empty() {
                jsx.push_str(&format!(" {{...{{{}}}}}", attrs.join(", ")));
            }
            if root {
                jsx.push_str(" {...props}");
            }
            if self_closing {
                jsx.push_str(" />");
            } else {
                jsx.push('>');
                open.push((name, tag));
            }
        } else {
            let end = xml.rest.find('<').unwrap_or(xml.rest.len());
            let text = &xml.rest[..end];
            xml.rest = &xml.rest[end..];
            if text.contains("]]>") {
                return Err("unexpected CDATA terminator");
            }
            if open.is_empty() {
                if !text.chars().all(xml_space) {
                    return Err("text outside the root element");
                }
            } else {
                push_text(&mut jsx, &decode_entities(text)?);
            }
        }
    }
    if !root_seen || !open.is_empty() {
        return Err("missing or unclosed root element");
    }
    Ok(format!(
        "{}const SvgComponent = (props) => (\n{}\n);\nexport default SvgComponent;\n",
        bindings.join(""),
        jsx
    ))
}

fn push_text(jsx: &mut String, text: &str) {
    if !text.is_empty() {
        jsx.push('{');
        jsx.push_str(&js_string(text));
        jsx.push('}');
    }
}

fn jsx_tag_name(name: &str, bindings: &mut Vec<String>) -> String {
    if name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return name.to_string();
    }
    let tag = format!("_SvgTag{}", bindings.len());
    bindings.push(format!("const {tag} = {};\n", js_string(name)));
    tag
}

fn jsx_attr_name(key: &str) -> String {
    match key {
        "class" => return "className".to_string(),
        "for" => return "htmlFor".to_string(),
        _ => {}
    }
    if key.starts_with("data-") || key.starts_with("aria-") {
        return key.to_string();
    }
    camel_case(key, &['-', ':'])
}

/// `stroke-width` -> `strokeWidth`, splitting on any of `seps`.
fn camel_case(s: &str, seps: &[char]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper = false;
    for c in s.chars() {
        if seps.contains(&c) {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn style_to_object(style: &str) -> String {
    let mut parts = Vec::new();
    for decl in style.split(';') {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        let Some((prop, val)) = decl.split_once(':') else {
            continue;
        };
        let prop = prop.trim();
        let key = if prop.starts_with("--") {
            prop.to_string()
        } else {
            camel_case(prop, &['-'])
        };
        parts.push(format!("[{}]: {}", js_string(&key), js_string(val.trim())));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converted(svg: &str) -> String {
        let out = try_svg_to_component(svg).unwrap();
        let allocator = oxc_allocator::Allocator::default();
        let parsed = oxc_parser::Parser::new(&allocator, &out, oxc_span::SourceType::tsx()).parse();
        assert!(
            !parsed.fatal_error && parsed.diagnostics.is_empty(),
            "{out}\n{:?}",
            parsed.diagnostics
        );
        out
    }

    #[test]
    fn wraps_and_exports_default_component() {
        let out = converted(r#"<svg width="24"><path d="M0 0"/></svg>"#);
        assert!(out.contains("const SvgComponent = (props) =>"), "{out}");
        assert!(out.contains("export default SvgComponent;"), "{out}");
        assert_eq!(
            out,
            svg_to_component(r#"<svg width="24"><path d="M0 0"/></svg>"#)
        );
    }

    #[test]
    fn injects_props_on_root_svg_only() {
        let out = converted(r#"<svg><g><svg></svg></g></svg>"#);
        assert_eq!(out.matches("{...props}").count(), 1, "{out}");
        assert!(out.contains("<svg {...props}>"), "{out}");
    }

    #[test]
    fn rewrites_attributes_and_styles() {
        let out = converted(r##"<svg class="a" stroke-width="2" clip-path="url(#c)" xlink:href="#x" data-x="1" aria-hidden="true" style="fill:red;stroke-width:2;--color:blue"><path/></svg>"##);
        for expected in [
            r#"["className"]: "a""#,
            r#"["strokeWidth"]: "2""#,
            r##"["clipPath"]: "url(#c)""##,
            r##"["xlinkHref"]: "#x""##,
            r#"["data-x"]: "1""#,
            r#"["aria-hidden"]: "true""#,
            r#"["style"]: {["fill"]: "red", ["strokeWidth"]: "2", ["--color"]: "blue"}"#,
        ] {
            assert!(out.contains(expected), "missing {expected}: {out}");
        }
    }

    #[test]
    fn strips_xml_prolog_doctype_comments() {
        let out = converted("\u{feff}<?xml version=\"1.0\"?><!DOCTYPE svg SYSTEM 'no-fetch.dtd' [<!-- ] > --> <!ENTITY unused '>'>]><!-- c --><svg><path/></svg>");
        for noise in ["<?xml", "DOCTYPE", "<!--", "no-fetch"] {
            assert!(!out.contains(noise), "{out}");
        }
        assert!(out.contains("<svg {...props}>"), "{out}");
    }

    #[test]
    fn text_entities_and_cdata_are_literal_children() {
        let text = "{globalThis.__svgText = 1}";
        let out = converted(&format!("<svg><text>{text}&amp;&lt;&#123;&#x7d;</text><![CDATA[{{globalThis.__svgCdata = 1}} < >]]></svg>"));
        assert!(out.contains(&format!("{{{}}}", js_string(&format!("{text}&<{{}}")))), "{out}");
        assert!(out.contains(r#"{"{globalThis.__svgCdata = 1} < >"}"#), "{out}");
    }

    #[test]
    fn attribute_and_style_payloads_are_only_data() {
        let out = converted(r#"<svg data-value='&quot; > {globalThis.__svgAttr = 1} &amp; &#10;' style='[globalThis.__svgStyle = 1]:red;__proto__:x' data.dot='&lt;'/>"#);
        assert!(out.contains(r#"["data-value"]: "\" > {globalThis.__svgAttr = 1} & \n""#), "{out}");
        assert!(out.contains(r#"["[globalThis.__svgStyle = 1]"]: "red""#), "{out}");
        assert!(out.contains(r#"["__proto__"]: "x""#), "{out}");
        assert!(out.contains(r#"["data.dot"]: "<""#), "{out}");
    }

    #[test]
    fn xml_names_never_resolve_javascript_components() {
        let out = converted("<svg><globalThis.__svgTag/><SvgComponent/><ns:thing/><linearGradient/></svg>");
        for (i, name) in ["globalThis.__svgTag", "SvgComponent", "ns:thing"].iter().enumerate() {
            assert!(out.contains(&format!("const _SvgTag{i} = {};", js_string(name))), "{out}");
            assert!(out.contains(&format!("<_SvgTag{i} />")), "{out}");
        }
        assert!(out.contains("<linearGradient />"), "{out}");
        assert!(!out.contains("<globalThis."), "{out}");
    }

    #[test]
    fn dev_and_production_compilation_keep_payloads_in_literals() {
        use oxc_ast_visit::Visit;

        struct NoPayloadReferences;
        impl<'a> Visit<'a> for NoPayloadReferences {
            fn visit_identifier_reference(&mut self, ident: &oxc_ast::ast::IdentifierReference<'a>) {
                assert_ne!(ident.name.as_str(), "globalThis", "SVG data became code");
            }
        }

        let svg = r#"<svg data-note='&quot; {globalThis.__svgAttr = 1}' style='[globalThis.__svgStyle = 1]:red'><text>{globalThis.__svgText = 1}</text><globalThis.__svgTag/></svg>"#;
        // The production loader uses the compatibility API; dev uses the
        // checked API. Both must go through exactly the same conversion.
        let sources = [svg_to_component(svg), try_svg_to_component(svg).unwrap()];
        assert_eq!(sources[0], sources[1]);
        for (source, mut options) in sources.into_iter().zip([
            oj_compiler::CompileOptions::prod(),
            oj_compiler::CompileOptions::dev(),
        ]) {
            options.refresh = false;
            options.sourcemap = false;
            let out = oj_compiler::compile(
                std::path::Path::new("icon.svg.tsx"),
                &source,
                &options,
            )
            .unwrap();
            let allocator = oxc_allocator::Allocator::default();
            let parsed = oxc_parser::Parser::new(
                &allocator,
                &out.code,
                oxc_span::SourceType::mjs(),
            )
            .parse();
            assert!(!parsed.fatal_error && parsed.diagnostics.is_empty());
            NoPayloadReferences.visit_program(&parsed.program);
        }
    }

    #[test]
    fn invalid_xml_fails_closed() {
        for svg in [
            "",
            "<svg>",
            "<svg></g>",
            "<svg/><svg/>",
            "<path/>",
            "<svg>{...props}<path d={globalThis.x=1}/></svg>",
            "<svg a='1' a='2'/>",
            "<svg a='x'foo='y'/>",
            "<svg>&unknown;</svg>",
            "<svg>&#0;</svg>",
            "<svg>&#xD800;</svg>",
            "<!DOCTYPE svg [<!ENTITY x SYSTEM 'file:///secret'>]><svg>&x;</svg>",
            "<svg><!-- missing</svg>",
            "<svg><![CDATA[missing</svg>",
            "<svg a='<path/>'/>",
            "<svg><!DOCTYPE svg></svg>",
        ] {
            assert!(try_svg_to_component(svg).is_err(), "accepted {svg}");
            let out = svg_to_component(svg);
            assert!(out.starts_with("throw new Error(\"invalid SVG:"), "{out}");
            assert!(!out.contains("const SvgComponent ="), "{out}");
        }
    }
}
