use super::{BuildHookPlan, HookFilter, HookFilterPlan};

fn plan(json: &str) -> HookFilterPlan {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    HookFilterPlan::from_json(Some(&v))
}

#[test]
fn absent_hook_wants_nothing() {
    let p = plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#);
    assert!(!p.wants("/app/src/main.tsx", None));
}

#[test]
fn unfiltered_hook_wants_everything() {
    let p = plan(r#"{"present":true,"unfiltered":true,"plugins":[]}"#);
    assert!(p.wants("anything", None));
}

#[test]
fn id_filter_gates_by_module_id() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.tsx$","flags":""}],"code":[]}]}"#,
    );
    assert!(p.wants("/app/src/App.tsx", None));
    assert!(!p.wants("/app/node_modules/react/index.js", None));
}

#[test]
fn id_and_code_filters_of_one_plugin_both_apply() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.js$","flags":""}],"code":[{"literal":"import.meta.glob"}]}]}"#,
    );
    assert!(p.wants("/a.js", Some("import.meta.glob(\"./x\")")));
    assert!(!p.wants("/a.js", Some("plain code")));
    assert!(!p.wants("/a.ts", Some("import.meta.glob(\"./x\")")));
    // No code available (load/resolveId shape): the code half must pass.
    assert!(p.wants("/a.js", None));
}

#[test]
fn filters_union_across_plugins() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.md$","flags":""}],"code":[]},{"id":[{"source":"\\.svg$","flags":""}],"code":[]}]}"#,
    );
    assert!(p.wants("/doc.md", None));
    assert!(p.wants("/icon.svg", None));
    assert!(!p.wants("/main.ts", None));
}

#[test]
fn case_insensitive_js_regex_carries_over() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.SVG$","flags":"i"}],"code":[]}]}"#,
    );
    assert!(p.wants("/icon.svg", None));
}

#[test]
fn dotall_carries_and_multiline_fails_open() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[],"code":[{"source":"a.b","flags":"s"}]}]}"#,
    );
    assert!(p.wants("/a.js", Some("a\nb")));
    assert!(!p.wants("/a.js", Some("ab")));
    // JS multiline anchors honor \r and \u2028, Rust's (?m) only \n.
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[],"code":[{"source":"^import\\s","flags":"m"}]}]}"#,
    );
    assert!(p.wants("/a.js", Some("// banner\rimport x from \"y\";")));
}

#[test]
fn windows_ids_match_slash_normalized_like_the_host() {
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"/src/.*\\.tsx$","flags":""}],"code":[]}]}"#,
    );
    assert!(p.wants(r"C:\app\src\App.tsx", None));
    assert!(!p.wants(r"C:\app\node_modules\x\index.js", None));
}

#[test]
fn uncompilable_regex_fails_open_to_unfiltered() {
    // JS lookahead does not compile in the regex crate; the plan must then
    // treat that plugin as unfiltered rather than never offering it modules.
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"(?!never)x","flags":""}],"code":[]}]}"#,
    );
    assert!(p.wants("/anything/at/all", None));
}

#[test]
fn malformed_plan_fails_open() {
    let p = HookFilterPlan::from_json(None);
    assert!(p.wants("x", None));
    let p = plan(r#"{"plugins":"nope"}"#);
    assert!(p.wants("x", None));
}

#[test]
fn empty_filter_entry_fails_open() {
    let p = plan(r#"{"present":true,"unfiltered":false,"plugins":[{"id":[],"code":[]}]}"#);
    assert!(p.wants("/anything", None));
}

#[test]
fn string_id_globs_gate_like_vites_picomatch() {
    // gatePatterns sends a string id filter as Vite's cwd-joined glob.
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"glob":"**/*.svg"},{"glob":"/app/src/*.{md,mdx}"}],"code":[]}]}"#,
    );
    assert!(p.wants("/app/src/icon.svg", None));
    assert!(p.wants("/app/src/.hidden/icon.svg", None), "dot: true");
    assert!(
        p.wants("/app/node_modules/x/icon.svg", None),
        "no node_modules ignore"
    );
    assert!(p.wants("/app/src/doc.mdx", None));
    assert!(!p.wants("/app/src/deep/doc.md", None));
    assert!(!p.wants("/app/src/main.ts", None));
}

#[test]
fn extglobs_and_unknown_patterns_fail_open() {
    for item in [
        r#"{"glob":"**/*.@(svg|png)"}"#,
        r#"{"glob":"/app/src/[[:alpha:]].ts"}"#,
        r#"{"glob":"/app/src/*.{1..3}"}"#,
        r#"{"glob":"**/*.[!j]s"}"#,
        r#"{"glob":"!**/*.ts"}"#,
        r#"{"any":true}"#,
        r#"{"source":"(?<=x)y","flags":""}"#,
    ] {
        let f = HookFilter::from_json(&serde_json::from_str(item).unwrap());
        assert!(f.is_match("/anything.ts"), "{item} matches everything");
    }
}

#[test]
fn ascii_word_boundaries_match_like_js() {
    // JS's \b is ASCII: next to a non-ASCII letter JS sees a boundary, Rust's
    // Unicode \b does not.
    let filters = HookFilter::list_from_json(r#"[{"source":"\\bimport\\b","flags":""}]"#);
    assert!(filters[0].is_match("éimport x"));
    assert!(!filters[0].is_match("reimported"));
}

#[test]
fn rust_only_regex_syntax_reads_as_js_does() {
    use super::rust_regex_from_js as js;
    let re = |source: &str| regex::Regex::new(&js(source, "").unwrap()).unwrap();
    // Rust's set operators and nested class are JS's plain characters.
    assert!(re("[a&&b]").is_match("&"));
    assert!(re("[a~~b]").is_match("~"));
    assert!(re("[[x]").is_match("["));
    // A letter escape JS gives no meaning is the letter (no u flag here).
    assert!(re(r"\pL").is_match("pL"));
    assert!(!re(r"\pL").is_match("é"));
    assert!(re(r"\Afoo\z").is_match("xAfooz"));
    // JS's \d \w \s are ASCII (\s its own set), in a set and out of it.
    assert!(!re(r"^\d$").is_match("\u{0663}"));
    assert!(!re(r"^[\w]$").is_match("é"));
    assert!(re(r"^\s$").is_match("\u{FEFF}"));
    assert!(re(r"^\W$").is_match("é"));
    assert_eq!(js(r"\.svg$", "i").as_deref(), Some(r"(?i)\.svg$"));
    // JS's \0 is NUL, a virtual id's prefix (a plugin's `/^\0virtual:/`),
    // written as itself or as the escape; Rust reads \0 as an octal escape
    // it refuses, which would make the filter match everything.
    assert!(re(r"^\0virtual:cloudflare\/").is_match("\0virtual:cloudflare/x"));
    assert!(!re(r"^\0virtual:cloudflare\/").is_match("/app/src/main.tsx"));
    assert!(re("^\0virtual:x$").is_match("\0virtual:x"));
    assert!(!re("^\0virtual:x$").is_match("virtual:x"));
    assert_eq!(js(r"\01", "").as_deref(), Some(r"\01"));
}

#[test]
fn js_regex_syntax_rust_cannot_carry_fails_open() {
    use super::rust_regex_from_js as js;
    for (source, flags) in [
        ("x", "m"),
        ("x", "u"),
        ("[+--]", ""),
        (r"[\W]", ""),
        (r"\x{41}", ""),
        (r"\u{41}", ""),
    ] {
        assert_eq!(js(source, flags), None, "/{source}/{flags}");
    }
    let f = HookFilter::from_json(&serde_json::json!({"source": "(?<=x)y", "flags": ""}));
    assert!(
        f.is_match("/anything.ts"),
        "an uncompilable regex matches everything"
    );
}

// Vite's container runs a `load` with `order: "pre"`, then the plugins in
// enforce order with vite:asset between the pre and the normal ones: a
// module vite:asset answers (a plain svg) is only ever claimed by a hook
// that runs before it. The host flags those; the rest are not asked for one.
#[test]
fn a_module_vite_asset_answers_is_only_offered_to_the_hooks_before_it() {
    // An always-offered plugin after vite:asset (a normal plugin's
    // function-form load): offered modules in general, not an asset's.
    let p =
        plan(r#"{"present":true,"unfiltered":true,"unfilteredBeforeAsset":false,"plugins":[]}"#);
    assert!(p.wants("/app/src/logo.svg", None));
    assert!(!p.wants_before_asset("/app/src/logo.svg"));
    // The same shape on a pre plugin (lovable-tagger): offered the asset too.
    let p = plan(r#"{"present":true,"unfiltered":true,"unfilteredBeforeAsset":true,"plugins":[]}"#);
    assert!(p.wants_before_asset("/app/src/logo.svg"));
    // Filtered plugins: only one that runs before vite:asset and whose
    // filter matches the id is asked for the asset.
    let p = plan(
        r#"{"present":true,"unfiltered":false,"unfilteredBeforeAsset":false,"plugins":[
            {"id":[{"source":"\\.svg$","flags":""}],"code":[],"beforeAsset":false},
            {"id":[{"source":"^virtual:","flags":""}],"code":[],"beforeAsset":true}
        ]}"#,
    );
    assert!(p.wants("/app/src/logo.svg", None));
    assert!(!p.wants_before_asset("/app/src/logo.svg"));
    assert!(p.wants_before_asset("virtual:answer"));
    let p = plan(
        r#"{"present":true,"unfiltered":false,"unfilteredBeforeAsset":false,"plugins":[
            {"id":[{"source":"\\.svg$","flags":""}],"code":[],"beforeAsset":true}
        ]}"#,
    );
    assert!(p.wants_before_asset("/app/src/logo.svg"));
    assert!(!p.wants_before_asset("/app/src/main.tsx"));
}

// A host without the order flags (an older one) is read as the open side:
// the gate may over-ask, never skip a plugin Vite would run.
#[test]
fn a_plan_without_order_flags_is_open_on_the_asset_side() {
    let p = plan(r#"{"present":true,"unfiltered":true,"plugins":[]}"#);
    assert!(p.wants_before_asset("/app/src/logo.svg"));
    let p = plan(
        r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.svg$","flags":""}],"code":[]}]}"#,
    );
    assert!(p.wants_before_asset("/app/src/logo.svg"));
    assert!(!p.wants_before_asset("/app/src/main.tsx"));
}

/// The routing predicate for a request of a file oj does not compile: a
/// `load` or `transform` filter that could match the id, query included,
/// claims it; an id no hook's filter matches is served as the file.
#[test]
fn a_load_or_transform_filter_claims_a_module_by_its_id_and_query() {
    let both = BuildHookPlan {
        transform: plan(
            r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.mdx$","flags":""}],"code":[]}]}"#,
        ),
        load: plan(
            r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\?w=\\d+","flags":""}],"code":[]}]}"#,
        ),
        resolve_id: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
    };
    assert!(
        both.claims_module("/app/src/content/blog/a.mdx"),
        "the transform's id filter"
    );
    assert!(
        both.claims_module("/app/src/hero.jpg?w=72&format=webp"),
        "the load's id filter, on the query"
    );
    assert!(
        !both.claims_module("/app/src/hero.jpg"),
        "the same image without the query"
    );
    assert!(
        !both.claims_module("/app/src/notes.txt"),
        "a file no filter names"
    );

    // A code filter alone cannot decide before the source exists: it passes.
    let code_only = BuildHookPlan {
        transform: plan(
            r#"{"present":true,"unfiltered":false,"plugins":[{"id":[],"code":[{"literal":"frontmatter"}]}]}"#,
        ),
        load: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        resolve_id: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
    };
    assert!(code_only.claims_module("/app/src/a.mdx"));

    // Neither hook present: nothing is claimed.
    let none = BuildHookPlan {
        transform: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        load: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        resolve_id: plan(r#"{"present":true,"unfiltered":true,"plugins":[]}"#),
    };
    assert!(
        !none.claims_module("/app/src/a.mdx"),
        "resolveId alone serves no module"
    );
}

/// What a plain asset import consults: a filter that names the id, never a
/// function-form hook that is offered everything.
#[test]
fn only_an_id_filter_names_a_module_outright() {
    let filtered = BuildHookPlan {
        transform: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        load: plan(
            r#"{"present":true,"unfiltered":false,"plugins":[{"id":[{"source":"\\.png$","flags":""}],"code":[]}]}"#,
        ),
        resolve_id: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
    };
    assert!(filtered.names_module("/app/src/logo.png"));
    assert!(!filtered.names_module("/app/src/logo.jpg"));
    assert!(filtered.claims_module("/app/src/logo.png"));

    let unfiltered = BuildHookPlan {
        transform: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        load: plan(r#"{"present":true,"unfiltered":true,"plugins":[]}"#),
        resolve_id: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
    };
    assert!(
        !unfiltered.names_module("/app/src/logo.png"),
        "a hook offered everything names nothing"
    );
    assert!(
        unfiltered.claims_module("/app/src/logo.png"),
        "but it could claim anything"
    );

    let code_only = BuildHookPlan {
        transform: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
        load: plan(
            r#"{"present":true,"unfiltered":false,"plugins":[{"id":[],"code":[{"literal":"x"}]}]}"#,
        ),
        resolve_id: plan(r#"{"present":false,"unfiltered":false,"plugins":[]}"#),
    };
    assert!(
        !code_only.names_module("/app/src/logo.png"),
        "a code filter names no id"
    );
}
