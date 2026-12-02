//! postcss-modules' scoping as a text rewrite. Vite runs
//! postcss-modules-local-by-default and -scope on the PostCSS tree and
//! stringifies it, so everything they leave alone prints as written: the
//! sheet Vite hands the plugins after vite:css, and the one it emits under
//! `build.cssMinify: false`. Here the same edits are made to the sheet's
//! text: a class or id in a local selector renamed, `:global(...)` /
//! `:local(...)` and the bare `:global` / `:local` switches unwrapped with
//! local-by-default's spacing, an animation's name scoped where
//! local-by-default wraps it, a `@keyframes` name scoped, a `composes` /
//! `compose-with` declaration removed as scope's `decl.remove()` leaves
//! the rule's raws. The names are met in scope's walk order, which the
//! class map follows.

use std::collections::{HashMap, HashSet};

use crate::modules::{css_unescape, parts, Part, ScopedNames};

/// A name postcss-modules-scope meets, in its walk order: `root.walkRules`
/// (each rule's selector, then every declaration under it), then
/// `root.walkAtRules(/keyframes$/)`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Walk {
    /// A class or id in a local selector, or an animation's reference.
    Local(String),
    /// A class or id in a global selector (`exports[name] = [name]` under
    /// `exportGlobals`).
    Global(String),
    /// A `@keyframes` name: exported after the rules unless referenced.
    Keyframes(String),
}

pub(crate) struct Localized {
    /// The scoped sheet, as postcss prints it.
    pub css: String,
    /// The sheet for lightningcss's parse (the class map's `composes`):
    /// unscoped, the bare `:global` / `:local` switches written as the
    /// parenthesized form it accepts.
    pub lightning: String,
    pub order: Vec<Walk>,
}

/// The sheet `css` (a module's, after the values pre-pass) scoped under
/// `names`; a `@keyframes` name in `globals` stays as written.
pub(crate) fn localize_sheet(
    css: &str,
    globals: &HashSet<String>,
    names: &ScopedNames<'_>,
    export_globals: bool,
) -> Localized {
    let items = tree(css);
    let mut scoper = Scoper {
        names,
        globals,
        export_globals,
        out: String::with_capacity(css.len()),
        light: String::with_capacity(css.len()),
        order: Vec::new(),
    };
    scoper.emit_items(&items, false, false);
    Localized {
        css: scoper.out,
        lightning: scoper.light,
        order: scoper.order,
    }
}

/// A statement of the sheet, as postcss nests them.
enum Item<'a> {
    Gap(&'a str),
    Semi,
    /// A stray `}`.
    Stray,
    Decl {
        prop: &'a str,
        value: Option<&'a str>,
    },
    Rule {
        selector: &'a str,
        body: Vec<Item<'a>>,
        closed: bool,
    },
    AtRule {
        name: &'a str,
        params: &'a str,
        /// None for a blockless at-rule.
        body: Option<(Vec<Item<'a>>, bool)>,
    },
}

enum Head<'a> {
    Rule(&'a str),
    At(&'a str, &'a str),
}

fn push<'a>(stack: &mut [Vec<Item<'a>>], item: Item<'a>) {
    stack.last_mut().expect("the root list").push(item);
}

fn close<'a>(stack: &mut Vec<Vec<Item<'a>>>, head: Head<'a>, closed: bool) {
    let body = stack.pop().expect("an open block");
    let item = match head {
        Head::Rule(selector) => Item::Rule {
            selector,
            body,
            closed,
        },
        Head::At(name, params) => Item::AtRule {
            name,
            params,
            body: Some((body, closed)),
        },
    };
    stack.last_mut().expect("the parent list").push(item);
}

fn tree(css: &str) -> Vec<Item<'_>> {
    let mut stack: Vec<Vec<Item<'_>>> = vec![Vec::new()];
    let mut heads: Vec<Head<'_>> = Vec::new();
    for part in parts(css) {
        match part {
            Part::Gap(s) => push(&mut stack, Item::Gap(s)),
            Part::Semi => push(&mut stack, Item::Semi),
            Part::Decl { prop, value } => push(&mut stack, Item::Decl { prop, value }),
            Part::Rule(selector) => {
                heads.push(Head::Rule(selector));
                stack.push(Vec::new());
            }
            Part::AtRule {
                name,
                params,
                open: true,
            } => {
                heads.push(Head::At(name, params));
                stack.push(Vec::new());
            }
            Part::AtRule {
                name,
                params,
                open: false,
            } => push(
                &mut stack,
                Item::AtRule {
                    name,
                    params,
                    body: None,
                },
            ),
            Part::Close => match heads.pop() {
                Some(head) => close(&mut stack, head, true),
                None => push(&mut stack, Item::Stray),
            },
        }
    }
    // Blocks the sheet never closes: postcss closes them at the end.
    while let Some(head) = heads.pop() {
        close(&mut stack, head, false);
    }
    stack.pop().expect("the root list")
}

struct Scoper<'a> {
    names: &'a ScopedNames<'a>,
    globals: &'a HashSet<String>,
    export_globals: bool,
    out: String,
    light: String,
    order: Vec<Walk>,
}

/// local-by-default's selector context.
#[derive(Clone, Copy)]
struct Ctx {
    global: bool,
    /// Inside `:global(...)` / `:local(...)`, which already says so.
    explicit: bool,
    last_was_spacing: bool,
    /// After a bare `:global` / `:local`: the whitespace that follows goes
    /// with it.
    ignore_next_spacing: bool,
}

impl Ctx {
    fn fresh(global: bool, explicit: bool) -> Ctx {
        Ctx {
            global,
            explicit,
            last_was_spacing: true,
            ignore_next_spacing: false,
        }
    }
}

fn is_composes(prop: &str) -> bool {
    let prop = prop.trim();
    prop.eq_ignore_ascii_case("composes") || prop.eq_ignore_ascii_case("compose-with")
}

/// Whether `s` ends in `suffix`, in any letter case.
fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn is_keyframes(name: &str) -> bool {
    ends_with_ignore_ascii_case(name, "keyframes")
}

/// local-by-default's `/animation(-name)?$/i`.
fn is_animation(prop: &str) -> bool {
    let prop = prop.trim();
    ends_with_ignore_ascii_case(prop, "animation")
        || ends_with_ignore_ascii_case(prop, "animation-name")
}

impl Scoper<'_> {
    fn both(&mut self, s: &str) {
        self.out.push_str(s);
        self.light.push_str(s);
    }

    /// `in_rule`: under a rule (scope's `rule.walkDecls` reaches these
    /// declarations); `in_keyframes`: in a `@keyframes` block, whose
    /// selectors local-by-default skips.
    fn emit_items(&mut self, items: &[Item<'_>], in_rule: bool, in_keyframes: bool) {
        // scope's `decl.remove()` of a `composes`: the declaration, the
        // whitespace before it (its `raws.before`) and its `;` go; the
        // rule's `raws.semicolon` (whether its last declaration ended in
        // `;`) stays, so a last declaration without one takes the `;`
        // from the one now last.
        let mut removed: Vec<bool> = if in_rule {
            vec![false; items.len()]
        } else {
            Vec::new()
        };
        if in_rule {
            for (i, item) in items.iter().enumerate() {
                if let Item::Decl { prop, .. } = item {
                    if is_composes(prop) {
                        removed[i] = true;
                        if matches!(items.get(i + 1), Some(Item::Semi)) {
                            removed[i + 1] = true;
                        }
                    }
                }
            }
            let is_node = |item: &Item<'_>| !matches!(item, Item::Gap(_) | Item::Semi);
            let last = items.iter().rposition(is_node);
            if let Some(last) = last {
                let unterminated = matches!(items[last], Item::Decl { .. })
                    && !matches!(items.get(last + 1), Some(Item::Semi));
                if removed[last] && unterminated {
                    let new_last = (0..last).rev().find(|&j| is_node(&items[j]) && !removed[j]);
                    if let Some(new_last) = new_last {
                        if matches!(items[new_last], Item::Decl { .. })
                            && matches!(items.get(new_last + 1), Some(Item::Semi))
                        {
                            removed[new_last + 1] = true;
                        }
                    }
                }
            }
        }
        // Outside a rule nothing is removed, and `removed` is empty.
        let is_removed = |i: usize| removed.get(i).copied().unwrap_or(false);
        for (i, item) in items.iter().enumerate() {
            match item {
                Item::Gap(s) => {
                    if is_removed(i + 1) && matches!(items.get(i + 1), Some(Item::Decl { .. })) {
                        // The declaration's `raws.before`: the whitespace
                        // after the last comment of the gap.
                        let kept = &s[..s.trim_end().len()];
                        self.out.push_str(kept);
                    } else {
                        self.out.push_str(s);
                    }
                    self.light.push_str(s);
                }
                Item::Semi => {
                    if !is_removed(i) {
                        self.out.push(';');
                    }
                    self.light.push(';');
                }
                Item::Stray => self.both("}"),
                Item::Decl { prop, value } => {
                    self.light.push_str(prop);
                    if let Some(value) = value {
                        self.light.push(':');
                        self.light.push_str(value);
                    }
                    if is_removed(i) {
                        // A removed last declaration ends at the block's
                        // `}`: the whitespace before it is the block's
                        // `raws.after`, which stays.
                        if !matches!(items.get(i + 1), Some(Item::Semi)) {
                            let text = value.unwrap_or(prop);
                            self.out.push_str(&text[text.trim_end().len()..]);
                        }
                        continue;
                    }
                    self.out.push_str(prop);
                    if let Some(value) = value {
                        self.out.push(':');
                        if is_animation(prop) {
                            let scoped = self.localize_animation(value, in_rule);
                            self.out.push_str(&scoped);
                        } else {
                            self.out.push_str(value);
                        }
                    }
                }
                Item::Rule {
                    selector,
                    body,
                    closed,
                } => {
                    if in_keyframes {
                        self.both(selector);
                    } else {
                        let trimmed = selector.trim_end();
                        self.localize_selector(trimmed);
                        self.both(&selector[trimmed.len()..]);
                        // scope exports a rule's animation references right
                        // after its selector, nested rules' included.
                        self.collect_references(body);
                    }
                    self.both("{");
                    self.emit_items(body, true, in_keyframes);
                    if *closed {
                        self.both("}");
                    }
                }
                Item::AtRule { name, params, body } => {
                    self.both(name);
                    let keyframes = is_keyframes(name) && body.is_some();
                    if keyframes {
                        let scoped = self.localize_keyframes(params);
                        self.out.push_str(&scoped);
                        self.light.push_str(params);
                    } else {
                        self.both(params);
                    }
                    if let Some((body, closed)) = body {
                        self.both("{");
                        self.emit_items(body, in_rule, in_keyframes || keyframes);
                        if *closed {
                            self.both("}");
                        }
                    }
                }
            }
        }
    }

    /// The animation references under a rule, in document order (scope's
    /// `rule.walkDecls`), met for the export order only.
    fn collect_references(&mut self, items: &[Item<'_>]) {
        for item in items {
            match item {
                Item::Decl {
                    prop,
                    value: Some(value),
                } if is_animation(prop) => {
                    self.localize_animation(value, true);
                }
                Item::Rule { body, .. } => self.collect_references(body),
                Item::AtRule {
                    body: Some((body, _)),
                    ..
                } => self.collect_references(body),
                _ => {}
            }
        }
    }

    /// `@keyframes name` (a `:global(name)` already unwrapped by the
    /// pre-pass, and listed in `globals`): local-by-default wraps the name
    /// `:local()`, scope names it.
    fn localize_keyframes(&mut self, params: &str) -> String {
        let name = params.trim();
        if name.is_empty() || self.globals.contains(name) || name.contains([' ', '(', ':']) {
            return params.to_string();
        }
        let lead = &params[..params.len() - params.trim_start().len()];
        let trail = &params[params.trim_end().len()..];
        self.order
            .push(Walk::Keyframes(css_unescape(name).into_owned()));
        format!("{lead}{}{trail}", self.names.sheet_name(name))
    }

    /// A selector's locals scoped, written to the sheet and to the one for
    /// lightningcss (the buffers are lent to `scan`, which borrows `self`
    /// for the names and the walk order).
    fn localize_selector(&mut self, selector: &str) {
        let mut out = std::mem::take(&mut self.out);
        let mut light = std::mem::take(&mut self.light);
        let mut ctx = Ctx::fresh(false, false);
        self.scan(selector, &mut ctx, &mut out, &mut light, Some(false));
        self.out = out;
        self.light = light;
    }

    /// local-by-default's `transform` over a selector list; `top`:
    /// Some(mode) when each comma-separated selector starts over from
    /// the rule's mode (the root), None inside a pseudo's parentheses,
    /// where a bare switch carries over to the next selector.
    fn scan(
        &mut self,
        s: &str,
        ctx: &mut Ctx,
        out: &mut String,
        light: &mut String,
        top: Option<bool>,
    ) {
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            match c {
                b'/' if s[i..].starts_with("/*") => {
                    let end = s[i + 2..].find("*/").map_or(s.len(), |e| i + 2 + e + 2);
                    out.push_str(&s[i..end]);
                    light.push_str(&s[i..end]);
                    i = end;
                }
                b'"' | b'\'' => {
                    let end = string_end(s, i);
                    out.push_str(&s[i..end]);
                    light.push_str(&s[i..end]);
                    i = end;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                b'[' => {
                    let end = bracket_end(s, i);
                    out.push_str(&s[i..end]);
                    light.push_str(&s[i..end]);
                    i = end;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                b',' => {
                    out.push(',');
                    light.push(',');
                    i += 1;
                    if let Some(mode) = top {
                        ctx.global = mode;
                    }
                    ctx.last_was_spacing = true;
                    ctx.ignore_next_spacing = false;
                }
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => {
                    let end = i + s[i..].len() - s[i..].trim_start().len();
                    if ctx.ignore_next_spacing {
                        ctx.ignore_next_spacing = false;
                        ctx.last_was_spacing = false;
                    } else {
                        out.push_str(&s[i..end]);
                        light.push_str(&s[i..end]);
                        ctx.last_was_spacing = true;
                    }
                    i = end;
                }
                b'>' | b'+' | b'~' => {
                    out.push(c as char);
                    light.push(c as char);
                    i += 1;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                b'.' | b'#' => {
                    let end = ident_end(s, i + 1);
                    if end == i + 1 {
                        out.push(c as char);
                        light.push(c as char);
                        i += 1;
                        continue;
                    }
                    let raw = &s[i + 1..end];
                    let local = css_unescape(raw);
                    if ctx.global {
                        out.push(c as char);
                        out.push_str(raw);
                        if ctx.explicit {
                            light.push(c as char);
                            light.push_str(raw);
                        } else {
                            light.push_str(&format!(":global({}{raw})", c as char));
                        }
                        if self.export_globals {
                            self.order.push(Walk::Global(local.into_owned()));
                        }
                    } else {
                        out.push(c as char);
                        out.push_str(&self.names.sheet_name(raw));
                        light.push(c as char);
                        light.push_str(raw);
                        self.order.push(Walk::Local(local.into_owned()));
                    }
                    i = end;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                b':' => {
                    let colons = if s[i..].starts_with("::") { 2 } else { 1 };
                    let name_end = ident_end(s, i + colons);
                    let name = &s[i + colons..name_end];
                    let scoped = colons == 1 && (name == "global" || name == "local");
                    let open = bytes.get(name_end) == Some(&b'(');
                    if scoped && !open {
                        // A bare switch: the rest of the selector changes
                        // mode; the token goes, and the whitespace after
                        // it when whitespace came before.
                        ctx.global = name == "global";
                        ctx.ignore_next_spacing = ctx.last_was_spacing;
                        i = name_end;
                        continue;
                    }
                    if !open {
                        out.push_str(&s[i..name_end]);
                        light.push_str(&s[i..name_end]);
                        i = name_end;
                        ctx.last_was_spacing = false;
                        ctx.ignore_next_spacing = false;
                        continue;
                    }
                    let close = paren_end(s, name_end);
                    let inner = &s[name_end + 1..close];
                    let mut inner_out = String::new();
                    let mut inner_light = String::new();
                    if scoped {
                        let mut child = Ctx::fresh(name == "global", true);
                        self.scan(inner, &mut child, &mut inner_out, &mut inner_light, None);
                        // The group's own spacing takes the place of its
                        // first and last nodes'.
                        out.push_str(inner_out.trim());
                        light.push_str(&s[i..=name_end]);
                        light.push_str(&inner_light);
                        light.push(')');
                    } else {
                        let mut child = Ctx::fresh(ctx.global, ctx.explicit);
                        self.scan(inner, &mut child, &mut inner_out, &mut inner_light, None);
                        out.push_str(&s[i..=name_end]);
                        out.push_str(&inner_out);
                        out.push(')');
                        light.push_str(&s[i..=name_end]);
                        light.push_str(&inner_light);
                        light.push(')');
                    }
                    i = (close + 1).min(s.len());
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                b'\\' => {
                    let end = ident_end(s, i);
                    let end = if end == i { (i + 2).min(s.len()) } else { end };
                    out.push_str(&s[i..end]);
                    light.push_str(&s[i..end]);
                    i = end;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
                _ => {
                    let ch = s[i..].chars().next().expect("a char at a boundary");
                    let end = ident_end(s, i);
                    let end = if end == i { i + ch.len_utf8() } else { end };
                    out.push_str(&s[i..end]);
                    light.push_str(&s[i..end]);
                    i = end;
                    ctx.last_was_spacing = false;
                    ctx.ignore_next_spacing = false;
                }
            }
        }
    }

    /// local-by-default's `localizeDeclaration` for an `animation` /
    /// `animation-name` value, then scope's replacement of the `:local()`
    /// it wrapped: per comma-separated group (scope splits on every comma
    /// and quoted string), the first `:local(name)` becomes the scoped
    /// name; another stays as wrapped, as it does in Vite. `export`: the
    /// declaration is under a rule, where scope walks it.
    fn localize_animation(&mut self, value: &str, export: bool) -> String {
        let wrapped = wrap_animation_names(value);
        if !wrapped.contains(":local(") {
            return value.to_string();
        }
        let mut out = String::with_capacity(wrapped.len());
        let mut after_comma = true;
        for token in split_value_tokens(&wrapped) {
            if token == "," {
                out.push(',');
                after_comma = true;
                continue;
            }
            let is_string = token.starts_with(['"', '\'']);
            if after_comma && !is_string {
                if let Some(at) = token.find(":local") {
                    let rest = &token[at + ":local".len()..];
                    let open = rest.len() - rest.trim_start().len();
                    if rest[open..].starts_with('(') {
                        if let Some(close) = rest[open + 1..].find(')') {
                            let name = &rest[open + 1..open + 1 + close];
                            if !name.is_empty() {
                                out.push_str(&token[..at]);
                                out.push_str(&self.names.sheet_name(name));
                                out.push_str(&rest[open + 1 + close + 1..]);
                                if export {
                                    self.order
                                        .push(Walk::Local(css_unescape(name).into_owned()));
                                }
                                after_comma = false;
                                continue;
                            }
                        }
                    }
                }
            }
            out.push_str(token);
            after_comma = false;
        }
        out
    }
}

/// scope's `value.split(/(,|'[^']*'|"[^"]*")/)`, separators included.
fn split_value_tokens(value: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = value.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b',' => {
                tokens.push(&value[start..i]);
                tokens.push(",");
                i += 1;
                start = i;
            }
            q @ (b'"' | b'\'') => match value[i + 1..].find(q as char) {
                Some(close) => {
                    tokens.push(&value[start..i]);
                    tokens.push(&value[i..i + 1 + close + 1]);
                    i += close + 2;
                    start = i;
                }
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    tokens.push(&value[start..]);
    tokens
}

/// local-by-default's walk over an animation value: each word that is an
/// identifier and not one of the animation keywords (each allowed once,
/// `none` and the CSS-wide keywords always) is wrapped `:local()`, a
/// `local(x)` is `x` wrapped, a `global(x)` is `x`, another function
/// (`var()`, `steps()`) is left alone, a comma starts the keywords over.
fn wrap_animation_names(value: &str) -> String {
    const ONCE: &[&str] = &[
        "normal",
        "reverse",
        "alternate",
        "alternate-reverse",
        "forwards",
        "backwards",
        "both",
        "infinite",
        "paused",
        "running",
        "ease",
        "ease-in",
        "ease-out",
        "ease-in-out",
        "linear",
        "step-end",
        "step-start",
    ];
    const ALWAYS: &[&str] = &[
        "none",
        "initial",
        "inherit",
        "unset",
        "revert",
        "revert-layer",
    ];
    let mut out = String::with_capacity(value.len() + 16);
    let mut seen: HashMap<String, usize> = HashMap::new();
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'/' if value[i..].starts_with("/*") => {
                let end = value[i + 2..]
                    .find("*/")
                    .map_or(value.len(), |e| i + 2 + e + 2);
                out.push_str(&value[i..end]);
                i = end;
            }
            b'"' | b'\'' => {
                let end = string_end(value, i);
                out.push_str(&value[i..end]);
                i = end;
            }
            b',' => {
                seen.clear();
                out.push(',');
                i += 1;
            }
            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' => {
                out.push(c as char);
                i += 1;
            }
            _ => {
                // A word runs to whitespace, a comma or a slash; one that
                // opens a parenthesis is a function.
                let mut end = i;
                while end < bytes.len()
                    && !matches!(
                        bytes[end],
                        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b',' | b'/'
                    )
                {
                    if bytes[end] == b'(' {
                        end = paren_end(value, end) + 1;
                        break;
                    }
                    if matches!(bytes[end], b'"' | b'\'') {
                        end = string_end(value, end);
                        continue;
                    }
                    end += 1;
                }
                let end = end.min(value.len());
                let word = &value[i..end];
                i = end;
                if let Some(open) = word.find('(') {
                    let function = word[..open].to_ascii_lowercase();
                    let inner =
                        word[open + 1..word.len() - usize::from(word.ends_with(')'))].trim();
                    let one_word =
                        !inner.is_empty() && !inner.contains([' ', '\t', '\n', ',', '(', ')']);
                    match function.as_str() {
                        "local" if one_word => {
                            out.push_str(&format!(":local({inner})"));
                        }
                        "global" if one_word => out.push_str(inner),
                        _ => out.push_str(word),
                    }
                    continue;
                }
                let lower = word.to_lowercase();
                let mut localize = false;
                if valid_ident(&lower) {
                    if ALWAYS.contains(&lower.as_str()) {
                        localize = false;
                    } else if ONCE.contains(&lower.as_str()) {
                        let count = seen.entry(lower.clone()).or_insert(0);
                        localize = *count >= 1;
                        *count += 1;
                    } else {
                        localize = true;
                    }
                }
                if localize {
                    out.push_str(&format!(":local({word})"));
                } else {
                    out.push_str(word);
                }
            }
        }
    }
    out
}

/// local-by-default's `validIdent` (on the lowercased word).
fn valid_ident(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    if chars.peek() == Some(&'-') {
        chars.next();
    }
    let name_start = |c: char| c.is_ascii_alphabetic() || c == '_' || (c as u32) >= 0x80;
    let name_char =
        |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (c as u32) >= 0x80;
    let escape = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| matches!(chars.next(), Some(c) if !matches!(c, '\r' | '\n' | '\x0c'));
    match chars.next() {
        Some('\\') => {
            if !escape(&mut chars) {
                return false;
            }
        }
        Some('-') => {
            if chars.peek().is_some_and(char::is_ascii_digit) {
                return false;
            }
        }
        Some(c) if name_start(c) => {}
        _ => return false,
    }
    while let Some(c) = chars.next() {
        if c == '\\' {
            if !escape(&mut chars) {
                return false;
            }
        } else if !name_char(c) {
            return false;
        }
    }
    true
}

/// Where the identifier starting at `from` ends: name characters, non-ASCII
/// ones and escapes (`\` + 1-6 hex digits and one whitespace, or `\` + any
/// character).
fn ident_end(s: &str, from: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            let mut j = i + 1;
            while j < bytes.len() && j - (i + 1) < 6 && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j > i + 1 {
                if j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\x0c') {
                    j += 1;
                } else if j < bytes.len() && bytes[j] == b'\r' {
                    j += 1;
                    if bytes.get(j) == Some(&b'\n') {
                        j += 1;
                    }
                }
                i = j;
            } else {
                let next = s[i + 1..].chars().next().map_or(0, char::len_utf8);
                if next == 0 {
                    break;
                }
                i += 1 + next;
            }
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b >= 0x80 {
            i += 1;
            continue;
        }
        break;
    }
    i
}

/// The byte after the string starting at `from` (its quote).
fn string_end(s: &str, from: usize) -> usize {
    let bytes = s.as_bytes();
    let q = bytes[from];
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == q => return i + 1,
            _ => i += 1,
        }
    }
    s.len()
}

/// The byte after the `]` closing the bracket at `from`.
fn bracket_end(s: &str, from: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = string_end(s, i),
            b'\\' => i += 2,
            b']' => return i + 1,
            _ => i += 1,
        }
    }
    s.len()
}

/// The byte of the `)` matching the `(` at `from` (the end when unclosed).
fn paren_end(s: &str, from: usize) -> usize {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = string_end(s, i);
                continue;
            }
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::CssResolve;

    fn localize(css: &str) -> Localized {
        let names = ScopedNames::new(css, "/src/a.module.css", &CssResolve::default());
        localize_sheet(css, &HashSet::new(), &names, false)
    }

    fn hash(css: &str) -> String {
        let names = ScopedNames::new(css, "/src/a.module.css", &CssResolve::default());
        let ScopedNames::Default { hash, .. } = names else {
            unreachable!()
        };
        hash
    }

    /// The reviewer's module (Vite 8.4, `cssMinify: false`): the sheet is
    /// the source with the locals renamed in place, the `composes`
    /// declarations gone, everything else (colors, media queries, nesting,
    /// the animation values' order, whitespace) as written.
    #[test]
    fn the_sheet_is_the_source_with_the_locals_renamed() {
        let src = ".x { color: red; }\n\
#x { color: blue; }\n\
:global .g .h { color: green; }\n\
:global(.gg) .i { color: pink; }\n\
.j :global .k { color: olive; }\n\
.nest { color: red; .child { color: blue; } &:hover { color: green; } & .deep { color: tan; } }\n\
.multi { composes: x; composes: g1 g2 from global; }\n\
@media (min-width: 1px) { .inmedia { color: red; } }\n\
.notx:not(.inner):is(.inner2, .inner3) { color: red; }\n\
.a.b { color: red; }\n\
.\\31 0 { color: red; }\n\
[class=\"attr\"] { color: red; }\n\
.anim1 { animation: 1s ease-in-out infinite alternate spin; }\n\
.anim2 { animation: spin2 1s, none; }\n\
.anim3 { animation-name: spin, spin3; }\n\
.anim4 { animation: none; }\n\
.anim5 { -webkit-animation: spin 1s; }\n\
@keyframes spin { to { opacity: 1; } }\n\
@-webkit-keyframes spin3 { to { opacity: 1; } }\n\
.vt { view-transition-name: hero; grid-area: main; container-name: sidebar; }\n\
.cap { font-family: Arial; }\n";
        let h = hash(src);
        let want = format!(
            "._x_{h}_1 {{ color: red; }}\n\
#_x_{h}_1 {{ color: blue; }}\n\
.g .h {{ color: green; }}\n\
.gg ._i_{h}_4 {{ color: pink; }}\n\
._j_{h}_5 .k {{ color: olive; }}\n\
._nest_{h}_6 {{ color: red; ._child_{h}_6 {{ color: blue; }} &:hover {{ color: green; }} & ._deep_{h}_6 {{ color: tan; }} }}\n\
._multi_{h}_7 {{ }}\n\
@media (min-width: 1px) {{ ._inmedia_{h}_8 {{ color: red; }} }}\n\
._notx_{h}_9:not(._inner_{h}_9):is(._inner2_{h}_9, ._inner3_{h}_9) {{ color: red; }}\n\
._a_{h}_10._b_{h}_10 {{ color: red; }}\n\
._\\31 0_{h}_11 {{ color: red; }}\n\
[class=\"attr\"] {{ color: red; }}\n\
._anim1_{h}_13 {{ animation: 1s ease-in-out infinite alternate _spin_{h}_21; }}\n\
._anim2_{h}_14 {{ animation: _spin2_{h}_21 1s, none; }}\n\
._anim3_{h}_15 {{ animation-name: _spin_{h}_21, _spin3_{h}_21; }}\n\
._anim4_{h}_16 {{ animation: none; }}\n\
._anim5_{h}_17 {{ -webkit-animation: _spin_{h}_21 1s; }}\n\
@keyframes _spin_{h}_21 {{ to {{ opacity: 1; }} }}\n\
@-webkit-keyframes _spin3_{h}_21 {{ to {{ opacity: 1; }} }}\n\
._vt_{h}_20 {{ view-transition-name: hero; grid-area: main; container-name: sidebar; }}\n\
._cap_{h}_21 {{ font-family: Arial; }}\n"
        );
        let out = localize(src);
        assert_eq!(out.css, want);
        // The walk order: the rules' locals as met, an animation's
        // reference at its declaration, then the keyframes.
        let order: Vec<String> = out
            .order
            .iter()
            .filter_map(|w| match w {
                Walk::Local(n) => Some(n.clone()),
                _ => None,
            })
            .collect();
        let mut seen = Vec::new();
        for n in order {
            if !seen.contains(&n) {
                seen.push(n);
            }
        }
        assert_eq!(
            seen,
            [
                "x", "i", "j", "nest", "child", "deep", "multi", "inmedia", "notx", "inner",
                "inner2", "inner3", "a", "b", "10", "anim1", "spin", "anim2", "spin2", "anim3",
                "spin3", "anim4", "anim5", "vt", "cap"
            ]
        );
        assert!(
            !out.order.iter().any(|w| matches!(w, Walk::Global(_))),
            "globals are not met without exportGlobals"
        );
        // lightningcss gets the bare switches in the form it parses.
        assert!(
            out.lightning
                .contains(":global(.g) :global(.h) { color: green; }"),
            "{}",
            out.lightning
        );
        assert!(
            out.lightning.contains(".j :global(.k) { color: olive; }"),
            "{}",
            out.lightning
        );
        assert!(
            out.lightning
                .contains(".multi { composes: x; composes: g1 g2 from global; }"),
            "{}",
            out.lightning
        );
    }

    /// `exportGlobals`: every class and id met in a global selector is
    /// exported as itself, in walk order (Vite 8.4: `x, g, h, gg, i, j, k`).
    #[test]
    fn export_globals_meets_the_global_classes_in_walk_order() {
        let src = ".x {}\n:global .g .h {}\n:global(.gg) .i {}\n.j :global .k {}\n";
        let names = ScopedNames::new(src, "/src/a.module.css", &CssResolve::default());
        let out = localize_sheet(src, &HashSet::new(), &names, true);
        let order: Vec<String> = out
            .order
            .iter()
            .map(|w| match w {
                Walk::Local(n) => format!("local {n}"),
                Walk::Global(n) => format!("global {n}"),
                Walk::Keyframes(n) => format!("keyframes {n}"),
            })
            .collect();
        assert_eq!(
            order,
            [
                "local x",
                "global g",
                "global h",
                "global gg",
                "local i",
                "local j",
                "global k"
            ]
        );
    }

    /// scope's `decl.remove()` leaves the rule's raws: a `composes` last
    /// without a `;` takes the `;` of the declaration now last.
    #[test]
    fn composes_removal_follows_postcss_raws() {
        let h = hash(".a { color: red; composes: x }\n");
        assert_eq!(
            localize(".a { color: red; composes: x }\n").css,
            format!("._a_{h}_1 {{ color: red }}\n")
        );
        let src = ".a {\n  composes: x;\n  /* c */\n  composes: y;\n  color: red;\n}\n";
        let h = hash(src);
        assert_eq!(
            localize(src).css,
            format!("._a_{h}_1 {{\n  /* c */\n  color: red;\n}}\n")
        );
        let src = ".a { composes: x }";
        let h = hash(src);
        assert_eq!(localize(src).css, format!("._a_{h}_1 {{ }}"));
    }

    /// local-by-default's keyframes handling, after the pre-pass unwrapped
    /// `:global(x)`: a name in `globals` stays, the others are scoped.
    #[test]
    fn keyframes_names_are_scoped_unless_global() {
        let src = "@keyframes spin{to{opacity:1}}\n@keyframes glow {}\n";
        let names = ScopedNames::new(src, "/src/a.module.css", &CssResolve::default());
        let globals: HashSet<String> = ["spin".to_string()].into_iter().collect();
        let out = localize_sheet(src, &globals, &names, false);
        let h = hash(src);
        assert_eq!(
            out.css,
            format!("@keyframes spin{{to{{opacity:1}}}}\n@keyframes _glow_{h}_2 {{}}\n")
        );
        assert_eq!(out.order, [Walk::Keyframes("glow".to_string())]);
    }

    #[test]
    fn animation_values_follow_local_by_default_and_scope() {
        for (value, want) in [
            ("spin 1s", ":local(spin) 1s"),
            (
                "1s ease-in-out infinite alternate spin",
                "1s ease-in-out infinite alternate :local(spin)",
            ),
            ("ease ease", "ease :local(ease)"),
            ("none", "none"),
            ("var(--a) 1s", "var(--a) 1s"),
            // `global(y)` becomes the word `y`, which the walk does not
            // visit again (`return false`): left global.
            ("local(x) 1s, global(y) 2s", ":local(x) 1s, y 2s"),
            ("steps(4) spin", "steps(4) :local(spin)"),
            ("spin, spin2", ":local(spin), :local(spin2)"),
        ] {
            assert_eq!(wrap_animation_names(value), want, "{value}");
        }
        assert!(valid_ident("spin"));
        assert!(valid_ident("-spin"));
        assert!(!valid_ident("1s"));
        assert!(!valid_ident("-1x"));
    }
}
