// parity: stylex-0.19.2 packages/@stylexjs/babel-plugin/src/index.js processStylexRules

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasher, BuildHasherDefault};
use std::sync::{Arc, Weak};

use crate::fxhash::{FxHashMap, FxHashSet};
use crate::jsrt::is_js_whitespace;
use crate::rules::StylexRule;
use crate::shared::media_query::{WidthBound, WidthBoundKind, width_sort_bound};
use crate::shared::priorities::get_priority;
use crate::timings::{self, Stage};

const LOGICAL_FLOAT_START_VAR: &str = "--stylex-logical-start";
const LOGICAL_FLOAT_END_VAR: &str = "--stylex-logical-end";

pub type Comparator = fn(&str, &str) -> Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayersConfig {
    Off,
    On {
        before: Vec<String>,
        after: Vec<String>,
        prefix: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssembleConfig {
    pub use_layers: LayersConfig,
    pub use_legacy_classnames_sort: bool,
    pub legacy_disable_layers: bool,
    pub enable_ltr_rtl_comments: bool,
}

impl Default for AssembleConfig {
    fn default() -> Self {
        AssembleConfig {
            use_layers: LayersConfig::Off,
            use_legacy_classnames_sort: false,
            legacy_disable_layers: false,
            enable_ltr_rtl_comments: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AssembleError {
    // Message text mirrors the upstream throw byte for byte.
    #[error("circular reference detected for constant {0}")]
    CircularConst(String),
    #[error("unsupported processStylexRules config: {0}")]
    Unsupported(String),
    #[error("invalid processStylexRules config: {0}")]
    InvalidConfig(String),
}

impl AssembleConfig {
    // Mirrors the upstream raw-config parse: `boolean` is shorthand for `{useLayers}`,
    // `useLayers !== false` turns layers on, falsy prefix means no prefix.
    pub fn from_json(v: &serde_json::Value) -> Result<Self, AssembleError> {
        use serde_json::Value;
        let obj = match v {
            Value::Bool(b) => {
                return Ok(AssembleConfig {
                    use_layers: if *b {
                        LayersConfig::on_empty()
                    } else {
                        LayersConfig::Off
                    },
                    ..AssembleConfig::default()
                });
            }
            Value::Null => return Ok(AssembleConfig::default()),
            Value::Object(o) => o,
            other => {
                return Err(AssembleError::InvalidConfig(format!(
                    "expected boolean or object, got {other}"
                )));
            }
        };
        let use_layers = match obj.get("useLayers") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => LayersConfig::Off,
            Some(Value::Bool(true)) => LayersConfig::on_empty(),
            Some(Value::Object(l)) => {
                let list = |key: &str| -> Result<Vec<String>, AssembleError> {
                    match l.get(key) {
                        None | Some(Value::Null) => Ok(vec![]),
                        Some(Value::Array(a)) => a
                            .iter()
                            .map(|s| {
                                s.as_str().map(str::to_string).ok_or_else(|| {
                                    AssembleError::InvalidConfig(format!(
                                        "useLayers.{key} entries must be strings"
                                    ))
                                })
                            })
                            .collect(),
                        Some(other) => Err(AssembleError::InvalidConfig(format!(
                            "useLayers.{key} must be an array, got {other}"
                        ))),
                    }
                };
                let prefix = match l.get("prefix") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(other) => {
                        return Err(AssembleError::InvalidConfig(format!(
                            "useLayers.prefix must be a string, got {other}"
                        )));
                    }
                };
                LayersConfig::On {
                    before: list("before")?,
                    after: list("after")?,
                    prefix,
                }
            }
            Some(other) => {
                return Err(AssembleError::InvalidConfig(format!(
                    "useLayers must be boolean or object, got {other}"
                )));
            }
        };
        Ok(AssembleConfig {
            use_layers,
            use_legacy_classnames_sort: obj.get("useLegacyClassnamesSort").is_some_and(js_truthy),
            legacy_disable_layers: obj.get("legacyDisableLayers").is_some_and(js_truthy),
            enable_ltr_rtl_comments: obj.get("enableLTRRTLComments").is_some_and(js_truthy),
        })
    }
}

impl LayersConfig {
    fn on_empty() -> Self {
        LayersConfig::On {
            before: vec![],
            after: vec![],
            prefix: None,
        }
    }
}

fn js_truthy(v: &serde_json::Value) -> bool {
    use serde_json::Value;
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

// JS string|number const value; `Other` covers metadata that upstream would
// stringify via String().
#[derive(Clone, Debug, PartialEq)]
enum ConstVal {
    Str(String),
    Num(f64),
    Other(serde_json::Value),
}

impl ConstVal {
    fn from_json(v: &serde_json::Value) -> ConstVal {
        match v {
            serde_json::Value::String(s) => ConstVal::Str(s.clone()),
            serde_json::Value::Number(n) => ConstVal::Num(n.as_f64().unwrap_or(f64::NAN)),
            other => match crate::rules::non_finite_from_tag(other) {
                Some(x) => ConstVal::Num(x),
                None => ConstVal::Other(other.clone()),
            },
        }
    }

    fn to_js_string(&self) -> String {
        match self {
            ConstVal::Str(s) => s.clone(),
            ConstVal::Num(n) => crate::jsrt::js_number_to_string(*n),
            ConstVal::Other(v) => js_string_of_value(v),
        }
    }
}

fn js_string_of_value(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => crate::jsrt::js_number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // Array.prototype.toString: elements joined by ',', null → ''.
        Value::Array(a) => a
            .iter()
            .map(|e| {
                if e.is_null() {
                    String::new()
                } else {
                    js_string_of_value(e)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

pub fn assemble(rules: &[StylexRule], cfg: &AssembleConfig) -> Result<String, AssembleError> {
    assemble_impl(rules, cfg, None)
}

pub fn assemble_with_comparator(
    rules: &[StylexRule],
    cfg: &AssembleConfig,
    cmp: Comparator,
) -> Result<String, AssembleError> {
    assemble_impl(rules, cfg, Some(cmp))
}

fn is_const_rule(r: &StylexRule) -> bool {
    r.const_key.is_some() && matches!(&r.const_val, Some(v) if !v.is_null())
}

fn const_decl(r: &StylexRule) -> (String, ConstVal) {
    (
        format!("var(--{})", r.class_name),
        ConstVal::from_json(r.const_val.as_ref().unwrap()),
    )
}

// Insertion-ordered "var(--keyhash)" → value map; duplicate keys keep their
// slot, value last-wins (JS Map.set). Each value is then resolved in place.
fn collect_resolved_consts(
    decls: impl Iterator<Item = (String, ConstVal)>,
) -> Result<Vec<(String, ConstVal)>, AssembleError> {
    let mut consts: Vec<(String, ConstVal)> = Vec::new();
    for (key, val) in decls {
        match consts.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = val,
            None => consts.push((key, val)),
        }
    }
    for i in 0..consts.len() {
        let value = consts[i].1.clone();
        let resolved = resolve_constant(&value, &consts, &mut Vec::new())?;
        consts[i].1 = resolved;
    }
    Ok(consts)
}

// Read from the const-substituted text, as upstream's getLogicalFloatVars is.
fn text_has_logical_float(ltr: &str, rtl: Option<&str>) -> bool {
    fn has(text: &str) -> bool {
        text.contains("--stylex-logical-")
            && (text.contains(LOGICAL_FLOAT_START_VAR) || text.contains(LOGICAL_FLOAT_END_VAR))
    }
    has(ltr) || rtl.is_some_and(has)
}

fn logical_float_block(has_logical_float: bool) -> String {
    if has_logical_float {
        format!(
            ":root, [dir=\"ltr\"] {{\n  {LOGICAL_FLOAT_START_VAR}: left;\n  \
             {LOGICAL_FLOAT_END_VAR}: right;\n}}\n[dir=\"rtl\"] {{\n  \
             {LOGICAL_FLOAT_START_VAR}: right;\n  {LOGICAL_FLOAT_END_VAR}: left;\n}}\n"
        )
    } else {
        String::new()
    }
}

fn layer_parts(cfg: &AssembleConfig) -> (bool, &[String], &[String], &str) {
    match &cfg.use_layers {
        LayersConfig::On {
            before,
            after,
            prefix,
        } => (true, before, after, prefix.as_deref().unwrap_or("")),
        LayersConfig::Off => (false, &[], &[], ""),
    }
}

fn layer_name(prefix: &str, index: usize) -> String {
    if prefix.is_empty() {
        format!("priority{}", index + 1)
    } else {
        format!("{prefix}.priority{}", index + 1)
    }
}

fn layers_header(cfg: &AssembleConfig, group_count: usize) -> String {
    let (_, before, after, prefix) = layer_parts(cfg);
    let names: Vec<String> = before
        .iter()
        .cloned()
        .chain((0..group_count).map(|i| layer_name(prefix, i)))
        .chain(after.iter().cloned())
        .collect();
    format!("\n@layer {};\n", names.join(", "))
}

// One deduped class's output: the ltr line, or the ltr/rtl pair joined by the
// same '\n' the group join would use.
fn rule_chunk(ltr: &str, rtl: Option<&str>, index: usize, cfg: &AssembleConfig) -> String {
    let use_layers_on = matches!(cfg.use_layers, LayersConfig::On { .. });
    let mut ltr = ltr.to_string();
    let mut rtl = rtl.map(str::to_string);
    if !use_layers_on && !cfg.legacy_disable_layers {
        ltr = add_specificity_level(&ltr, index);
        rtl = rtl.map(|r| add_specificity_level(&r, index));
    }
    ltr = double_theme_classes(&ltr);
    rtl = rtl.map(|r| double_theme_classes(&r));
    match rtl {
        Some(rtl) if cfg.enable_ltr_rtl_comments => {
            format!("/* @ltr begin */{ltr}/* @ltr end */\n/* @rtl begin */{rtl}/* @rtl end */")
        }
        Some(rtl) => format!(
            "{}\n{}",
            add_ancestor_selector(&ltr, "html:not([dir='rtl'])"),
            add_ancestor_selector(&rtl, "html[dir='rtl']")
        ),
        None => ltr,
    }
}

// The common shape (no rtl, no theme pair) is pushed as slices; the rest takes
// rule_chunk. `", ."` is a literal every theme-pair match contains.
fn push_chunk(out: &mut String, ltr: &str, rtl: Option<&str>, index: usize, cfg: &AssembleConfig) {
    if rtl.is_some() || ltr.contains(", .") {
        out.push_str(&rule_chunk(ltr, rtl, index, cfg));
        return;
    }
    let use_layers_on = matches!(cfg.use_layers, LayersConfig::On { .. });
    if use_layers_on || cfg.legacy_disable_layers || index == 0 {
        out.push_str(ltr);
    } else {
        push_specificity_level(out, ltr, index);
    }
}

// One non-constant rule as upstream sorts and prints it: constants substituted
// and the priority of a constant at-rule wrapper re-priced, both before the sort.
#[derive(Clone)]
struct Prepped<'a> {
    rule: &'a StylexRule,
    ltr: Option<String>,
    rtl: Option<String>,
    priority: f64,
    width: Option<Arc<WidthSortKey>>,
}

impl<'a> Prepped<'a> {
    fn new(rule: &'a StylexRule, legacy: bool, consts: &PreparedConsts) -> Self {
        let ltr = substitute_consts(&rule.ltr, consts);
        let rtl = rule
            .rtl
            .as_deref()
            .and_then(|text| substitute_consts(text, consts));
        // The legacy class-name sort never reads the width key.
        let width = if legacy {
            None
        } else {
            width_sort_key(ltr.as_deref().unwrap_or(&rule.ltr))
        };
        Prepped {
            rule,
            priority: adjust_const_at_rule_priority(&rule.ltr, rule.priority, consts),
            ltr,
            rtl,
            width,
        }
    }

    fn ltr(&self) -> &str {
        self.ltr.as_deref().unwrap_or(&self.rule.ltr)
    }

    fn rtl(&self) -> Option<&str> {
        self.rtl.as_deref().or(self.rule.rtl.as_deref())
    }
}

fn compare_priorities(a: f64, b: f64) -> Option<Ordering> {
    let diff = a - b;
    if diff == 0.0 {
        None
    } else if diff < 0.0 {
        Some(Ordering::Less)
    } else {
        Some(Ordering::Greater)
    }
}

fn compare_rules(
    a: &Prepped<'_>,
    b: &Prepped<'_>,
    cfg: &AssembleConfig,
    cmp: Comparator,
) -> Ordering {
    if let Some(by_priority) = compare_priorities(a.priority, b.priority) {
        return by_priority;
    }
    if cfg.use_legacy_classnames_sort {
        return cmp(&a.rule.class_name, &b.rule.class_name);
    }
    let (rule_a, rule_b) = (a.ltr(), b.ltr());
    cmp(
        declared_property_name(rule_a),
        declared_property_name(rule_b),
    )
    .then_with(|| compare_width_sort_keys(a.width.as_deref(), b.width.as_deref(), cmp))
    .then_with(|| cmp(decl_slice(rule_a), decl_slice(rule_b)))
    .then_with(|| cmp(rule_a, rule_b))
}

fn assemble_impl(
    rules: &[StylexRule],
    cfg: &AssembleConfig,
    custom_cmp: Option<Comparator>,
) -> Result<String, AssembleError> {
    if rules.is_empty() {
        return Ok(String::new());
    }

    let consts_timer = timings::start(Stage::AssembleConsts);
    let consts =
        collect_resolved_consts(rules.iter().filter(|r| is_const_rule(r)).map(const_decl))?;
    let prepared_consts = prepare_consts(&consts);
    let non_const: Vec<&StylexRule> = rules.iter().filter(|r| !is_const_rule(r)).collect();
    drop(consts_timer);

    let legacy = cfg.use_legacy_classnames_sort;
    let sorted: Vec<Prepped<'_>> = match custom_cmp {
        Some(cmp) => {
            let subst_timer = timings::start(Stage::AssembleSubst);
            let mut items: Vec<Prepped<'_>> = non_const
                .iter()
                .map(|rule| Prepped::new(rule, legacy, &prepared_consts))
                .collect();
            drop(subst_timer);
            let _t = timings::start(Stage::AssembleSort);
            items.sort_by(|a, b| compare_rules(a, b, cfg, cmp));
            items
        }
        None => keyed_order(non_const, legacy, &prepared_consts),
    };

    let logical_float_vars = logical_float_block(
        sorted
            .iter()
            .any(|item| text_has_logical_float(item.ltr(), item.rtl())),
    );

    let _render_timer = timings::start(Stage::AssembleRender);
    // Consecutive runs of floor(priority/1000); input is priority-sorted so runs
    // are the priority bands.
    let mut bands: Vec<(usize, usize)> = Vec::new();
    let mut last_level = -1.0f64;
    for (i, item) in sorted.iter().enumerate() {
        let level = (item.priority / 1000.0).floor();
        match bands.last_mut() {
            Some(band) if level == last_level => band.1 = i + 1,
            _ => {
                last_level = level;
                bands.push((i, i + 1));
            }
        }
    }

    let (use_layers_on, _, _, layer_prefix) = layer_parts(cfg);
    let header = if use_layers_on {
        layers_header(cfg, bands.len())
    } else {
        String::new()
    };

    let text_bytes: usize = sorted
        .iter()
        .map(|item| item.ltr().len() + item.rtl().map_or(0, |t| t.len() + 40) + 1)
        .sum();
    let mut out = String::with_capacity(
        logical_float_vars.len() + header.len() + text_bytes + 32 * bands.len(),
    );
    out.push_str(&logical_float_vars);
    out.push_str(&header);

    // With layers on, a band prints its priority-0 rules bare and the rest
    // inside the band's @layer; each part dedupes on its own.
    let parts: &[BandPart] = if use_layers_on {
        &[BandPart::Unlayered, BandPart::Layered]
    } else {
        &[BandPart::Whole]
    };
    let mut slots: Vec<usize> = Vec::new();
    let mut slot_of: FxHashMap<&str, usize> = FxHashMap::default();
    for (index, &(start, end)) in bands.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut printed_part = false;
        for &part in parts {
            // Last-wins dedupe by className, first-occurrence order (JS Map semantics).
            slots.clear();
            slot_of.clear();
            for (offset, item) in sorted[start..end].iter().enumerate() {
                if BandPart::of(use_layers_on, item.priority) != Some(part) {
                    continue;
                }
                let i = start + offset;
                match slot_of.entry(&item.rule.class_name) {
                    Entry::Vacant(vacant) => {
                        vacant.insert(slots.len());
                        slots.push(i);
                    }
                    Entry::Occupied(occupied) => slots[*occupied.get()] = i,
                }
            }
            if part != BandPart::Whole && slots.is_empty() {
                continue;
            }
            if printed_part {
                out.push('\n');
            }
            printed_part = true;
            if part == BandPart::Layered {
                out.push_str("@layer ");
                out.push_str(&layer_name(layer_prefix, index));
                out.push_str("{\n");
            }
            for (j, &i) in slots.iter().enumerate() {
                if j > 0 {
                    out.push('\n');
                }
                let item = &sorted[i];
                // Empty rtl is falsy upstream and behaves exactly like absent.
                let rtl = item.rtl().filter(|s| !s.is_empty());
                push_chunk(&mut out, item.ltr(), rtl, index, cfg);
            }
            if part == BandPart::Layered {
                out.push_str("\n}");
            }
        }
    }
    Ok(out)
}

// How one priority band is cut for printing. Upstream filters `pri === 0` and
// `pri > 0`, so under layers a rule that is neither is not printed at all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BandPart {
    Whole,
    Unlayered,
    Layered,
}

impl BandPart {
    // The part a rule of this priority prints in; None = not printed.
    fn of(use_layers_on: bool, priority: f64) -> Option<BandPart> {
        if !use_layers_on {
            Some(BandPart::Whole)
        } else if priority > 0.0 {
            Some(BandPart::Layered)
        } else if priority == 0.0 {
            Some(BandPart::Unlayered)
        } else {
            None
        }
    }
}

// rule.slice(rule.lastIndexOf('{') + 1) up to its first ':' (a miss keeps the
// whole declaration; a lastIndexOf miss keeps the whole rule).
fn declared_property_name(rule: &str) -> &str {
    let (start, len) = declared_name_range(rule);
    &rule[start..start + len]
}

fn declared_name_range(rule: &str) -> (usize, usize) {
    let start = rule.rfind('{').map_or(0, |i| i + 1);
    let len = rule[start..].find(':').unwrap_or(rule.len() - start);
    (start, len)
}

// The single px width bound of a rule's one `@media` wrapper, with the wrapper
// chain it sits in; same-property rules order by it before their text.
#[derive(Debug, PartialEq)]
struct WidthSortKey {
    context: Box<str>,
    bound: WidthBound,
}

thread_local! {
    // The key is a pure function of the at-rule prefix, and a stylesheet
    // repeats the same few wrappers on most of its conditional rules.
    static WIDTH_KEY_MEMO: std::cell::RefCell<FxHashMap<Box<str>, Option<Arc<WidthSortKey>>>> =
        std::cell::RefCell::new(FxHashMap::default());
}

const WIDTH_KEY_MEMO_CAP: usize = 1 << 14;

// parity: getWidthSortKey. The at-rule prefix is every leading `@…{` wrapper,
// which is what atRulePreludes walks.
fn width_sort_key(rule: &str) -> Option<Arc<WidthSortKey>> {
    let bytes = rule.as_bytes();
    let mut prefix_len = 0;
    while bytes.get(prefix_len) == Some(&b'@') {
        match rule[prefix_len..].find('{') {
            Some(brace) => prefix_len += brace + 1,
            None => break,
        }
    }
    if prefix_len == 0 {
        return None;
    }
    let prefix = &rule[..prefix_len];
    if !prefix.contains("@media ") {
        return None;
    }
    if let Some(hit) = WIDTH_KEY_MEMO.with(|memo| memo.borrow().get(prefix).cloned()) {
        return hit;
    }
    let key = width_sort_key_for_chain(prefix).map(Arc::new);
    WIDTH_KEY_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.len() >= WIDTH_KEY_MEMO_CAP {
            memo.clear();
        }
        memo.insert(prefix.into(), key.clone());
    });
    key
}

// parity: widthSortKeyForChain over atRulePreludes.
fn width_sort_key_for_chain(prefix: &str) -> Option<WidthSortKey> {
    let preludes: Vec<&str> = prefix
        .split_terminator('{')
        .map(|prelude| prelude.trim_end_matches(is_js_whitespace))
        .collect();
    let mut media = preludes
        .iter()
        .enumerate()
        .filter(|(_, prelude)| prelude.starts_with("@media "));
    let (media_index, prelude) = media.next()?;
    if media.next().is_some() {
        return None;
    }
    let bound = width_sort_bound(prelude)?;
    let context: Vec<&str> = preludes
        .iter()
        .enumerate()
        .map(|(i, prelude)| if i == media_index { "@media" } else { prelude })
        .collect();
    Some(WidthSortKey {
        context: context.join("{").into(),
        bound,
    })
}

// parity: compareWidthSortKeys — keyless rules last, then by wrapper chain,
// min-width ascending before max-width descending.
fn compare_width_sort_keys(
    a: Option<&WidthSortKey>,
    b: Option<&WidthSortKey>,
    cmp: Comparator,
) -> Ordering {
    let (a, b) = match (a, b) {
        (None, None) => return Ordering::Equal,
        (None, Some(_)) => return Ordering::Greater,
        (Some(_), None) => return Ordering::Less,
        (Some(a), Some(b)) => (a, b),
    };
    if a.context != b.context {
        return cmp(&a.context, &b.context);
    }
    let by_value = |x: f64, y: f64| x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    match (a.bound.kind, b.bound.kind) {
        (WidthBoundKind::Min, WidthBoundKind::Min) => by_value(a.bound.value, b.bound.value),
        (WidthBoundKind::Max, WidthBoundKind::Max) => by_value(b.bound.value, a.bound.value),
        (WidthBoundKind::Min, WidthBoundKind::Max) => Ordering::Less,
        (WidthBoundKind::Max, WidthBoundKind::Min) => Ordering::Greater,
    }
}

// parity: adjustConstAtRulePriority. A rule wrapped in a constant placeholder
// (`var(--hash){…}`) was priced as an unknown key; once the constant is known
// to be an at-rule, that share is swapped for the at-rule's own.
fn adjust_const_at_rule_priority(ltr: &str, priority: f64, consts: &PreparedConsts) -> f64 {
    if consts.at_rule_shares.is_empty() {
        return priority;
    }
    let mut adjusted = priority;
    let mut from = 0;
    while let Some((start, end)) = find_var_ref(ltr, from) {
        from = end;
        if ltr.as_bytes().get(end) != Some(&b'{') {
            continue;
        }
        let placeholder = &ltr[start..end];
        if let Some(&(placeholder_share, at_rule_share)) = consts.at_rule_shares.get(placeholder)
            && adjusted >= placeholder_share
        {
            adjusted += at_rule_share - placeholder_share;
        }
    }
    adjusted
}

// The sort text of a rule, the class name (legacy) or the const-substituted
// rule text, compared in UTF-16 code-unit order as JS compares strings. The
// declaration and property name are subranges of the same buffer, so every
// string tie-break uses exactly one order. ASCII text orders the same by
// byte, so it is kept as its bytes; only a non-ASCII rule carries code units.
enum RuleText {
    Ascii(Box<str>),
    Utf16(Vec<u16>),
}

/// A view of one `RuleText` range, comparable across the two encodings.
enum Units<'a> {
    Ascii(&'a [u8]),
    Utf16(&'a [u16]),
}

impl Units<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Units::Ascii(a), Units::Ascii(b)) => a.cmp(b),
            (Units::Utf16(a), Units::Utf16(b)) => a.cmp(b),
            (Units::Ascii(a), Units::Utf16(b)) => {
                a.iter().map(|&unit| u16::from(unit)).cmp(b.iter().copied())
            }
            (Units::Utf16(a), Units::Ascii(b)) => {
                a.iter().copied().cmp(b.iter().map(|&unit| u16::from(unit)))
            }
        }
    }
}

struct RuleKey {
    text: RuleText,
    /// Offsets into `text`: bytes for ASCII, code units otherwise.
    declaration_start: usize,
    name: std::ops::Range<usize>,
}

impl RuleKey {
    fn for_text(class_name: &str, ltr: &str, legacy: bool) -> Self {
        let text = if legacy { class_name } else { ltr };
        let (name, declaration_start) = if legacy {
            (0..0, text.len())
        } else {
            let (name_start, name_len) = declared_name_range(ltr);
            (
                name_start..name_start + name_len,
                ltr.len() - decl_slice(ltr).len(),
            )
        };
        if text.is_ascii() {
            return Self {
                text: RuleText::Ascii(Box::from(text)),
                declaration_start,
                name,
            };
        }
        let units = |s: &str| s.encode_utf16().count();
        let name_start_units = units(&text[..name.start]);
        Self {
            text: RuleText::Utf16(text.encode_utf16().collect()),
            declaration_start: units(&text[..declaration_start]),
            name: name_start_units..name_start_units + units(&text[name.clone()]),
        }
    }

    fn units(&self, range: std::ops::Range<usize>) -> Units<'_> {
        match &self.text {
            RuleText::Ascii(text) => Units::Ascii(&text.as_bytes()[range]),
            RuleText::Utf16(text) => Units::Utf16(&text[range]),
        }
    }

    fn len(&self) -> usize {
        match &self.text {
            RuleText::Ascii(text) => text.len(),
            RuleText::Utf16(text) => text.len(),
        }
    }

    fn cmp(
        &self,
        other: &Self,
        width: Option<&WidthSortKey>,
        other_width: Option<&WidthSortKey>,
    ) -> Ordering {
        self.units(self.name.clone())
            .cmp(&other.units(other.name.clone()))
            .then_with(|| compare_width_sort_keys(width, other_width, default_locale_cmp))
            .then_with(|| {
                self.units(self.declaration_start..self.len())
                    .cmp(&other.units(other.declaration_start..other.len()))
            })
            .then_with(|| self.units(0..self.len()).cmp(&other.units(0..other.len())))
    }
}

fn rule_identity(r: &StylexRule) -> (&str, &str, Option<&str>, u64) {
    (
        &r.class_name,
        &r.ltr,
        r.rtl.as_deref(),
        r.priority.to_bits(),
    )
}

// Keys derived once per rule; the stable index sort matches the comparator path.
fn keyed_order<'a>(
    non_const: Vec<&'a StylexRule>,
    legacy: bool,
    consts: &PreparedConsts,
) -> Vec<Prepped<'a>> {
    let dedupe_timer = timings::start(Stage::AssembleDedupe);
    let unique = dedupe_keep_first(&non_const);
    drop(dedupe_timer);
    let subst_timer = timings::start(Stage::AssembleSubst);
    let items: Vec<Prepped<'a>> = unique
        .iter()
        .map(|rule| Prepped::new(rule, legacy, consts))
        .collect();
    drop(subst_timer);
    let keys_timer = timings::start(Stage::AssembleKeys);
    let keys: Vec<RuleKey> = items
        .iter()
        .map(|item| RuleKey::for_text(&item.rule.class_name, item.ltr(), legacy))
        .collect();
    drop(keys_timer);

    // Dropping duplicates is order-neutral only under a consistent total order
    // (finite priorities); otherwise sort the full input as before, mapping
    // each rule to its already-prepared representative in `unique`.
    let fallback =
        unique.len() != non_const.len() && items.iter().any(|item| !item.priority.is_finite());
    let _sort_timer = timings::start(Stage::AssembleSort);
    let cmp_rep = |ia: u32, ib: u32| {
        let (a, b) = (&items[ia as usize], &items[ib as usize]);
        compare_priorities(a.priority, b.priority).unwrap_or_else(|| {
            keys[ia as usize].cmp(&keys[ib as usize], a.width.as_deref(), b.width.as_deref())
        })
    };
    if fallback {
        let mut rep_of: FxHashMap<(&str, &str, Option<&str>, u64), u32> =
            FxHashMap::with_capacity_and_hasher(unique.len(), Default::default());
        for (i, r) in unique.iter().enumerate() {
            rep_of.entry(rule_identity(r)).or_insert(i as u32);
        }
        let mut order: Vec<u32> = non_const
            .iter()
            .map(|r| rep_of[&rule_identity(r)])
            .collect();
        order.sort_by(|&ia, &ib| cmp_rep(ia, ib));
        return order
            .into_iter()
            .map(|i| items[i as usize].clone())
            .collect();
    }
    let mut order: Vec<u32> = (0..items.len() as u32).collect();
    order.sort_by(|&ia, &ib| cmp_rep(ia, ib));
    let mut items: Vec<Option<Prepped<'a>>> = items.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| items[i as usize].take().expect("each index sorts once"))
        .collect()
}

// Keep-first is output-neutral (copies sort Equal, adjacent); a class with two
// distinct texts keeps every copy, since a copy between them decides last-wins.
fn dedupe_keep_first<'a>(rules: &[&'a StylexRule]) -> Vec<&'a StylexRule> {
    let mut seen: FxHashSet<(&str, &str, Option<&str>, u64)> = FxHashSet::default();
    let first: Vec<bool> = rules
        .iter()
        .map(|r| seen.insert(rule_identity(r)))
        .collect();
    if seen.len() == rules.len() {
        return rules.to_vec();
    }
    let mut texts: FxHashMap<&str, u32> = FxHashMap::default();
    for (r, _) in rules.iter().zip(&first).filter(|(_, fresh)| **fresh) {
        *texts.entry(&r.class_name).or_default() += 1;
    }
    let single_text_classes = texts.len() == seen.len();
    rules
        .iter()
        .zip(first)
        .filter(|(r, fresh)| *fresh || (!single_text_classes && texts[&*r.class_name] > 1))
        .map(|(r, _)| *r)
        .collect()
}

// rule.slice(rule.lastIndexOf('{')): lastIndexOf misses → -1 → JS slice(-1) is
// the final character.
fn decl_slice(rule: &str) -> &str {
    match rule.rfind('{') {
        Some(i) => &rule[i..],
        None => rule
            .char_indices()
            .last()
            .map(|(i, _)| &rule[i..])
            .unwrap_or(""),
    }
}

fn resolve_constant(
    value: &ConstVal,
    consts: &[(String, ConstVal)],
    visited: &mut Vec<String>,
) -> Result<ConstVal, AssembleError> {
    let ConstVal::Str(s) = value else {
        return Ok(value.clone());
    };
    let mut result = s.clone();
    let mut scan_from = 0usize;
    while let Some((start, end)) = find_var_ref(&result, scan_from) {
        let ref_name = result[start + 4..end - 1].to_string();
        if visited.contains(&ref_name) {
            return Err(AssembleError::CircularConst(ref_name));
        }
        let ref_key = format!("var({ref_name})");
        let Some((_, ref_val)) = consts.iter().find(|(k, _)| *k == ref_key) else {
            scan_from = end;
            continue;
        };
        visited.push(ref_name.clone());
        let replacement = resolve_constant(&ref_val.clone(), consts, visited)?;
        // The replacement is inserted verbatim (a function replacer upstream):
        // `$&` and friends in a constant's value are plain text.
        let needle = result[start..end].to_string();
        result = result.replacen(&needle, &replacement.to_js_string(), 1);
        visited.retain(|v| *v != ref_name);
        scan_from = 0;
    }
    Ok(ConstVal::Str(result))
}

// Scanner for /var\((--[A-Za-z0-9_-]+)\)/ from a byte offset; returns the byte
// span of the whole match.
fn find_var_ref(s: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut pos = from;
    loop {
        let off = s.get(pos..)?.find("var(--")?;
        let start = pos + off;
        let mut j = start + 6;
        while j < bytes.len() && is_var_ident_byte(bytes[j]) {
            j += 1;
        }
        if j > start + 6 && j < bytes.len() && bytes[j] == b')' {
            return Some((start, j + 1));
        }
        pos = start + 1;
    }
}

fn is_var_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

// The per-const strings substitution needs, derived once per assemble instead
// of once per rule × const.
struct PreparedConst {
    var_ref: String,
    replacement: String,
    key_rewrite: Option<(String, String)>,
}

struct PreparedConsts {
    list: Vec<PreparedConst>,
    // For string constants that are at-rules: placeholder -> (placeholder share,
    // at-rule share) for O(1) priority re-pricing.
    at_rule_shares: FxHashMap<Box<str>, (f64, f64)>,
    /// Each constant's `--name` (its reference without `var(` and `)`); `None` when one holds
    /// a `:` or `)`, which [`PreparedConsts::may_name_one`] reads as a name's end.
    names: Option<FxHashSet<String>>,
    /// The names' lengths: a run of another length is no name.
    lengths: FxHashSet<usize>,
}

fn const_names(list: &[PreparedConst]) -> Option<FxHashSet<String>> {
    list.iter()
        .map(|c| {
            let name = c.var_ref.strip_prefix("var(")?.strip_suffix(')')?;
            (name.starts_with("--") && !name.contains([':', ')'])).then(|| name.to_owned())
        })
        .collect()
}

impl PreparedConsts {
    /// Whether `text` may hold a constant's reference (`var(--name)`) or its key-rewrite
    /// needle (`--name:`), so [`substitute_consts`] may change it. Both start with a name and
    /// end in `)` or `:`, which no name holds, so the name at a `--` runs to the next of those:
    /// a text whose every such run is no name holds neither. `true` when unsure.
    fn may_name_one(&self, text: &str) -> bool {
        let Some(names) = &self.names else {
            return true;
        };
        let bytes = text.as_bytes();
        // The end the last run reached: a run starting before it ends there too, so a long
        // stretch of dashes is searched once, and only a run of a name's length is hashed.
        let mut end = 0;
        for at in memchr::memchr_iter(b'-', bytes) {
            if bytes.get(at + 1) != Some(&b'-') {
                continue;
            }
            if end < at + 2 {
                match memchr::memchr2(b':', b')', &bytes[at + 2..]) {
                    Some(offset) => end = at + 2 + offset,
                    // No later `--` reaches an end either.
                    None => return false,
                }
            }
            if self.lengths.contains(&(end - at)) && names.contains(&text[at..end]) {
                return true;
            }
        }
        false
    }
}

fn prepare_consts(consts: &[(String, ConstVal)]) -> PreparedConsts {
    let mut list = Vec::with_capacity(consts.len());
    let mut at_rule_shares: FxHashMap<Box<str>, (f64, f64)> = FxHashMap::default();
    for (var_ref, const_val) in consts {
        let replacement = const_val.to_js_string();
        // A const resolving to var(...) also rewrites `--constName:` declaration
        // keys so the target variable stays overridable. Trims are ES TrimString.
        let key_rewrite =
            (replacement.starts_with("var(") && replacement.ends_with(')')).then(|| {
                let inside = crate::jsrt::js_trim(&replacement[4..replacement.len() - 1]);
                let target_name = match inside.find(',') {
                    Some(ci) => crate::jsrt::js_trim(&inside[..ci]),
                    None => inside,
                };
                let const_name = &var_ref[4..var_ref.len() - 1];
                (format!("{const_name}:"), format!("{target_name}:"))
            });
        if let ConstVal::Str(value) = const_val
            && value.starts_with('@')
        {
            at_rule_shares.insert(
                var_ref.as_str().into(),
                (get_priority(var_ref), get_priority(value)),
            );
        }
        list.push(PreparedConst {
            var_ref: var_ref.clone(),
            replacement,
            key_rewrite,
        });
    }
    let names = const_names(&list);
    let lengths = names.iter().flatten().map(String::len).collect();
    PreparedConsts {
        list,
        at_rule_shares,
        names,
        lengths,
    }
}

// The contains gates only skip replacements that would be identity copies; a
// hit re-probes for var(-- because replacements can add/remove refs.
/// `None` when no const reference matched: callers keep sharing the rule's
/// Arc'd text instead of materializing an identical String.
fn substitute_consts(text: &str, consts: &PreparedConsts) -> Option<String> {
    if consts.list.is_empty() || !consts.may_name_one(text) {
        return None;
    }
    substitute_each(text, &consts.list)
}

/// [`substitute_consts`] trying every constant in turn, whatever `text` names.
fn substitute_each(text: &str, consts: &[PreparedConst]) -> Option<String> {
    let mut out: Option<String> = None;
    let mut has_ref = text.contains("var(--");
    for c in consts {
        let cur = out.as_deref().unwrap_or(text);
        if has_ref && cur.contains(c.var_ref.as_str()) {
            // Verbatim, like the function replacer upstream passes; only the
            // key rewrite below still reads `$` patterns in its replacement.
            let next = cur.replace(c.var_ref.as_str(), &c.replacement);
            has_ref = next.contains("var(--");
            out = Some(next);
        }
        let cur = out.as_deref().unwrap_or(text);
        if let Some((needle, target)) = &c.key_rewrite
            && cur.contains(needle.as_str())
        {
            let next = js_replace_all(cur, needle, target);
            has_ref = next.contains("var(--");
            out = Some(next);
        }
    }
    out
}

// JS GetSubstitution for string-pattern replace/replaceAll: only $$, $&, $`, $'
// are active (no capture groups exist).
fn js_substitution(out: &mut Vec<u8>, full: &str, pos: usize, matched: &str, replacement: &str) {
    let rep = replacement.as_bytes();
    let mut i = 0;
    while i < rep.len() {
        if rep[i] == b'$' && i + 1 < rep.len() {
            match rep[i + 1] {
                b'$' => {
                    out.push(b'$');
                    i += 2;
                    continue;
                }
                b'&' => {
                    out.extend_from_slice(matched.as_bytes());
                    i += 2;
                    continue;
                }
                b'`' => {
                    out.extend_from_slice(&full.as_bytes()[..pos]);
                    i += 2;
                    continue;
                }
                b'\'' => {
                    out.extend_from_slice(&full.as_bytes()[pos + matched.len()..]);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(rep[i]);
        i += 1;
    }
}

fn js_replace_all(s: &str, needle: &str, replacement: &str) -> String {
    debug_assert!(!needle.is_empty());
    let mut out = Vec::with_capacity(s.len());
    let mut pos = 0;
    while let Some(off) = s[pos..].find(needle) {
        let at = pos + off;
        out.extend_from_slice(&s.as_bytes()[pos..at]);
        js_substitution(&mut out, s, at, needle, replacement);
        pos = at + needle.len();
    }
    out.extend_from_slice(&s.as_bytes()[pos..]);
    String::from_utf8(out).expect("byte-splices preserve UTF-8")
}

// :not(#\#) polyfill; inserted before the first '::' when present, else before
// the last '{'; @keyframes and @position-try are exempt (@property etc. are not).
fn add_specificity_level(selector: &str, index: usize) -> String {
    let mut out = String::with_capacity(selector.len() + 9 * index);
    push_specificity_level(&mut out, selector, index);
    out
}

// Rules that take neither the specificity bump nor a direction ancestor.
fn is_selector_exempt(rule: &str) -> bool {
    rule.starts_with("@keyframes") || rule.starts_with("@position-try")
}

fn push_specificity_level(out: &mut String, selector: &str, index: usize) {
    if is_selector_exempt(selector) {
        out.push_str(selector);
        return;
    }
    push_split(out, selector, specificity_split(selector), index);
}

fn specificity_split(selector: &str) -> usize {
    match selector.find("::") {
        Some(i) => i,
        None => match selector.rfind('{') {
            Some(i) => i,
            // lastIndexOf miss → -1 → JS slice(0,-1) / slice(-1) split before the
            // final character.
            None => selector.char_indices().last().map(|(i, _)| i).unwrap_or(0),
        },
    }
}

fn push_split(out: &mut String, selector: &str, split_at: usize, index: usize) {
    out.push_str(&selector[..split_at]);
    for _ in 0..index {
        out.push_str(":not(#\\#)");
    }
    out.push_str(&selector[split_at..]);
}

// Split point of a rule that renders as plain slices (no rtl, no theme pair,
// not exempt from the bump); None routes the rule through push_chunk.
fn plain_split(ltr: &str, rtl: Option<&str>) -> Option<usize> {
    if rtl.is_some_and(|t| !t.is_empty()) || ltr.contains(", .") || is_selector_exempt(ltr) {
        return None;
    }
    Some(specificity_split(ltr))
}

fn add_ancestor_selector(selector: &str, ancestor_selector: &str) -> String {
    if is_selector_exempt(selector) {
        return selector.to_string();
    }
    if !selector.starts_with('@') {
        return format!("{ancestor_selector} {selector}");
    }
    let last_at_rule = selector.rfind('@').unwrap_or(0);
    match selector[last_at_rule..].find('{') {
        Some(off) => {
            let bracket = last_at_rule + off;
            format!(
                "{}{} {}",
                &selector[..bracket + 1],
                ancestor_selector,
                &selector[bracket + 1..]
            )
        }
        // indexOf miss → -1 → slice(0,0) prefix and the whole string as rest.
        None => format!("{ancestor_selector} {selector}"),
    }
}

// /\.([a-zA-Z0-9]+), \.([a-zA-Z0-9]+):root/g → '.$1.$1, .$1.$1:root' — the
// second class is intentionally overwritten by the first, as upstream does.
fn double_theme_classes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.'
            && let Some((end, class_end)) = match_theme_pair(bytes, i)
        {
            let class = &s[i + 1..class_end];
            out.extend_from_slice(format!(".{class}.{class}, .{class}.{class}:root").as_bytes());
            i = end;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).expect("ASCII-anchored splices preserve UTF-8")
}

fn match_theme_pair(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut j = start + 1;
    while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
        j += 1;
    }
    if j == start + 1 {
        return None;
    }
    let class_end = j;
    if !bytes[j..].starts_with(b", .") {
        return None;
    }
    j += 3;
    let second_start = j;
    while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
        j += 1;
    }
    if j == second_start || !bytes[j..].starts_with(b":root") {
        return None;
    }
    Some((j + 5, class_end))
}

// Re-exported so callers can use the default order with a custom comparator.
pub use crate::jsrt::default_locale_cmp;

fn class_hash64(s: &str) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// Hash values are precomputed 64-bit class hashes; pass them through verbatim.
#[derive(Default)]
struct IdentityHasher(u64);

impl std::hash::Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = x;
    }
}

struct PreparedRule {
    class_name: Arc<str>,
    class_hash: u64,
    // The sort priority: the rule's own, re-priced for a constant at-rule wrapper.
    priority: f64,
    // key and width are read from the const-substituted ltr.
    key: RuleKey,
    width: Option<Arc<WidthSortKey>>,
    // ltr/rtl carry the const substitutions; unchanged text shares the rule's Arc.
    ltr: Arc<str>,
    rtl: Option<Arc<str>>,
    plain_split: Option<usize>,
}

impl PreparedRule {
    fn cmp_key(&self, other: &PreparedRule) -> Ordering {
        self.key
            .cmp(&other.key, self.width.as_deref(), other.width.as_deref())
    }
}

struct FilePrep {
    rules: PreparedRules,
    const_decls: Vec<(String, ConstVal)>,
    // Non-finite priorities retain the one-shot sort behavior rather than
    // taking the incremental path.
    safe: bool,
    logical_float: bool,
}

struct SharedPreparedRule {
    source: StylexRule,
    prepared: PreparedRule,
}

enum PreparedRules {
    Inline(Vec<PreparedRule>),
    Shared(Vec<Arc<SharedPreparedRule>>),
}

impl PreparedRules {
    fn len(&self) -> usize {
        match self {
            Self::Inline(rules) => rules.len(),
            Self::Shared(rules) => rules.len(),
        }
    }
}

impl std::ops::Index<usize> for PreparedRules {
    type Output = PreparedRule;

    fn index(&self, i: usize) -> &Self::Output {
        match self {
            Self::Inline(rules) => &rules[i],
            Self::Shared(rules) => &rules[i].prepared,
        }
    }
}

type PreparedPool = HashMap<u64, Vec<Weak<SharedPreparedRule>>, BuildHasherDefault<IdentityHasher>>;

fn prefer_shared_preparation(files: &BTreeMap<String, Vec<StylexRule>>) -> bool {
    let mut seen = FxHashSet::default();
    let mut total = 0;
    let hasher = crate::fxhash::FxBuildHasher::default();
    for rule in files.values().flatten().filter(|r| !is_const_rule(r)) {
        total += 1;
        seen.insert(hasher.hash_one((
            &rule.class_name,
            &rule.ltr,
            &rule.rtl,
            rule.priority.to_bits(),
        )));
    }
    total >= 256 && seen.len() * 2 <= total
}

fn prepare_rule(r: &StylexRule, legacy: bool, consts: &PreparedConsts) -> PreparedRule {
    let ltr = substitute_consts(&r.ltr, consts)
        .map(Arc::from)
        .unwrap_or_else(|| r.ltr.clone());
    let rtl = r.rtl.as_ref().map(|t| {
        substitute_consts(t, consts)
            .map(Arc::from)
            .unwrap_or_else(|| t.clone())
    });
    PreparedRule {
        class_name: r.class_name.clone(),
        class_hash: class_hash64(&r.class_name),
        priority: adjust_const_at_rule_priority(&r.ltr, r.priority, consts),
        key: RuleKey::for_text(&r.class_name, &ltr, legacy),
        width: if legacy { None } else { width_sort_key(&ltr) },
        plain_split: plain_split(&ltr, rtl.as_deref()),
        ltr,
        rtl,
    }
}

fn prepare_file(
    rules: &[StylexRule],
    legacy: bool,
    consts: &PreparedConsts,
    pool: &mut Option<PreparedPool>,
) -> FilePrep {
    let mut prep = FilePrep {
        rules: if pool.is_some() {
            PreparedRules::Shared(Vec::with_capacity(rules.len()))
        } else {
            PreparedRules::Inline(Vec::with_capacity(rules.len()))
        },
        const_decls: Vec::new(),
        safe: true,
        logical_float: false,
    };
    for r in rules {
        if is_const_rule(r) {
            prep.const_decls.push(const_decl(r));
            continue;
        }
        match &mut prep.rules {
            PreparedRules::Inline(rules) => rules.push(prepare_rule(r, legacy, consts)),
            PreparedRules::Shared(rules) => {
                let bucket = pool
                    .as_mut()
                    .expect("shared preparation pool")
                    .entry(class_hash64(&r.class_name))
                    .or_default();
                let shared = bucket
                    .iter()
                    .filter_map(Weak::upgrade)
                    .find(|p| p.source == *r)
                    .unwrap_or_else(|| {
                        let shared = Arc::new(SharedPreparedRule {
                            source: r.clone(),
                            prepared: prepare_rule(r, legacy, consts),
                        });
                        bucket.push(Arc::downgrade(&shared));
                        shared
                    });
                rules.push(shared);
            }
        }
        let prepared = &prep.rules[prep.rules.len() - 1];
        prep.safe &= prepared.priority.is_finite();
        prep.logical_float |= text_has_logical_float(&prepared.ltr, prepared.rtl.as_deref());
    }
    prep
}

// Strict total order = comparator order + the (file, seq) input position; with
// safe files this reproduces the one-shot stable sort exactly.
fn entry_cmp(files: &[FilePrep], a: (u32, u32), b: (u32, u32)) -> Ordering {
    let pa = &files[a.0 as usize].rules[a.1 as usize];
    let pb = &files[b.0 as usize].rules[b.1 as usize];
    compare_priorities(pa.priority, pb.priority)
        .unwrap_or_else(|| pa.cmp_key(pb))
        .then_with(|| a.cmp(&b))
}

type RuleOwners = FxHashMap<Arc<str>, Vec<(u32, u32)>>;

struct IncrState {
    cfg: AssembleConfig,
    dirty: BTreeSet<String>,
    structural: bool,
    consts: Vec<(String, ConstVal)>,
    prepared_consts: PreparedConsts,
    paths: Vec<String>,
    files: Vec<FilePrep>,
    pool: Option<PreparedPool>,
    sorted: Vec<(u32, u32)>,
    owners: Option<RuleOwners>,
    /// The last render's length: the next one, a few rules apart, sizes
    /// its buffer from it.
    last_len: Cell<usize>,
}

const MAX_INCR_STATES: usize = 4;

// Incremental assembly for the HMR path (design-core.md §7): file-keyed rule
// sets, canonical emission order = BTreeMap file order, memoized full assemble.
#[derive(Default)]
pub struct RuleRegistry {
    files: BTreeMap<String, Vec<StylexRule>>,
    generation: u64,
    cache: Option<(u64, AssembleConfig, Result<Arc<str>, AssembleError>)>,
    incr: Vec<IncrState>,
}

impl RuleRegistry {
    pub fn new() -> Self {
        RuleRegistry::default()
    }

    pub fn set_file_rules(&mut self, file: &str, rules: Vec<StylexRule>) {
        if self.files.get(file).is_some_and(|old| *old == rules) {
            return;
        }
        let existed = self.files.insert(file.to_string(), rules).is_some();
        for state in &mut self.incr {
            if existed {
                state.dirty.insert(file.to_string());
            } else {
                state.structural = true;
            }
        }
        self.generation += 1;
    }

    pub fn remove_file(&mut self, file: &str) -> bool {
        let removed = self.files.remove(file).is_some();
        if removed {
            for state in &mut self.incr {
                state.structural = true;
            }
            self.generation += 1;
        }
        removed
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Every file's rules, in path order.
    pub fn files(&self) -> impl Iterator<Item = (&str, &[StylexRule])> {
        self.files
            .iter()
            .map(|(file, rules)| (file.as_str(), rules.as_slice()))
    }

    // The one-shot-equivalent rule list: files in path order, rules in file order.
    pub fn all_rules(&self) -> Vec<StylexRule> {
        self.files.values().flatten().cloned().collect()
    }

    /// The sheet, shared with the cache that answers the next call for the
    /// same generation and config.
    pub fn emit(&mut self, cfg: &AssembleConfig) -> Result<Arc<str>, AssembleError> {
        if let Some((generation, cached_cfg, result)) = &self.cache
            && *generation == self.generation
            && cached_cfg == cfg
        {
            return result.clone();
        }
        let prepared = self.try_incremental(cfg).or_else(|| {
            self.rebuild_incr_state(cfg);
            self.try_incremental(cfg)
        });
        let result = match prepared {
            Some(css) => {
                // Debug cross-check: the incremental path must match one-shot output.
                #[cfg(debug_assertions)]
                {
                    let full = assemble(&self.all_rules(), cfg);
                    debug_assert_eq!(
                        full.as_deref(),
                        Ok(css.as_str()),
                        "incremental emit diverged from one-shot assemble"
                    );
                }
                Ok(css)
            }
            None => assemble(&self.all_rules(), cfg),
        };
        let result = result.map(Arc::from);
        self.cache = Some((self.generation, cfg.clone(), result.clone()));
        result
    }

    // The fast path: re-prepare only the swapped files and splice them into the
    // cached sort order. None = fall back to the one-shot path.
    fn try_incremental(&mut self, cfg: &AssembleConfig) -> Option<String> {
        let Self { files, incr, .. } = self;
        let state = incr.iter_mut().find(|s| s.cfg == *cfg)?;
        if state.structural {
            return None;
        }

        // The resolved constants are a function of every file's declarations
        // in rank order: when no dirty file's changed, they stand as they are.
        let mut decls_changed = false;
        for (rank, path) in state.paths.iter().enumerate() {
            if !state.dirty.contains(path) {
                continue;
            }
            let rules = files.get(path)?;
            let mut fresh = rules.iter().filter(|r| is_const_rule(r)).map(const_decl);
            let stored = &state.files[rank].const_decls;
            if fresh.by_ref().take(stored.len()).ne(stored.iter().cloned())
                || fresh.next().is_some()
            {
                decls_changed = true;
                break;
            }
        }
        if decls_changed {
            let mut raw_consts: Vec<(String, ConstVal)> = Vec::new();
            for (rank, path) in state.paths.iter().enumerate() {
                if state.dirty.contains(path) {
                    let rules = files.get(path)?;
                    raw_consts.extend(rules.iter().filter(|r| is_const_rule(r)).map(const_decl));
                } else {
                    raw_consts.extend(state.files[rank].const_decls.iter().cloned());
                }
            }
            let resolved = collect_resolved_consts(raw_consts.into_iter()).ok()?;
            if resolved != state.consts {
                return None;
            }
        }

        let dirty = std::mem::take(&mut state.dirty);
        let mut changed = vec![false; state.files.len()];
        let mut prepared = Vec::with_capacity(dirty.len());
        let mut classes = FxHashSet::default();
        for path in &dirty {
            let rank = state.paths.binary_search(path).ok()? as u32;
            let prep = prepare_file(
                files.get(path)?,
                state.cfg.use_legacy_classnames_sort,
                &state.prepared_consts,
                &mut state.pool,
            );
            if !prep.safe {
                return None;
            }
            changed[rank as usize] = true;
            if state.owners.is_some() {
                for file in [&state.files[rank as usize], &prep] {
                    for seq in 0..file.rules.len() {
                        classes.insert(file.rules[seq].class_name.clone());
                    }
                }
            }
            prepared.push((rank, prep));
        }
        if !prepared.is_empty() {
            state.sorted.retain(|&(rank, seq)| {
                if state.owners.is_some() {
                    !classes.contains(&state.files[rank as usize].rules[seq as usize].class_name)
                } else {
                    !changed[rank as usize]
                }
            });
            if let Some(owners) = &mut state.owners {
                for class in &classes {
                    if let Some(entries) = owners.get_mut(class) {
                        entries.retain(|&(rank, _)| !changed[rank as usize]);
                    }
                }
            }
            for (rank, prep) in prepared {
                state.files[rank as usize] = prep;
            }
            let mut fresh = Vec::new();
            for (rank, &is_changed) in changed.iter().enumerate() {
                if !is_changed {
                    continue;
                }
                for seq in 0..state.files[rank].rules.len() {
                    let entry = (rank as u32, seq as u32);
                    if let Some(owners) = &mut state.owners {
                        insert_owner(owners, &state.files, entry)?;
                    } else {
                        fresh.push(entry);
                    }
                }
            }
            if let Some(owners) = &mut state.owners {
                for class in classes {
                    let entries = owners.get_mut(&class)?;
                    if entries.is_empty() {
                        owners.remove(&class);
                    } else {
                        entries.sort_unstable();
                        fresh.push(entries[0]);
                    }
                }
            }
            fresh.sort_unstable_by(|&a, &b| entry_cmp(&state.files, a, b));
            state.sorted = merge_sorted(&state.files, &state.sorted, fresh);
        }
        if let Some(pool) = &mut state.pool {
            let mut unique = 0;
            pool.retain(|_, bucket| {
                bucket.retain(|rule| rule.strong_count() != 0);
                unique += bucket.len();
                !bucket.is_empty()
            });
            let occurrences: usize = state.files.iter().map(|file| file.rules.len()).sum();
            if unique * 2 > occurrences {
                return None;
            }
        }

        if files.values().all(|rules| rules.is_empty()) {
            return Some(String::new());
        }
        Some(render(state))
    }

    // Full rebuild of the per-config state; drops it instead when the rule set
    // is outside the safe preconditions (or consts fail to resolve).
    fn rebuild_incr_state(&mut self, cfg: &AssembleConfig) {
        self.incr.retain(|s| s.cfg != *cfg);
        let raw = self
            .files
            .values()
            .flat_map(|rules| rules.iter().filter(|r| is_const_rule(r)).map(const_decl));
        let Ok(consts) = collect_resolved_consts(raw) else {
            return;
        };
        let prepared_consts = prepare_consts(&consts);
        let mut paths = Vec::with_capacity(self.files.len());
        let mut fps = Vec::with_capacity(self.files.len());
        let mut pool = prefer_shared_preparation(&self.files).then(PreparedPool::default);
        for (path, rules) in &self.files {
            let prep = prepare_file(
                rules,
                cfg.use_legacy_classnames_sort,
                &prepared_consts,
                &mut pool,
            );
            if !prep.safe {
                return;
            }
            paths.push(path.clone());
            fps.push(prep);
        }
        let mut sorted: Vec<(u32, u32)> = fps
            .iter()
            .enumerate()
            .flat_map(|(rank, f)| (0..f.rules.len()).map(move |seq| (rank as u32, seq as u32)))
            .collect();
        let owners = pool.as_ref().and_then(|_| {
            let mut owners = FxHashMap::default();
            for &entry in &sorted {
                insert_owner(&mut owners, &fps, entry)?;
            }
            Some(owners)
        });
        if let Some(owners) = &owners {
            sorted = owners.values().map(|entries| entries[0]).collect();
        }
        sorted.sort_unstable_by(|&a, &b| entry_cmp(&fps, a, b));
        if self.incr.len() >= MAX_INCR_STATES {
            self.incr.remove(0);
        }
        self.incr.push(IncrState {
            cfg: cfg.clone(),
            dirty: BTreeSet::new(),
            structural: false,
            consts,
            prepared_consts,
            paths,
            files: fps,
            pool,
            sorted,
            owners,
            last_len: Cell::new(0),
        });
    }
}

fn insert_owner(owners: &mut RuleOwners, files: &[FilePrep], entry: (u32, u32)) -> Option<()> {
    let rule = &files[entry.0 as usize].rules[entry.1 as usize];
    let entries = owners.entry(rule.class_name.clone()).or_default();
    if let Some(&(rank, seq)) = entries.first() {
        let previous = &files[rank as usize].rules[seq as usize];
        // Conflicting class definitions retain upstream's first-slot/last-value semantics.
        if previous.priority != rule.priority
            || previous.cmp_key(rule) != Ordering::Equal
            || previous.ltr != rule.ltr
            || previous.rtl != rule.rtl
        {
            return None;
        }
    }
    entries.push(entry);
    Some(())
}

fn merge_sorted(
    files: &[FilePrep],
    kept: &[(u32, u32)],
    fresh: Vec<(u32, u32)>,
) -> Vec<(u32, u32)> {
    let mut merged = Vec::with_capacity(kept.len() + fresh.len());
    let mut prev = 0usize;
    for &candidate in &fresh {
        let at = prev
            + kept[prev..].partition_point(|&e| entry_cmp(files, e, candidate) == Ordering::Less);
        merged.extend_from_slice(&kept[prev..at]);
        merged.push(candidate);
        prev = at;
    }
    merged.extend_from_slice(&kept[prev..]);
    merged
}

// First slot inline: an empty Vec never allocates, so only a real 64-bit hash
// collision costs a heap allocation.
type SlotMap = HashMap<u64, (u32, Vec<u32>), BuildHasherDefault<IdentityHasher>>;

fn render(state: &IncrState) -> String {
    let IncrState {
        cfg,
        files,
        sorted,
        last_len,
        ..
    } = state;
    let (use_layers_on, _, _, layer_prefix) = layer_parts(cfg);

    // One band's rules: with layers on, `bare` is its priority-0 part and
    // `layered` the rest; with layers off the whole band is `bare`.
    #[derive(Default)]
    struct GroupMeta {
        bare: Vec<(u32, u32)>,
        layered: Vec<(u32, u32)>,
    }
    let mut groups: Vec<GroupMeta> = Vec::new();
    let mut slot_map: SlotMap = SlotMap::default();
    let mut last_band = 0.0f64;
    let mut in_layered = false;
    for &(rank, seq) in sorted.iter() {
        let p = &files[rank as usize].rules[seq as usize];
        let band = (p.priority / 1000.0).floor();
        if groups.is_empty() || band != last_band {
            groups.push(GroupMeta::default());
            slot_map.clear();
            last_band = band;
            in_layered = false;
        }
        let group = groups.last_mut().expect("a band is open");
        // Priorities are finite and ascending here, so a band's priority-0
        // rules all precede its layered ones: one dedupe scope per part.
        let slots = match BandPart::of(use_layers_on, p.priority) {
            Some(BandPart::Layered) => {
                if !in_layered {
                    slot_map.clear();
                    in_layered = true;
                }
                &mut group.layered
            }
            Some(_) => &mut group.bare,
            None => continue,
        };
        // JS Map semantics: a repeated class keeps its first slot, latest value wins.
        match slot_map.entry(p.class_hash) {
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert((slots.len() as u32, Vec::new()));
                slots.push((rank, seq));
            }
            std::collections::hash_map::Entry::Occupied(mut occupied) => {
                let same_class = |&si: &u32| {
                    let (er, es) = slots[si as usize];
                    files[er as usize].rules[es as usize].class_name == p.class_name
                };
                let (first, rest) = occupied.get_mut();
                let existing = std::iter::once(*first).find(|si| same_class(si));
                let existing = existing.or_else(|| rest.iter().copied().find(|si| same_class(si)));
                match existing {
                    Some(si) => slots[si as usize] = (rank, seq),
                    None => {
                        rest.push(slots.len() as u32);
                        slots.push((rank, seq));
                    }
                }
            }
        }
    }

    let header = if use_layers_on {
        layers_header(cfg, groups.len())
    } else {
        String::new()
    };
    let logical = logical_float_block(files.iter().any(|f| f.logical_float));

    let guess = logical.len() + header.len() + 64 * sorted.len().min(8192);
    let mut out = String::with_capacity(last_len.get().max(guess));
    out.push_str(&logical);
    out.push_str(&header);
    for (index, group) in groups.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut printed_part = false;
        for (emit, wrap) in [(&group.bare, false), (&group.layered, true)] {
            if emit.is_empty() {
                continue;
            }
            if printed_part {
                out.push('\n');
            }
            printed_part = true;
            if wrap {
                out.push_str("@layer ");
                out.push_str(&layer_name(layer_prefix, index));
                out.push_str("{\n");
            }
            for (j, &(rank, seq)) in emit.iter().enumerate() {
                if j > 0 {
                    out.push('\n');
                }
                let p = &files[rank as usize].rules[seq as usize];
                match p.plain_split {
                    Some(_) if use_layers_on || cfg.legacy_disable_layers || index == 0 => {
                        out.push_str(&p.ltr);
                    }
                    Some(split) => push_split(&mut out, &p.ltr, split, index),
                    None => {
                        let rtl = p.rtl.as_deref().filter(|s| !s.is_empty());
                        push_chunk(&mut out, &p.ltr, rtl, index, cfg);
                    }
                }
            }
            if wrap {
                out.push_str("\n}");
            }
        }
    }
    last_len.set(out.len());
    out
}

#[cfg(test)]
mod preparation_tests {
    use super::*;

    /// An ASCII key compares as its bytes, any other as UTF-16 code units,
    /// and a mixed set orders as comparing every key's code units would:
    /// U+FFFF sorts after an astral character's surrogates, not before it.
    #[test]
    fn rule_keys_order_as_utf16_across_encodings() {
        let rules = [
            ".xa{color:red}",
            ".xa{color:\u{e9}}",
            ".x\u{e9}{color:red}",
            ".xa{color:\u{1F600}}",
            ".xa{color:\u{ffff}}",
            ".xb{color:red}",
            ".xa{content:\"z\"}",
        ];
        let units = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        // The legacy sort reads the class name alone: the whole text here.
        let mut legacy = rules.to_vec();
        legacy.sort_by(|a, b| {
            RuleKey::for_text(a, a, true).cmp(&RuleKey::for_text(b, b, true), None, None)
        });
        let mut expected = rules.to_vec();
        expected.sort_by_key(|r| units(r));
        assert_eq!(legacy, expected);
        // The rule sort reads the property name, then the declaration, then
        // the whole rule.
        let mut sorted = rules.to_vec();
        sorted.sort_by(|a, b| {
            RuleKey::for_text("", a, false).cmp(&RuleKey::for_text("", b, false), None, None)
        });
        let mut expected = rules.to_vec();
        expected.sort_by_key(|r| {
            let (name_start, name_len) = declared_name_range(r);
            let declaration_start = r.len() - decl_slice(r).len();
            (
                units(&r[name_start..name_start + name_len]),
                units(&r[declaration_start..]),
                units(r),
            )
        });
        assert_eq!(sorted, expected);
        assert!(matches!(
            RuleKey::for_text("", rules[0], false).text,
            RuleText::Ascii(_)
        ));
        assert!(matches!(
            RuleKey::for_text("", rules[1], false).text,
            RuleText::Utf16(_)
        ));
    }

    #[test]
    fn shared_rule_survives_until_its_last_owner_is_removed() {
        let rule = StylexRule {
            class_name: "xshared".into(),
            ltr: ".xshared{color:red}".into(),
            rtl: None,
            const_key: None,
            const_val: None,
            priority: 3000.0,
        };
        let cfg = AssembleConfig::default();
        let mut registry = RuleRegistry::new();
        for rank in 0..64 {
            registry.set_file_rules(&format!("{rank:03}.ts"), vec![rule.clone(); 8]);
        }
        registry.emit(&cfg).unwrap();
        assert!(registry.incr[0].owners.is_some());
        assert_eq!(registry.incr[0].sorted.len(), 1);
        for rank in 0..64 {
            registry.set_file_rules(&format!("{rank:03}.ts"), vec![]);
            let css = registry.emit(&cfg).unwrap();
            assert_eq!(css.is_empty(), rank == 63);
            assert_eq!(
                Ok(String::from(&*css)),
                assemble(&registry.all_rules(), &cfg)
            );
        }
        assert!(registry.incr[0].owners.as_ref().unwrap().is_empty());
    }

    // Swapping a file that declares no constants must be answered by the
    // splice path, with the 0.19.2 order (re-priced constant wrappers, width
    // bounds) and layer parts (priority 0 bare) intact.
    #[test]
    fn incremental_splice_keeps_repriced_order_and_layer_parts() {
        let rule = |class_name: &str, ltr: &str, priority: f64| StylexRule {
            class_name: class_name.into(),
            ltr: ltr.into(),
            rtl: None,
            const_key: None,
            const_val: None,
            priority,
        };
        let breakpoint = StylexRule {
            class_name: "xbp".into(),
            ltr: "".into(),
            rtl: None,
            const_key: Some("xbp".into()),
            const_val: Some(Box::new(serde_json::json!("@media (min-width: 768px)"))),
            priority: 0.0,
        };
        let configs = [
            AssembleConfig::default(),
            AssembleConfig::from_json(&serde_json::json!({"useLayers": true})).unwrap(),
        ];
        let mut registry = RuleRegistry::new();
        registry.set_file_rules(
            "a.ts",
            vec![
                breakpoint,
                rule("xvars", ":root, .xvars{--xa:red;}", 0.0),
                rule(
                    "xvars-1lveb7",
                    "@media (prefers-color-scheme: dark){:root, .xvars{--xa:white;}}",
                    0.1,
                ),
            ],
        );
        registry.set_file_rules(
            "b.ts",
            vec![
                rule("xa", "var(--xbp){.xa.xa{color:red}}", 6000.0),
                rule(
                    "xb",
                    "@media (min-width: 1024px){.xb.xb{color:red}}",
                    3200.0,
                ),
            ],
        );
        registry.set_file_rules("c.ts", vec![rule("xc", ".xc{color:red}", 3000.0)]);
        for cfg in &configs {
            registry.emit(cfg).unwrap();
        }
        registry.set_file_rules(
            "c.ts",
            vec![
                rule("xkf-B", "@keyframes xkf-B{from{opacity:0;}}", 0.0),
                rule("xd", "var(--xbp){.xd.xd{color:blue}}", 6000.0),
                rule("xe", "@media (min-width: 640px){.xe.xe{color:red}}", 3200.0),
                rule("xf", "@media (max-width: 639px){.xf.xf{color:red}}", 3200.0),
            ],
        );
        let want = [
            ":root, .xvars{--xa:red;}\n@keyframes xkf-B{from{opacity:0;}}\n@media (prefers-color-scheme: dark){:root, .xvars{--xa:white;}}\n@media (min-width: 640px){.xe.xe:not(#\\#){color:red}}\n@media (min-width: 768px){.xd.xd:not(#\\#){color:blue}}\n@media (min-width: 768px){.xa.xa:not(#\\#){color:red}}\n@media (min-width: 1024px){.xb.xb:not(#\\#){color:red}}\n@media (max-width: 639px){.xf.xf:not(#\\#){color:red}}",
            "\n@layer priority1, priority2;\n:root, .xvars{--xa:red;}\n@keyframes xkf-B{from{opacity:0;}}\n@layer priority1{\n@media (prefers-color-scheme: dark){:root, .xvars{--xa:white;}}\n}\n@layer priority2{\n@media (min-width: 640px){.xe.xe{color:red}}\n@media (min-width: 768px){.xd.xd{color:blue}}\n@media (min-width: 768px){.xa.xa{color:red}}\n@media (min-width: 1024px){.xb.xb{color:red}}\n@media (max-width: 639px){.xf.xf{color:red}}\n}",
        ];
        for (cfg, want) in configs.iter().zip(want) {
            let spliced = registry.try_incremental(cfg).expect("the splice path");
            assert_eq!(spliced, want);
            assert_eq!(Ok(spliced), assemble(&registry.all_rules(), cfg));
        }
    }

    #[test]
    fn edits_that_remove_repetition_switch_back_to_inline_storage() {
        let rule = |i: usize| StylexRule {
            class_name: format!("x{i}").into(),
            ltr: format!(".x{i}{{width:{i}px}}").into(),
            rtl: None,
            const_key: None,
            const_val: None,
            priority: 3000.0,
        };
        let mut registry = RuleRegistry::new();
        let cfg = AssembleConfig::default();
        for i in 0..64 {
            registry.set_file_rules(&format!("{i:03}.ts"), vec![rule(0); 8]);
        }
        registry.emit(&cfg).unwrap();
        assert!(registry.incr[0].pool.is_some());
        for i in 0..64 {
            registry.set_file_rules(
                &format!("{i:03}.ts"),
                (1 + i * 8..1 + (i + 1) * 8).map(rule).collect(),
            );
            assert_eq!(
                registry.emit(&cfg).map(|css| css.to_string()),
                assemble(&registry.all_rules(), &cfg)
            );
        }
        assert!(registry.incr[0].pool.is_none());
    }

    #[test]
    fn keyed_order_fallback_matches_direct_comparator_with_duplicates() {
        let mk = |class_name: &str, ltr: &str, priority: f64| StylexRule {
            class_name: class_name.into(),
            ltr: ltr.into(),
            rtl: None,
            const_key: None,
            const_val: None,
            priority,
        };
        // Non-ASCII triggers unverified keys and NaN triggers non-finite priority,
        // both alongside duplicate rules so `unique.len() != non_const.len()`.
        let rules = vec![
            mk("xa", ".xa{content:\"café\"}", 3000.0),
            mk("xb", ".xb{color:red}", 3000.0),
            mk("xa", ".xa{content:\"café\"}", 3000.0),
            mk("xc", ".xc{content:\"naïve\"}", f64::NAN),
            mk("xb", ".xb{color:red}", 3000.0),
            mk("xd", ".xd{color:blue}", 3000.0),
        ];
        for legacy in [false, true] {
            let cfg = AssembleConfig {
                use_legacy_classnames_sort: legacy,
                ..AssembleConfig::default()
            };
            assert_eq!(
                assemble(&rules, &cfg),
                assemble_with_comparator(&rules, &cfg, default_locale_cmp),
                "legacy={legacy}"
            );
        }
    }
}

#[cfg(test)]
mod substitution_tests {
    use super::*;

    fn rule(class_name: &str, ltr: &str, rtl: Option<&str>, priority: f64) -> StylexRule {
        StylexRule {
            class_name: class_name.into(),
            ltr: ltr.into(),
            rtl: rtl.map(Into::into),
            const_key: None,
            const_val: None,
            priority,
        }
    }

    fn constant(key: &str, value: &str) -> StylexRule {
        StylexRule {
            class_name: key.into(),
            ltr: "".into(),
            rtl: None,
            const_key: Some(key.into()),
            const_val: Some(Box::new(serde_json::Value::String(value.to_string()))),
            priority: 0.0,
        }
    }

    /// The texts substitution meets: a constant's reference and its key-rewrite needle,
    /// alone, in longer names, after extra dashes, beside other variables, or with neither.
    fn substitution_texts(names: &[&str]) -> Vec<String> {
        let mut texts = vec![
            String::new(),
            "-".to_owned(),
            "--".to_owned(),
            "---".to_owned(),
            ".x{color:red}".to_owned(),
            ".x{margin:-1px}".to_owned(),
            ".x{color:var(--other)}".to_owned(),
            ".x{--other:1px}".to_owned(),
            ".x{width:calc(100% - var(--other))}".to_owned(),
            ".x{content:\"--\"}".to_owned(),
            format!(".x{{content:\"{}\"}}", "-".repeat(5_000)),
        ];
        for name in names {
            for text in [
                format!(".x{{color:var(--{name})}}"),
                format!(".x{{color:var(--{name}x)}}"),
                format!(".x{{color:var(-{name})}}"),
                format!(".x{{color:var(---{name})}}"),
                format!(".x{{--{name}:1px}}"),
                format!(".x{{---{name}:1px}}"),
                format!(".x{{--{name}x:1px}}"),
                format!(".x{{--{name} :1px}}"),
                format!(".x{{x--{name}:1px}}"),
                format!(".x{{--{name}"),
                format!(".x{{margin:var(--other) var(--{name}) var(--{name})}}"),
                format!(".x{{--{name}:var(--{name})}}"),
                format!(".x{{{}{name}:1px}}", "-".repeat(5_000)),
                format!(
                    ".x{{content:\"{}\";color:var(--{name})}}",
                    "-".repeat(5_000)
                ),
            ] {
                texts.push(text);
            }
        }
        texts
    }

    #[test]
    fn substitution_skips_only_texts_that_name_no_constant() {
        let long = "n".repeat(5_000);
        let names = ["a", "ab", "a-b", "x1abc", long.as_str()];
        let mut decls: Vec<(String, ConstVal)> = names
            .iter()
            .map(|name| {
                (
                    format!("var(--{name})"),
                    ConstVal::from_json(&serde_json::json!("var(--target, 1px)")),
                )
            })
            .collect();
        decls.push((
            "var(--plain)".to_owned(),
            ConstVal::from_json(&serde_json::json!("12px")),
        ));
        let prepared = prepare_consts(&decls);
        assert!(prepared.names.is_some());
        let texts = substitution_texts(&[names.as_slice(), &["plain"]].concat());
        let mut changed = 0;
        for text in &texts {
            let expected = substitute_each(text, &prepared.list);
            changed += usize::from(expected.is_some());
            assert_eq!(substitute_consts(text, &prepared), expected, "{text:?}");
        }
        assert!(
            changed > names.len() * 4,
            "the texts reach every substitution"
        );
        // The skip does skip: a text naming only other variables is never tried.
        for text in [".x{color:red}", ".x{color:var(--other)}", ".x{--ax:1px}"] {
            assert!(!prepared.may_name_one(text), "{text:?}");
        }
    }

    #[test]
    fn a_constant_name_that_could_end_early_turns_the_skip_off() {
        for var_ref in ["var(--a:b)", "var(--a)b)", "--a", "var(-a)"] {
            let prepared = prepare_consts(&[(
                var_ref.to_owned(),
                ConstVal::from_json(&serde_json::json!("1px")),
            )]);
            assert!(prepared.names.is_none(), "{var_ref}");
            assert!(prepared.may_name_one(".x{color:red}"));
        }
    }

    #[test]
    fn a_large_sheet_substitutes_rule_by_rule_and_assembles_like_the_registry() {
        // A seeded corpus shaped like an app's: most rules name no constant, some name
        // one by reference or as a declared key, some carry rtl, across priority bands.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut rules: Vec<StylexRule> = (0..300)
            .map(|i| {
                let value = match i % 3 {
                    0 => format!("var(--target{i}, {i}px)"),
                    1 => format!("{i}px"),
                    _ => format!("var(--k{})", (i + 1) % 300),
                };
                constant(&format!("k{i}"), &value)
            })
            .collect();
        for i in 0..20_000 {
            let class = format!("x{i}");
            let k = next(300);
            let body = match next(8) {
                0 => format!("color:var(--k{k})"),
                1 => format!("--k{k}:{i}px"),
                2 => format!("margin:var(--other{k}) var(--k{k}x)"),
                3 => format!("width:calc(100% - var(--k{k}))"),
                _ => format!("padding:{}px", next(64)),
            };
            let rtl = (next(10) == 0).then(|| format!(".{class}{{{body};direction:rtl}}"));
            let priority = [1000.0, 3000.0, 3000.5, 4000.0][next(4) as usize];
            rules.push(rule(
                &class,
                &format!(".{class}{{{body}}}"),
                rtl.as_deref(),
                priority,
            ));
        }
        let consts =
            collect_resolved_consts(rules.iter().filter(|r| is_const_rule(r)).map(const_decl))
                .unwrap();
        let prepared = prepare_consts(&consts);
        let mut named = 0;
        for text in rules
            .iter()
            .flat_map(|r| std::iter::once(&*r.ltr).chain(r.rtl.as_deref()))
        {
            let expected = substitute_each(text, &prepared.list);
            named += usize::from(expected.is_some());
            assert_eq!(substitute_consts(text, &prepared), expected, "{text:?}");
        }
        assert!(named > 5_000, "{named} texts name a constant");
        for cfg in [
            AssembleConfig::default(),
            AssembleConfig {
                use_layers: LayersConfig::On {
                    before: Vec::new(),
                    after: Vec::new(),
                    prefix: None,
                },
                ..AssembleConfig::default()
            },
        ] {
            let mut registry = RuleRegistry::new();
            for (at, chunk) in rules.chunks(500).enumerate() {
                registry.set_file_rules(&format!("{at:03}.ts"), chunk.to_vec());
            }
            assert_eq!(
                registry.emit(&cfg).map(|css| css.to_string()),
                assemble(&rules, &cfg)
            );
        }
    }
}
