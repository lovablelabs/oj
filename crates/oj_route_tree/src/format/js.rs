// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The JavaScript and TypeScript printers (prettier 3.10.1,
//! `src/language-js/print/*`) for the expressions and statements of a route
//! tree: `assignment.js`, `member-chain.js`, `call-arguments.js`,
//! `call-expression.js`, `arrow-function.js`, `object.js`, `property.js`,
//! `key.js`, `class.js`/`class-body.js` (interfaces), `union-type.js`,
//! `module.js` (imports), `module-declaration.js`, `block.js`.

use super::doc::*;
use crate::config::Config;
use crate::emit::{ComponentPiece, Stmt, TypeRef};

/// The expressions a route tree holds.
#[derive(Clone, Debug)]
enum Expr {
    Ident(String),
    /// A string literal's content (unescaped).
    Str(String),
    Object {
        props: Vec<(String, Expr)>,
        /// A newline after `{` in the generator's text: Prettier keeps the
        /// object expanded (`objectWrap: "preserve"`).
        broken: bool,
    },
    /// `expr as any`
    AsAny(Box<Expr>),
    Arrow {
        params: Vec<String>,
        body: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        type_args: Option<String>,
    },
    Member {
        object: Box<Expr>,
        property: String,
    },
    /// `import('specifier')`
    Import(String),
}

struct Ctx<'a> {
    config: &'a Config,
    next_group: std::cell::Cell<GroupId>,
}

impl Ctx<'_> {
    fn id(&self) -> GroupId {
        let id = self.next_group.get();
        self.next_group.set(id + 1);
        id
    }

    fn semi(&self) -> Doc {
        if self.config.semicolons {
            text(";")
        } else {
            empty()
        }
    }

    fn string(&self, content: &str) -> String {
        print_string(
            content,
            self.config.quote_style == crate::config::QuoteStyle::Single,
        )
    }
}

/// prettier's `printString` + `makeString` for a literal whose source was
/// single-quoted and holds no escapes: the preferred quote unless the content
/// has more of it than of the other.
pub fn print_string(content: &str, prefer_single: bool) -> String {
    let (preferred, alternate) = if prefer_single {
        ('\'', '"')
    } else {
        ('"', '\'')
    };
    let preferred_count = content.matches(preferred).count();
    let alternate_count = content.matches(alternate).count();
    let quote = if preferred_count > alternate_count {
        alternate
    } else {
        preferred
    };
    let mut out = String::with_capacity(content.len() + 2);
    out.push(quote);
    for ch in content.chars() {
        if ch == quote {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push(quote);
    out
}

/// `isEs5IdentifierName` for the ASCII names a route tree can hold.
fn is_identifier_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '$' || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '$' || c == '_')
}

/// prettier's `printKey` with `quoteProps: "as-needed"`: a string key that is
/// an identifier loses its quotes.
fn print_key(ctx: &Ctx<'_>, key: &str) -> Doc {
    if is_identifier_name(key) {
        text(key.to_string())
    } else {
        text(ctx.string(key))
    }
}

// ---- heuristics (language-js/utilities) ----

const LONE_SHORT_ARGUMENT_THRESHOLD: usize = PRINT_WIDTH / 4;

/// `isLoneShortArgument`.
fn is_lone_short_argument(ctx: &Ctx<'_>, e: &Expr) -> bool {
    match e {
        Expr::Ident(n) => n.len() <= LONE_SHORT_ARGUMENT_THRESHOLD,
        Expr::Str(s) => ctx.string(s).len() <= LONE_SHORT_ARGUMENT_THRESHOLD,
        Expr::Call { callee, args, .. } if args.is_empty() => match &**callee {
            Expr::Ident(n) => n.len() + 2 <= LONE_SHORT_ARGUMENT_THRESHOLD,
            _ => false,
        },
        _ => false,
    }
}

/// `isSimpleCallArgument`.
fn is_simple_call_argument(e: &Expr, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    match e {
        Expr::Ident(_) | Expr::Str(_) => true,
        Expr::Object { props, .. } => props
            .iter()
            .all(|(_, v)| is_simple_call_argument(v, depth - 1)),
        Expr::Import(_) => true,
        Expr::Call { callee, args, .. } => {
            if is_simple_call_argument(callee, depth) {
                args.len() <= depth && args.iter().all(|a| is_simple_call_argument(a, depth - 1))
            } else {
                false
            }
        }
        Expr::Member { object, .. } => is_simple_call_argument(object, depth),
        Expr::AsAny(_) | Expr::Arrow { .. } => false,
    }
}

/// `couldExpandArg`.
fn could_expand_arg(e: &Expr) -> bool {
    match e {
        Expr::Object { props, .. } => !props.is_empty(),
        Expr::AsAny(inner) => could_expand_arg(inner),
        Expr::Arrow { body, .. } => matches!(&**body, Expr::Object { .. } | Expr::Call { .. }),
        _ => false,
    }
}

/// `shouldExpandLastArg`.
fn should_expand_last_arg(args: &[Expr]) -> bool {
    let Some(last) = args.last() else {
        return false;
    };
    let penultimate = args.len().checked_sub(2).map(|i| &args[i]);
    could_expand_arg(last)
        && penultimate.is_none_or(|p| std::mem::discriminant(p) != std::mem::discriminant(last))
}

/// `isPoorlyBreakableMemberOrCallChain`.
fn is_poorly_breakable_member_or_call_chain(ctx: &Ctx<'_>, e: &Expr, deep: bool) -> bool {
    match e {
        Expr::Call {
            callee,
            args,
            type_args,
        } => {
            if is_member_chain(&print_call(ctx, e, Parent::Other)) {
                return false;
            }
            let poorly =
                args.is_empty() || (args.len() == 1 && is_lone_short_argument(ctx, &args[0]));
            if !poorly {
                return false;
            }
            // A single plain type argument is never complex.
            let _ = type_args;
            is_poorly_breakable_member_or_call_chain(ctx, callee, true)
        }
        Expr::Member { object, .. } => is_poorly_breakable_member_or_call_chain(ctx, object, true),
        Expr::Ident(_) => deep,
        _ => false,
    }
}

/// `isFactory`: `/^[A-Z]|^[$_]+$/`.
fn is_factory(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        || (!name.is_empty() && name.chars().all(|c| c == '$' || c == '_'))
}

// ---- printers ----

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    /// The callee of a call or the object of a member.
    CalleeOrObject,
    Other,
}

struct ArgOpts {
    expand_last_arg: bool,
}

fn print_expr(ctx: &Ctx<'_>, e: &Expr, parent: Parent, opts: &ArgOpts) -> Doc {
    match e {
        Expr::Ident(n) => text(n.clone()),
        Expr::Str(s) => text(ctx.string(s)),
        Expr::Import(spec) => concat(vec![text("import("), text(ctx.string(spec)), text(")")]),
        Expr::Object { props, broken } => print_object(ctx, props, *broken),
        Expr::AsAny(inner) => {
            let parts = concat(vec![
                print_expr(
                    ctx,
                    inner,
                    Parent::Other,
                    &ArgOpts {
                        expand_last_arg: false,
                    },
                ),
                text(" as any"),
            ]);
            if parent == Parent::CalleeOrObject {
                group(concat(vec![
                    indent(concat(vec![softline(), parts])),
                    softline(),
                ]))
            } else {
                parts
            }
        }
        Expr::Arrow { params, body } => print_arrow(ctx, params, body, opts.expand_last_arg),
        Expr::Call { .. } => print_call(ctx, e, parent),
        Expr::Member { object, property } => {
            let object_doc = print_expr(
                ctx,
                object,
                Parent::CalleeOrObject,
                &ArgOpts {
                    expand_last_arg: false,
                },
            );
            let lookup = text(format!(".{property}"));
            // `shouldInline`: an identifier's property outside a member chain.
            let inline = matches!(&**object, Expr::Ident(_));
            let labeled = is_member_chain(&object_doc);
            let d = concat(vec![
                object_doc,
                if inline {
                    lookup
                } else {
                    group(indent(concat(vec![softline(), lookup])))
                },
            ]);
            if labeled { member_chain(d) } else { d }
        }
    }
}

/// `printObject` for an object expression.
fn print_object(ctx: &Ctx<'_>, props: &[(String, Expr)], broken: bool) -> Doc {
    if props.is_empty() {
        return group(text("{}"));
    }
    let mut parts: Vec<Doc> = Vec::new();
    for (i, (key, value)) in props.iter().enumerate() {
        if i > 0 {
            parts.push(text(","));
            parts.push(line());
        }
        parts.push(print_property(ctx, key, value));
    }
    group_break(
        concat(vec![
            text("{"),
            indent(concat(vec![line(), concat(parts)])),
            if_break(text(","), empty()),
            line(),
            text("}"),
        ]),
        broken,
    )
}

/// `printProperty`: `printAssignment(key, ":", value)`.
fn print_property(ctx: &Ctx<'_>, key: &str, value: &Expr) -> Doc {
    let key_doc = print_key(ctx, key);
    let key_width = match &key_doc {
        Doc::Text(s) => s.len(),
        _ => usize::MAX,
    };
    // `isObjectPropertyWithShortKey`: width < tabWidth + 3.
    let has_short_key = key_width < 2 + 3;
    print_assignment(ctx, key_doc, text(":"), value, has_short_key)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    BreakAfterOperator,
    NeverBreakAfterOperator,
    Fluid,
}

/// `chooseLayout` for a left side that cannot break.
fn choose_layout(ctx: &Ctx<'_>, rhs: &Expr, has_short_key: bool) -> Layout {
    // shouldBreakAfterOperator
    let break_after = if has_short_key {
        false
    } else {
        matches!(rhs, Expr::Str(_)) || is_poorly_breakable_member_or_call_chain(ctx, rhs, false)
    };
    if break_after {
        return Layout::BreakAfterOperator;
    }
    if has_short_key {
        return Layout::NeverBreakAfterOperator;
    }
    Layout::Fluid
}

/// `printAssignment`.
fn print_assignment(ctx: &Ctx<'_>, lhs: Doc, op: Doc, rhs: &Expr, has_short_key: bool) -> Doc {
    let layout = choose_layout(ctx, rhs, has_short_key);
    let rhs_doc = print_expr(
        ctx,
        rhs,
        Parent::Other,
        &ArgOpts {
            expand_last_arg: false,
        },
    );
    match layout {
        Layout::BreakAfterOperator => group(concat(vec![
            group(lhs),
            op,
            group(indent(concat(vec![line(), rhs_doc]))),
        ])),
        Layout::NeverBreakAfterOperator => group(concat(vec![group(lhs), op, text(" "), rhs_doc])),
        Layout::Fluid => {
            let id = ctx.id();
            group(concat(vec![
                group(lhs),
                op,
                group_id(indent(line()), id),
                Doc::LineSuffixBoundary,
                indent_if_break(rhs_doc, id),
            ]))
        }
    }
}

/// `printArrowFunction` for a single arrow with an expression body.
fn print_arrow(ctx: &Ctx<'_>, params: &[String], body: &Expr, expand_last_arg: bool) -> Doc {
    let signature = text(format!("({})", params.join(", ")));
    let body_doc = print_expr(
        ctx,
        body,
        Parent::Other,
        &ArgOpts {
            expand_last_arg: false,
        },
    );
    // mayBreakAfterShortPrefix
    let same_line = matches!(body, Expr::Object { .. } | Expr::Arrow { .. });
    let body_part = if same_line {
        concat(vec![text(" "), body_doc])
    } else {
        concat(vec![
            indent(concat(vec![line(), body_doc])),
            if expand_last_arg {
                if_break(text(","), empty())
            } else {
                empty()
            },
            if expand_last_arg { softline() } else { empty() },
        ])
    };
    group(concat(vec![
        group(signature),
        text(" =>"),
        group(body_part),
    ]))
}

/// `printCallArguments`.
fn print_call_arguments(ctx: &Ctx<'_>, args: &[Expr]) -> Doc {
    if args.is_empty() {
        return group(text("()"));
    }
    let last = args.len() - 1;
    let printed: Vec<Doc> = args
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let d = print_expr(
                ctx,
                a,
                Parent::Other,
                &ArgOpts {
                    expand_last_arg: false,
                },
            );
            if i == last {
                d
            } else {
                concat(vec![d, text(","), line()])
            }
        })
        .collect();
    let trailing_comma = if_break(text(","), empty());
    let all_broken_out = |printed: &[Doc]| {
        group_break(
            concat(vec![
                text("("),
                indent(concat(
                    std::iter::once(line())
                        .chain(printed.iter().cloned())
                        .collect(),
                )),
                trailing_comma.clone(),
                line(),
                text(")"),
            ]),
            true,
        )
    };
    if should_expand_last_arg(args) {
        let head: Vec<Doc> = printed[..last].to_vec();
        if head.iter().any(will_break) {
            return all_broken_out(&printed);
        }
        let last_doc = print_expr(
            ctx,
            &args[last],
            Parent::Other,
            &ArgOpts {
                expand_last_arg: true,
            },
        );
        let hug = |last_doc: Doc| {
            let mut v = vec![text("(")];
            v.extend(head.iter().cloned());
            v.push(last_doc);
            v.push(text(")"));
            concat(v)
        };
        if will_break(&last_doc) {
            return concat(vec![
                Doc::BreakParent,
                conditional_group(vec![
                    hug(group_break(last_doc, true)),
                    all_broken_out(&printed),
                ]),
            ]);
        }
        return conditional_group(vec![
            hug(last_doc.clone()),
            hug(group_break(last_doc, true)),
            all_broken_out(&printed),
        ]);
    }
    let any_breaks = printed.iter().any(will_break);
    group_break(
        concat(vec![
            text("("),
            indent(concat(
                std::iter::once(softline())
                    .chain(printed.into_iter())
                    .collect(),
            )),
            trailing_comma,
            softline(),
            text(")"),
        ]),
        any_breaks,
    )
}

/// `printCallExpression`.
fn print_call(ctx: &Ctx<'_>, call: &Expr, _parent: Parent) -> Doc {
    let Expr::Call {
        callee,
        args,
        type_args,
    } = call
    else {
        unreachable!()
    };
    if matches!(&**callee, Expr::Member { .. }) {
        return print_member_chain(ctx, call);
    }
    let callee_doc = print_expr(
        ctx,
        callee,
        Parent::CalleeOrObject,
        &ArgOpts {
            expand_last_arg: false,
        },
    );
    let contents = concat(vec![
        callee_doc,
        type_args
            .as_ref()
            .map(|t| text(format!("<{t}>")))
            .unwrap_or_else(empty),
        print_call_arguments(ctx, args),
    ]);
    if matches!(&**callee, Expr::Call { .. }) {
        group(contents)
    } else {
        contents
    }
}

enum ChainNode<'e> {
    Head(&'e Expr),
    Member(&'e str),
    Call {
        args: &'e [Expr],
        type_args: Option<&'e str>,
    },
}

/// `printMemberChain`.
fn print_member_chain(ctx: &Ctx<'_>, call: &Expr) -> Doc {
    // Linearize: head, then alternating member lookups and calls.
    let mut nodes: Vec<ChainNode<'_>> = Vec::new();
    let mut cur = call;
    loop {
        match cur {
            Expr::Call {
                callee,
                args,
                type_args,
            } if matches!(&**callee, Expr::Member { .. } | Expr::Call { .. }) => {
                nodes.push(ChainNode::Call {
                    args,
                    type_args: type_args.as_deref(),
                });
                cur = callee;
            }
            Expr::Member { object, property } => {
                nodes.push(ChainNode::Member(property));
                cur = object;
            }
            other => {
                nodes.push(ChainNode::Head(other));
                break;
            }
        }
    }
    nodes.reverse();
    let printed: Vec<Doc> = nodes
        .iter()
        .map(|n| match n {
            ChainNode::Head(e) => print_expr(
                ctx,
                e,
                Parent::Other,
                &ArgOpts {
                    expand_last_arg: false,
                },
            ),
            ChainNode::Member(p) => text(format!(".{p}")),
            ChainNode::Call { args, type_args } => concat(vec![
                type_args
                    .map(|t| text(format!("<{t}>")))
                    .unwrap_or_else(empty),
                print_call_arguments(ctx, args),
            ]),
        })
        .collect();

    // groups[0]: the head, then calls; then (head not a call) member pairs.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = vec![0];
    let mut i = 1;
    while i < nodes.len() {
        if matches!(nodes[i], ChainNode::Call { .. }) {
            current.push(i);
            i += 1;
        } else {
            break;
        }
    }
    let head_is_call = matches!(nodes[0], ChainNode::Head(Expr::Call { .. }));
    if !head_is_call {
        while i + 1 < nodes.len() {
            if matches!(nodes[i], ChainNode::Member(_))
                && matches!(nodes[i + 1], ChainNode::Member(_))
            {
                current.push(i);
                i += 1;
            } else {
                break;
            }
        }
    }
    groups.push(current);
    current = Vec::new();
    let mut has_seen_call = false;
    while i < nodes.len() {
        if has_seen_call && matches!(nodes[i], ChainNode::Member(_)) {
            groups.push(std::mem::take(&mut current));
            has_seen_call = false;
        }
        if matches!(nodes[i], ChainNode::Call { .. }) {
            has_seen_call = true;
        }
        current.push(i);
        i += 1;
    }
    if !current.is_empty() {
        groups.push(current);
    }

    let should_merge = groups.len() >= 2
        && groups[0].len() == 1
        && matches!(&nodes[0], ChainNode::Head(Expr::Ident(n)) if is_factory(n));

    let print_group = |g: &[usize]| concat(g.iter().map(|&i| printed[i].clone()).collect());
    let printed_groups: Vec<Doc> = groups.iter().map(|g| print_group(g)).collect();
    let one_line = concat(printed_groups.clone());
    let cutoff = if should_merge { 3 } else { 2 };
    if groups.len() <= cutoff {
        return group(one_line);
    }
    let rest_from = if should_merge { 2 } else { 1 };
    let expanded = concat(vec![
        print_group(&groups[0]),
        if should_merge {
            print_group(&groups[1])
        } else {
            empty()
        },
        indent(concat(vec![
            hardline(),
            join(hardline(), printed_groups[rest_from..].to_vec()),
        ])),
    ]);
    let call_nodes: Vec<&[Expr]> = nodes
        .iter()
        .filter_map(|n| match n {
            ChainNode::Call { args, .. } => Some(*args),
            _ => None,
        })
        .collect();
    let last_group_will_break_and_other_calls_have_function_arguments = {
        let last_is_call = groups
            .last()
            .and_then(|g| g.last())
            .is_some_and(|&i| matches!(nodes[i], ChainNode::Call { .. }));
        last_is_call
            && will_break(printed_groups.last().unwrap())
            && call_nodes[..call_nodes.len().saturating_sub(1)]
                .iter()
                .any(|args| args.iter().any(|a| matches!(a, Expr::Arrow { .. })))
    };
    let result = if (call_nodes.len() > 2
        && call_nodes
            .iter()
            .any(|args| args.iter().any(|a| !is_simple_call_argument(a, 2))))
        || printed_groups[..printed_groups.len() - 1]
            .iter()
            .any(will_break)
        || last_group_will_break_and_other_calls_have_function_arguments
    {
        group(expanded)
    } else {
        concat(vec![
            if will_break(&one_line) {
                Doc::BreakParent
            } else {
                empty()
            },
            conditional_group(vec![one_line, expanded]),
        ])
    };
    member_chain(result)
}

// ---- statements ----

/// `const name[: type] = init`, with `export` when asked.
fn variable_declaration(
    ctx: &Ctx<'_>,
    export: bool,
    name: &str,
    type_ann: Option<&str>,
    init: &Expr,
) -> Doc {
    let lhs = match type_ann {
        Some(t) => text(format!("{name}: {t}")),
        None => text(name.to_string()),
    };
    let declarator = print_assignment(ctx, lhs, text(" ="), init, false);
    group(concat(vec![
        text(if export { "export const " } else { "const " }),
        declarator,
        ctx.semi(),
    ]))
}

fn update_call(ctx: &Ctx<'_>, components: &[ComponentPiece]) -> Expr {
    let _ = ctx;
    Expr::Object {
        props: components
            .iter()
            .map(|c| {
                (
                    c.key.to_string(),
                    Expr::Call {
                        callee: Box::new(Expr::Ident("lazyRouteComponent".into())),
                        args: vec![
                            Expr::Arrow {
                                params: vec![],
                                body: Box::new(Expr::Import(format!("./{}", c.import_path))),
                            },
                            Expr::Str(c.export_name.clone()),
                        ],
                        type_args: None,
                    },
                )
            })
            .collect(),
        broken: true,
    }
}

fn call(callee: Expr, property: &str, args: Vec<Expr>, type_args: Option<&str>) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Member {
            object: Box::new(callee),
            property: property.to_string(),
        }),
        args,
        type_args: type_args.map(|s| s.to_string()),
    }
}

fn type_doc(ctx: &Ctx<'_>, t: &TypeRef) -> Doc {
    match t {
        TypeRef::Typeof(n) => text(format!("typeof {n}")),
        TypeRef::Name(n) => text(n.clone()),
        TypeRef::Lit(l) => text(ctx.string(l)),
        TypeRef::Union(lits) if lits.is_empty() => text("never"),
        TypeRef::Union(lits) if lits.len() == 1 => text(ctx.string(&lits[0])),
        TypeRef::Union(lits) => {
            let mut parts = Vec::new();
            for (i, l) in lits.iter().enumerate() {
                if i == 0 {
                    parts.push(if_break(text("| "), empty()));
                } else {
                    parts.push(line());
                    parts.push(text("| "));
                }
                parts.push(text(ctx.string(l)));
            }
            group(indent(concat(vec![softline(), group(concat(parts))])))
        }
    }
}

/// An interface body (`TSInterfaceBody`): members one per line.
fn interface_body(ctx: &Ctx<'_>, members: Vec<Doc>) -> Doc {
    if members.is_empty() {
        return text("{}");
    }
    let mut parts = Vec::new();
    for (i, m) in members.into_iter().enumerate() {
        if i > 0 {
            parts.push(hardline());
        }
        parts.push(m);
        parts.push(ctx.semi());
    }
    concat(vec![
        text("{"),
        indent(concat(vec![hardline(), concat(parts)])),
        hardline(),
        text("}"),
    ])
}

fn property_signature(ctx: &Ctx<'_>, key: &str, t: &TypeRef) -> Doc {
    group(concat(vec![
        print_key(ctx, key),
        text(": "),
        type_doc(ctx, t),
    ]))
}

/// A `TSTypeLiteral` member list, expanded (the generator's text has a
/// newline after its brace).
fn type_literal(ctx: &Ctx<'_>, fields: &[(&'static str, TypeRef)]) -> Doc {
    let n = fields.len();
    let mut parts = Vec::new();
    for (i, (k, t)) in fields.iter().enumerate() {
        if i > 0 {
            parts.push(line());
        }
        parts.push(property_signature(ctx, k, t));
        let last = i + 1 == n;
        parts.push(if last {
            if ctx.config.semicolons {
                if_break(text(";"), empty())
            } else {
                empty()
            }
        } else if ctx.config.semicolons {
            text(";")
        } else {
            if_break(empty(), text(";"))
        });
    }
    group_break(
        concat(vec![
            text("{"),
            indent(concat(vec![line(), concat(parts)])),
            line(),
            text("}"),
        ]),
        true,
    )
}

pub fn print_stmt(stmt: &Stmt, config: &Config) -> String {
    let ctx = Ctx {
        config,
        next_group: std::cell::Cell::new(1),
    };
    let doc = stmt_doc(&ctx, stmt);
    print(doc)
}

fn stmt_doc(ctx: &Ctx<'_>, stmt: &Stmt) -> Doc {
    match stmt {
        Stmt::Verbatim(s) => text(s.clone()),
        Stmt::Import {
            type_only,
            specifiers,
            source,
        } => {
            let specs: Vec<Doc> = specifiers
                .iter()
                .map(|(imported, local)| match local {
                    Some(l) => text(format!("{imported} as {l}")),
                    None => text(imported.clone()),
                })
                .collect();
            let can_break = specs.len() > 1;
            let braces = if can_break {
                group(concat(vec![
                    text("{"),
                    indent(concat(vec![
                        line(),
                        join(concat(vec![text(","), line()]), specs),
                    ])),
                    if_break(text(","), empty()),
                    line(),
                    text("}"),
                ]))
            } else {
                concat(vec![text("{ "), concat(specs), text(" }")])
            };
            concat(vec![
                text(if *type_only {
                    "import type "
                } else {
                    "import "
                }),
                braces,
                text(" from "),
                text(ctx.string(source)),
                ctx.semi(),
            ])
        }
        Stmt::VirtualRoute {
            variable,
            route_path,
        } => {
            let init = Expr::Call {
                callee: Box::new(Expr::Call {
                    callee: Box::new(Expr::Ident("createFileRoute".into())),
                    args: vec![Expr::Str(route_path.clone())],
                    type_args: None,
                }),
                args: vec![],
                type_args: None,
            };
            variable_declaration(ctx, false, &format!("{variable}RouteImport"), None, &init)
        }
        Stmt::RouteUpdate {
            variable,
            id,
            path,
            parent,
            as_any,
            loader,
            components,
            lazy,
        } => {
            let mut props = vec![("id".to_string(), Expr::Str(id.clone()))];
            if let Some(p) = path {
                props.push(("path".to_string(), Expr::Str(p.clone())));
            }
            props.push((
                "getParentRoute".to_string(),
                Expr::Arrow {
                    params: vec![],
                    body: Box::new(Expr::Ident(parent.clone())),
                },
            ));
            let options = Expr::Object {
                props,
                broken: true,
            };
            let options = if *as_any {
                Expr::AsAny(Box::new(options))
            } else {
                options
            };
            let mut chain = call(
                Expr::Ident(format!("{variable}RouteImport")),
                "update",
                vec![options],
                None,
            );
            if let Some(l) = loader {
                let arg = Expr::Object {
                    props: vec![(
                        "loader".into(),
                        Expr::Call {
                            callee: Box::new(Expr::Ident("lazyFn".into())),
                            args: vec![
                                Expr::Arrow {
                                    params: vec![],
                                    body: Box::new(Expr::Import(format!("./{l}"))),
                                },
                                Expr::Str("loader".into()),
                            ],
                            type_args: None,
                        },
                    )],
                    broken: false,
                };
                chain = call(chain, "updateLoader", vec![arg], None);
            }
            if !components.is_empty() {
                chain = call(chain, "update", vec![update_call(ctx, components)], None);
            }
            if let Some((p, accessor)) = lazy {
                let (obj, prop) = accessor.split_once('.').unwrap_or(("d", "Route"));
                let body = call(
                    Expr::Import(format!("./{p}")),
                    "then",
                    vec![Expr::Arrow {
                        params: vec!["d".into()],
                        body: Box::new(Expr::Member {
                            object: Box::new(Expr::Ident(obj.to_string())),
                            property: prop.to_string(),
                        }),
                    }],
                    None,
                );
                chain = call(
                    chain,
                    "lazy",
                    vec![Expr::Arrow {
                        params: vec![],
                        body: Box::new(body),
                    }],
                    None,
                );
            }
            variable_declaration(ctx, false, &format!("{variable}Route"), None, &chain)
        }
        Stmt::RootRouteTree {
            components,
            file_types,
        } => {
            let mut chain = Expr::Ident("rootRouteImport".into());
            if !components.is_empty() {
                chain = call(chain, "update", vec![update_call(ctx, components)], None);
            }
            chain = call(
                chain,
                "_addFileChildren",
                vec![Expr::Ident("rootRouteChildren".into())],
                None,
            );
            if *file_types {
                chain = call(chain, "_addFileTypes", vec![], Some("FileRouteTypes"));
            }
            variable_declaration(ctx, true, "routeTree", None, &chain)
        }
        Stmt::Interface {
            export,
            name,
            members,
        } => {
            let body = interface_body(
                ctx,
                members
                    .iter()
                    .map(|(k, t)| property_signature(ctx, k, t))
                    .collect(),
            );
            concat(vec![
                text(if *export {
                    "export interface "
                } else {
                    "interface "
                }),
                text(name.clone()),
                text(" "),
                body,
            ])
        }
        Stmt::DeclareModule {
            module,
            interface_name,
            entries,
        } => {
            let members: Vec<Doc> = entries
                .iter()
                .map(|(id, fields)| {
                    group(concat(vec![
                        print_key(ctx, id),
                        text(": "),
                        type_literal(ctx, fields),
                    ]))
                })
                .collect();
            let interface = concat(vec![
                text("interface "),
                text(interface_name.clone()),
                text(" "),
                interface_body(ctx, members),
            ]);
            concat(vec![
                text("declare module "),
                text(ctx.string(module)),
                text(" "),
                group(concat(vec![
                    text("{"),
                    indent(concat(vec![hardline(), interface])),
                    hardline(),
                    text("}"),
                ])),
            ])
        }
        Stmt::ModuleInterface {
            module,
            name,
            members,
        } => {
            let interface = concat(vec![
                text("interface "),
                text(name.clone()),
                text(" "),
                interface_body(
                    ctx,
                    members
                        .iter()
                        .map(|(k, t)| property_signature(ctx, k, t))
                        .collect(),
                ),
            ]);
            concat(vec![
                text("declare module "),
                text(ctx.string(module)),
                text(" "),
                group(concat(vec![
                    text("{"),
                    indent(concat(vec![hardline(), interface])),
                    hardline(),
                    text("}"),
                ])),
            ])
        }
        Stmt::ChildrenConst {
            export,
            name,
            type_name,
            props,
        } => {
            let init = Expr::Object {
                props: props
                    .iter()
                    .map(|(k, v)| (k.clone(), Expr::Ident(v.clone())))
                    .collect(),
                broken: true,
            };
            variable_declaration(ctx, *export, name, type_name.as_deref(), &init)
        }
        Stmt::WithChildren {
            variable,
            route,
            children,
        } => {
            let init = call(
                Expr::Ident(route.clone()),
                "_addFileChildren",
                vec![Expr::Ident(children.clone())],
                None,
            );
            variable_declaration(ctx, false, variable, None, &init)
        }
    }
}
