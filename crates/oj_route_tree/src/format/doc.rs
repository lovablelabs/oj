// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Prettier's document model and its printer (prettier 3.10.1,
//! `src/document/printer/printer.js`), for the pieces the generated route
//! tree needs: text, lines, groups with their expanded states and ids,
//! indentation, `ifBreak`, `indentIfBreak`, `breakParent` and the member
//! chain label. The width is 80, the indent two spaces, as the generator's
//! Prettier call leaves them.

use std::rc::Rc;

pub const PRINT_WIDTH: usize = 80;
const TAB: &str = "  ";

pub type GroupId = u32;

#[derive(Clone, Debug)]
pub enum Doc {
    Text(Rc<str>),
    Concat(Vec<Doc>),
    /// `line` (soft: false), `softline` (soft: true) or `hardline` (hard).
    Line {
        soft: bool,
        hard: bool,
    },
    Group {
        contents: Box<Doc>,
        /// `shouldBreak`, or a break propagated from a hard line inside.
        break_: bool,
        /// A conditional group's states, least expanded first; `contents`
        /// is the first one.
        expanded_states: Option<Vec<Doc>>,
        id: Option<GroupId>,
    },
    Indent(Box<Doc>),
    IndentIfBreak {
        contents: Box<Doc>,
        group_id: GroupId,
    },
    IfBreak {
        break_contents: Box<Doc>,
        flat_contents: Box<Doc>,
        group_id: Option<GroupId>,
    },
    BreakParent,
    LineSuffixBoundary,
    /// prettier's `label({ memberChain: true }, doc)`.
    MemberChain(Box<Doc>),
}

pub fn text(s: impl Into<Rc<str>>) -> Doc {
    Doc::Text(s.into())
}

pub fn concat(parts: Vec<Doc>) -> Doc {
    Doc::Concat(parts)
}

pub fn empty() -> Doc {
    Doc::Concat(Vec::new())
}

pub const fn line() -> Doc {
    Doc::Line {
        soft: false,
        hard: false,
    }
}

pub const fn softline() -> Doc {
    Doc::Line {
        soft: true,
        hard: false,
    }
}

/// prettier's `hardline`: a hard line that also breaks its parents.
pub fn hardline() -> Doc {
    Doc::Concat(vec![
        Doc::Line {
            soft: false,
            hard: true,
        },
        Doc::BreakParent,
    ])
}

pub fn group(contents: Doc) -> Doc {
    Doc::Group {
        contents: Box::new(contents),
        break_: false,
        expanded_states: None,
        id: None,
    }
}

pub fn group_break(contents: Doc, should_break: bool) -> Doc {
    Doc::Group {
        contents: Box::new(contents),
        break_: should_break,
        expanded_states: None,
        id: None,
    }
}

pub fn group_id(contents: Doc, id: GroupId) -> Doc {
    Doc::Group {
        contents: Box::new(contents),
        break_: false,
        expanded_states: None,
        id: Some(id),
    }
}

pub fn conditional_group(states: Vec<Doc>) -> Doc {
    let first = states.first().cloned().unwrap_or_else(empty);
    Doc::Group {
        contents: Box::new(first),
        break_: false,
        expanded_states: Some(states),
        id: None,
    }
}

pub fn indent(contents: Doc) -> Doc {
    Doc::Indent(Box::new(contents))
}

pub fn indent_if_break(contents: Doc, group_id: GroupId) -> Doc {
    Doc::IndentIfBreak {
        contents: Box::new(contents),
        group_id,
    }
}

pub fn if_break(break_contents: Doc, flat_contents: Doc) -> Doc {
    Doc::IfBreak {
        break_contents: Box::new(break_contents),
        flat_contents: Box::new(flat_contents),
        group_id: None,
    }
}

pub fn join(sep: Doc, parts: Vec<Doc>) -> Doc {
    let mut out = Vec::with_capacity(parts.len() * 2);
    for (i, p) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(sep.clone());
        }
        out.push(p);
    }
    Doc::Concat(out)
}

pub fn member_chain(doc: Doc) -> Doc {
    Doc::MemberChain(Box::new(doc))
}

pub fn is_member_chain(doc: &Doc) -> bool {
    matches!(doc, Doc::MemberChain(_))
}

/// prettier's `willBreak`: a group already broken, a hard line or a
/// `breakParent` somewhere inside (a conditional group counts only its
/// first state, the way `findInDoc` walks it).
pub fn will_break(doc: &Doc) -> bool {
    match doc {
        Doc::Text(_) => false,
        Doc::Concat(parts) => parts.iter().any(will_break),
        Doc::Line { hard, .. } => *hard,
        Doc::Group {
            contents, break_, ..
        } => *break_ || will_break(contents),
        Doc::Indent(c) | Doc::IndentIfBreak { contents: c, .. } | Doc::MemberChain(c) => {
            will_break(c)
        }
        Doc::IfBreak {
            break_contents,
            flat_contents,
            ..
        } => will_break(break_contents) || will_break(flat_contents),
        Doc::BreakParent => true,
        Doc::LineSuffixBoundary => false,
    }
}

/// prettier's `propagateBreaks`: a hard line or `breakParent` breaks every
/// enclosing group up to, not through, a conditional group. Returns whether
/// the doc forces a break on its parent.
fn propagate_breaks(doc: &mut Doc) -> bool {
    match doc {
        Doc::Text(_) | Doc::LineSuffixBoundary => false,
        Doc::Line { hard, .. } => *hard,
        Doc::BreakParent => true,
        Doc::Concat(parts) => {
            let mut any = false;
            for p in parts.iter_mut() {
                any |= propagate_breaks(p);
            }
            any
        }
        Doc::Indent(c) | Doc::IndentIfBreak { contents: c, .. } | Doc::MemberChain(c) => {
            propagate_breaks(c)
        }
        Doc::IfBreak {
            break_contents,
            flat_contents,
            ..
        } => {
            let a = propagate_breaks(break_contents);
            let b = propagate_breaks(flat_contents);
            a || b
        }
        Doc::Group {
            contents,
            break_,
            expanded_states,
            ..
        } => {
            if let Some(states) = expanded_states {
                // The first state is `contents`; the states are walked, the
                // group's own flag is only ever the explicit one.
                for s in states.iter_mut() {
                    propagate_breaks(s);
                }
                propagate_breaks(contents);
                *break_
            } else {
                if propagate_breaks(contents) {
                    *break_ = true;
                }
                *break_
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Break,
    Flat,
}

struct Cmd<'a> {
    indent: usize,
    mode: Mode,
    doc: &'a Doc,
}

fn width(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        unicode_width::UnicodeWidthStr::width(s)
    }
}

fn group_mode(map: &[(GroupId, Mode)], id: GroupId) -> Option<Mode> {
    map.iter().rev().find(|(g, _)| *g == id).map(|(_, m)| *m)
}

/// prettier's `fits`: whether `next` and then the rest of the queue, up to
/// the first line break, fit in `remaining` columns.
fn fits(
    next: (Mode, &Doc),
    rest: &[Cmd<'_>],
    mut remaining: isize,
    group_modes: &[(GroupId, Mode)],
    must_be_flat: bool,
) -> bool {
    let mut rest_idx = rest.len();
    let mut pending_space = false;
    let mut cmds: Vec<(Mode, &Doc)> = vec![next];
    while remaining >= 0 {
        let Some((mode, doc)) = cmds.pop() else {
            if rest_idx == 0 {
                return true;
            }
            rest_idx -= 1;
            cmds.push((rest[rest_idx].mode, rest[rest_idx].doc));
            continue;
        };
        match doc {
            Doc::Text(s) => {
                if !s.is_empty() {
                    if pending_space {
                        remaining -= 1;
                        pending_space = false;
                    }
                    remaining -= width(s) as isize;
                }
            }
            Doc::Concat(parts) => {
                for p in parts.iter().rev() {
                    cmds.push((mode, p));
                }
            }
            Doc::Indent(c) | Doc::IndentIfBreak { contents: c, .. } | Doc::MemberChain(c) => {
                cmds.push((mode, c));
            }
            Doc::Group {
                contents,
                break_,
                expanded_states,
                ..
            } => {
                if must_be_flat && *break_ {
                    return false;
                }
                let gm = if *break_ { Mode::Break } else { mode };
                let c = match expanded_states {
                    Some(states) if gm == Mode::Break => states.last().unwrap_or(contents),
                    _ => contents,
                };
                cmds.push((gm, c));
            }
            Doc::IfBreak {
                break_contents,
                flat_contents,
                group_id,
            } => {
                let gm = match group_id {
                    Some(id) => group_mode(group_modes, *id).unwrap_or(Mode::Flat),
                    None => mode,
                };
                let c = if gm == Mode::Break {
                    break_contents
                } else {
                    flat_contents
                };
                cmds.push((mode, c));
            }
            Doc::Line { soft, hard } => {
                if mode == Mode::Break || *hard {
                    return true;
                }
                if !*soft {
                    pending_space = true;
                }
            }
            Doc::BreakParent | Doc::LineSuffixBoundary => {}
        }
    }
    false
}

/// prettier's `printDocToString`.
pub fn print(mut doc: Doc) -> String {
    propagate_breaks(&mut doc);
    let mut out = String::new();
    let mut pos: usize = 0;
    let mut group_modes: Vec<(GroupId, Mode)> = Vec::new();
    let mut should_remeasure = false;
    let mut cmds: Vec<Cmd<'_>> = vec![Cmd {
        indent: 0,
        mode: Mode::Break,
        doc: &doc,
    }];
    while let Some(Cmd { indent, mode, doc }) = cmds.pop() {
        match doc {
            Doc::Text(s) => {
                out.push_str(s);
                pos += width(s);
            }
            Doc::Concat(parts) => {
                for p in parts.iter().rev() {
                    cmds.push(Cmd {
                        indent,
                        mode,
                        doc: p,
                    });
                }
            }
            Doc::Indent(c) => cmds.push(Cmd {
                indent: indent + 1,
                mode,
                doc: c,
            }),
            Doc::MemberChain(c) => cmds.push(Cmd {
                indent,
                mode,
                doc: c,
            }),
            Doc::Group {
                contents,
                break_,
                expanded_states,
                id,
            } => {
                let cmd = 'g: {
                    if mode == Mode::Flat && !should_remeasure {
                        break 'g Cmd {
                            indent,
                            mode: if *break_ { Mode::Break } else { Mode::Flat },
                            doc: contents,
                        };
                    }
                    should_remeasure = false;
                    let remaining = PRINT_WIDTH as isize - pos as isize;
                    if !*break_
                        && fits(
                            (Mode::Flat, contents),
                            &cmds,
                            remaining,
                            &group_modes,
                            false,
                        )
                    {
                        break 'g Cmd {
                            indent,
                            mode: Mode::Flat,
                            doc: contents,
                        };
                    }
                    let Some(states) = expanded_states else {
                        break 'g Cmd {
                            indent,
                            mode: Mode::Break,
                            doc: contents,
                        };
                    };
                    if !*break_ && states.len() > 2 {
                        for s in &states[1..states.len() - 1] {
                            if fits((Mode::Flat, s), &cmds, remaining, &group_modes, false) {
                                break 'g Cmd {
                                    indent,
                                    mode: Mode::Flat,
                                    doc: s,
                                };
                            }
                        }
                    }
                    Cmd {
                        indent,
                        mode: Mode::Break,
                        doc: states.last().unwrap_or(contents),
                    }
                };
                if let Some(id) = id {
                    group_modes.push((*id, cmd.mode));
                }
                cmds.push(cmd);
            }
            Doc::IfBreak {
                break_contents,
                flat_contents,
                group_id,
            } => {
                let gm = match group_id {
                    Some(id) => group_mode(&group_modes, *id),
                    None => Some(mode),
                };
                match gm {
                    Some(Mode::Break) => cmds.push(Cmd {
                        indent,
                        mode,
                        doc: break_contents,
                    }),
                    Some(Mode::Flat) => cmds.push(Cmd {
                        indent,
                        mode,
                        doc: flat_contents,
                    }),
                    None => {}
                }
            }
            Doc::IndentIfBreak { contents, group_id } => {
                match group_mode(&group_modes, *group_id) {
                    // In break mode the contents print indented, as
                    // prettier's `indentDoc(doc.contents)` has them.
                    Some(Mode::Break) => cmds.push(Cmd {
                        indent: indent + 1,
                        mode,
                        doc: contents,
                    }),
                    Some(Mode::Flat) => cmds.push(Cmd {
                        indent,
                        mode,
                        doc: contents,
                    }),
                    None => {}
                }
            }
            Doc::Line { soft, hard } => {
                let newline = match mode {
                    Mode::Flat if !*hard => {
                        if !*soft {
                            out.push(' ');
                            pos += 1;
                        }
                        false
                    }
                    Mode::Flat => {
                        should_remeasure = true;
                        true
                    }
                    Mode::Break => true,
                };
                if newline {
                    let trimmed = out.trim_end_matches([' ', '\t']).len();
                    out.truncate(trimmed);
                    out.push('\n');
                    for _ in 0..indent {
                        out.push_str(TAB);
                    }
                    pos = indent * TAB.len();
                }
            }
            Doc::BreakParent | Doc::LineSuffixBoundary => {}
        }
    }
    out
}
