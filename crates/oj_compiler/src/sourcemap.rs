/// `data:application/json;base64,...` for a raw map JSON string (Vite's
/// genSourceMapUrl, sourcemap.ts).
pub fn map_json_to_data_url(json: &str) -> String {
    use base64::Engine as _;
    format!(
        "data:application/json;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(json)
    )
}

/// A map for edits that keep lines where they were (Start's compile, the
/// glob and variable-import expansions): each generated line maps to its
/// source line, a segment at every token, so a token keeps its exact column
/// wherever its line's text before or after the edit is unchanged, and one
/// inside the edit maps to where the edit began. Columns count UTF-16 code
/// units. When lines were added (a hoisted import, a provider's export) or
/// removed, the lines are aligned: a generated line equal to the source
/// line at its position maps to it; one equal to a source line further on
/// maps to that line, the ones between it skipped; an edited or new line
/// (a blank one left by a deletion among them) keeps its position after
/// the last line aligned, so a rewrite that keeps its lines in place maps
/// each to its own even where their text changed.
pub fn line_map_json(source: &str, original: &str, generated: &str) -> String {
    let lines = generated.split('\n').count();
    let mut mappings = String::new();
    let (mut at_line, mut first) = (0usize, true);
    let (mut prev_gen_col, mut prev_src_line, mut prev_src_col) = (0i64, 0i64, 0i64);
    line_segments(
        original,
        generated,
        &mut |line, gen_col, src_line, src_col| {
            let line = line as usize;
            while at_line < line {
                mappings.push(';');
                at_line += 1;
                first = true;
                prev_gen_col = 0;
            }
            if !first {
                mappings.push(',');
            }
            first = false;
            let (gen_col, src_line, src_col) = (gen_col as i64, src_line as i64, src_col as i64);
            vlq(&mut mappings, gen_col - prev_gen_col);
            vlq(&mut mappings, 0);
            vlq(&mut mappings, src_line - prev_src_line);
            vlq(&mut mappings, src_col - prev_src_col);
            prev_gen_col = gen_col;
            prev_src_line = src_line;
            prev_src_col = src_col;
        },
    );
    while at_line + 1 < lines {
        mappings.push(';');
        at_line += 1;
    }
    // Printed straight into one string: a JSON value here held a copy of
    // the source and of the mappings only to print them.
    let mut json = String::with_capacity(source.len() + original.len() + mappings.len() + 80);
    json.push_str("{\"version\":3,\"sources\":[");
    crate::scan::push_json_string(&mut json, source);
    json.push_str("],\"sourcesContent\":[");
    crate::scan::push_json_string(&mut json, original);
    json.push_str("],\"names\":[],\"mappings\":");
    crate::scan::push_json_string(&mut json, &mappings);
    json.push('}');
    json
}

/// `line_map_json` as oxc's own map value, for a rolldown hook that hands
/// the map over as one (the JSON print and its re-parse skipped).
pub fn line_map(
    source: &str,
    original: &str,
    generated: &str,
) -> oxc_sourcemap::SourceMap<'static> {
    let mut b = oxc_sourcemap::SourceMapBuilder::default();
    let src = b.add_source_and_content(source, original);
    line_segments(
        original,
        generated,
        &mut |line, gen_col, src_line, src_col| {
            b.add_token(line, gen_col, src_line, src_col, Some(src), None);
        },
    );
    b.into_sourcemap().into_owned()
}

/// The segments of a line map, `(generated line, generated column, source
/// line, source column)` in generated order, with every line's columns in
/// UTF-16 code units. The per-line scratch (the lines' chars, their unit
/// offsets, the token starts) is reused across lines.
fn line_segments(original: &str, generated: &str, emit: &mut dyn FnMut(u32, u32, u32, u32)) {
    let olines: Vec<&str> = original.split('\n').collect();
    let glines: Vec<&str> = generated.split('\n').collect();
    let same_count = olines.len() == glines.len();
    let aligned: Vec<usize> = if same_count {
        (0..glines.len()).collect()
    } else {
        let last = olines.len().saturating_sub(1);
        // `at`: the source line after the last one aligned; `run`: the
        // generated lines since, each taking the next source position.
        let (mut at, mut run) = (0usize, 0usize);
        glines
            .iter()
            .map(|g| {
                let positional = at + run;
                if olines.get(positional) == Some(g) {
                    at = positional + 1;
                    run = 0;
                    return positional;
                }
                let ahead = (!g.trim().is_empty())
                    .then(|| {
                        olines
                            .get(at..)
                            .and_then(|rest| rest.iter().position(|o| o == g))
                    })
                    .flatten();
                match ahead {
                    Some(k) => {
                        let found = at + k;
                        at = found + 1;
                        run = 0;
                        found
                    }
                    None => {
                        run += 1;
                        positional.min(last)
                    }
                }
            })
            .collect()
    };
    let (mut gc, mut oc): (Vec<char>, Vec<char>) = (Vec::new(), Vec::new());
    let (mut gu, mut ou): (Vec<u32>, Vec<u32>) = (Vec::new(), Vec::new());
    let mut starts: Vec<usize> = Vec::new();
    let units = |cs: &[char], out: &mut Vec<u32>| {
        out.clear();
        let mut n = 0u32;
        for c in cs {
            out.push(n);
            n += c.len_utf16() as u32;
        }
        out.push(n);
    };
    for (line, g) in glines.iter().enumerate() {
        let src_line = aligned[line];
        let o = olines.get(src_line).copied().unwrap_or("");
        gc.clear();
        gc.extend(g.chars());
        oc.clear();
        oc.extend(o.chars());
        units(&gc, &mut gu);
        units(&oc, &mut ou);
        starts.clear();
        starts.extend((0..gc.len()).filter(|&k| {
            let c = gc[k];
            !c.is_whitespace() && (k == 0 || !is_word(c) || !is_word(gc[k - 1]))
        }));
        let prefix = gc.iter().zip(&oc).take_while(|(a, b)| a == b).count();
        let max_suffix = gc.len().min(oc.len()) - prefix;
        let suffix = gc
            .iter()
            .rev()
            .zip(oc.iter().rev())
            .take(max_suffix)
            .take_while(|(a, b)| a == b)
            .count();
        let (line, src_line) = (line as u32, src_line as u32);
        if starts.first() != Some(&0) {
            emit(line, 0, src_line, if prefix > 0 { 0 } else { ou[0] });
        }
        for &k in &starts {
            let src = if k < prefix {
                k
            } else if k >= gc.len() - suffix {
                oc.len() - (gc.len() - k)
            } else {
                prefix
            };
            emit(line, gu[k], src_line, ou[src.min(oc.len())]);
        }
    }
}

pub(crate) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

pub(crate) fn vlq(out: &mut String, value: i64) {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut v = if value < 0 {
        ((-value) << 1) | 1
    } else {
        value << 1
    };
    loop {
        let mut digit = v & 31;
        v >>= 5;
        if v > 0 {
            digit |= 32;
        }
        out.push(B64[digit as usize] as char);
        if v == 0 {
            break;
        }
    }
}

/// A map an earlier transform of the module made, which oj's own map is
/// folded through.
pub enum InputMap<'a> {
    /// A plugin's map as it returned it; skipped when it does not parse.
    Json(&'a str),
    Parsed(oxc_sourcemap::SourceMap<'a>),
}

/// Folds oj's map through the `input_maps` (applied last to first) so served
/// positions trace to the original source. Unparseable plugin maps are
/// skipped. Each map is parsed once and the fold printed once. The JSON maps
/// are all parsed before the fold: each step's map borrows its strings from
/// the maps it reads, which must outlive the loop.
pub(crate) fn compose_input_maps(
    oj_map: &oxc_sourcemap::SourceMap,
    input_maps: &[InputMap<'_>],
) -> String {
    let decoded: Vec<Option<oxc_sourcemap::SourceMap>> = input_maps
        .iter()
        .map(|input| match input {
            InputMap::Json(json) => oxc_sourcemap::SourceMap::from_json_string(json).ok(),
            InputMap::Parsed(_) => None,
        })
        .collect();
    let mut folded: Option<oxc_sourcemap::SourceMap> = None;
    for (input, decoded) in input_maps.iter().zip(&decoded).rev() {
        let inner = match input {
            InputMap::Parsed(map) => map,
            InputMap::Json(_) => match decoded {
                Some(map) => map,
                None => continue,
            },
        };
        folded = Some(compose_two(folded.as_ref().unwrap_or(oj_map), inner));
    }
    folded.as_ref().unwrap_or(oj_map).to_json_string()
}

/// `outer` (served -> intermediate) through `inner` (intermediate -> original).
fn compose_two<'i>(
    outer: &oxc_sourcemap::SourceMap,
    inner: &'i oxc_sourcemap::SourceMap,
) -> oxc_sourcemap::SourceMap<'i> {
    let lut = inner.generate_lookup_table();
    let mut b = oxc_sourcemap::SourceMapBuilder::default();
    for t in outer.get_tokens() {
        if t.get_source_id().is_none() {
            continue;
        }
        if let Some(vt) =
            inner.lookup_source_view_token_approx(&lut, t.get_src_line(), t.get_src_col())
        {
            let src_id = vt
                .get_source()
                .map(|s| b.add_source_and_content(s, vt.get_source_content().unwrap_or("")));
            let name_id = vt.get_name().map(|n| b.add_name(n));
            b.add_token(
                t.get_dst_line(),
                t.get_dst_col(),
                vt.get_src_line(),
                vt.get_src_col(),
                src_id,
                name_id,
            );
        }
    }
    b.into_sourcemap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_map_prints_as_the_json_value_did() {
        let source = "src/\"x\" é.ts";
        let original = "const a = \"\\n\";\n\u{1}\n";
        let generated = "const a = \"\\n\";\nconst b = 1;\n\u{1}\n";
        let json = line_map_json(source, original, generated);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let value = serde_json::json!({
            "version": 3,
            "sources": [source],
            "sourcesContent": [original],
            "names": [],
            "mappings": parsed["mappings"].as_str().unwrap(),
        });
        assert_eq!(json, value.to_string());
    }

    #[test]
    fn a_line_map_keeps_columns_around_an_edit() {
        let original = "import a from \"a\";\nconst x = handler(), y = \"é\" + z;\nexport { x };\n";
        let generated =
            "import a from \"a\";\nconst x = rpc(\"id\"), y = \"é\" + z;\nexport { x };\n";
        let json = line_map_json("src/x.ts", original, generated);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let lookup = map.generate_lookup_table();
        let at = |line: u32, col: u32| {
            let t = map.lookup_token(&lookup, line, col).expect("a token");
            (t.get_src_line(), t.get_src_col())
        };
        // An unedited line keeps every column.
        assert_eq!(at(0, 7), (0, 7), "`a` on line 0");
        assert_eq!(at(2, 9), (2, 9), "`x` on line 2");
        // Before the edit on its line: exact.
        assert_eq!(at(1, 6), (1, 6), "`x` before the edit");
        // Inside the edit: where it began.
        assert_eq!(at(1, 10), (1, 10), "the edit's start");
        // After the edit on its line: shifted by the edit (`handler()` is
        // 9 units, `rpc("id")` 9 too, so the same column).
        let y_gen = generated.lines().nth(1).unwrap().find("y =").unwrap() as u32;
        let y_src = original.lines().nth(1).unwrap().find("y =").unwrap() as u32;
        assert_eq!(at(1, y_gen), (1, y_src), "`y` after the edit");
        // `z` after a non-ASCII string: UTF-16 columns.
        let line = generated.lines().nth(1).unwrap();
        let z = line.encode_utf16().count() as u32 - 1;
        assert_eq!(
            at(1, z),
            (
                1,
                original.lines().nth(1).unwrap().encode_utf16().count() as u32 - 1
            )
        );
        assert_eq!(map.get_source(0), Some("src/x.ts"));
    }

    /// A provider rewrite: statements deleted into blank lines, the
    /// declaration's text changed in place, two lines appended. Each line
    /// keeps its own source line; a blank left by a deletion anchors
    /// nothing, so the lines after it do not drift to a blank further on.
    #[test]
    fn a_line_map_aligns_a_rewrite_that_adds_lines_by_position() {
        let original = "import a from \"a\";\nimport b from \"b\";\n\nconst x = b();\n\nconst fn = create().handler(async () => ({\n  text: 1,\n}));\n\nexport const Route = 1;\n";
        let generated = "import rpc from \"rpc\";\nimport b from \"b\";\n\n\n\nconst h = rpc(1); const fn = create().handler(h, async () => ({\n  text: 1,\n}));\n\n\nexport { h };\n";
        let json = line_map_json("src/x.ts", original, generated);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let lookup = map.generate_lookup_table();
        let line = |line: u32| {
            map.lookup_token(&lookup, line, 0)
                .expect("a token")
                .get_src_line()
        };
        assert_eq!(line(1), 1, "an unchanged line");
        assert_eq!(line(3), 3, "a deleted statement's blank keeps its place");
        assert_eq!(line(5), 5, "the declaration edited in place");
        assert_eq!(line(6), 6, "the handler's body after it");
        assert_eq!(line(7), 7);
        assert_eq!(line(9), 9, "the export deleted into a blank");
        assert!(line(10) >= 9, "the appended export maps to the end");
    }

    #[test]
    fn the_typed_line_map_has_the_json_line_map_tokens() {
        let original =
            "import a from \"a\";\nconst x = handler(), y = \"é\" + z;\n\nexport { x };\n";
        let generated = "import a from \"a\";\nconst x = rpc(\"id\"), y = \"é\" + z;\nexport { x };\nexport { y };\n";
        let json = line_map_json("src/x.ts", original, generated);
        let parsed = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let typed = line_map("src/x.ts", original, generated);
        let tokens = |m: &oxc_sourcemap::SourceMap| -> Vec<(u32, u32, u32, u32)> {
            m.get_tokens()
                .map(|t| {
                    (
                        t.get_dst_line(),
                        t.get_dst_col(),
                        t.get_src_line(),
                        t.get_src_col(),
                    )
                })
                .collect()
        };
        assert_eq!(tokens(&typed), tokens(&parsed));
        assert_eq!(typed.get_source(0), Some("src/x.ts"));
        assert_eq!(typed.get_source_content(0), Some(original));
        assert_eq!(typed.to_json_string(), parsed.to_json_string());
    }
    #[test]
    fn a_shorter_edit_shifts_the_columns_after_it() {
        let original = "const x = createServerFnHandler(), tail = 1;\n";
        let generated = "const x = rpc(), tail = 1;\n";
        let json = line_map_json("a.ts", original, generated);
        let map = oxc_sourcemap::SourceMap::from_json_string(&json).unwrap();
        let lookup = map.generate_lookup_table();
        let t = map
            .lookup_token(&lookup, 0, generated.find("tail").unwrap() as u32)
            .unwrap();
        assert_eq!(t.get_src_col(), original.find("tail").unwrap() as u32);
    }

    #[test]
    fn compose_two_traces_served_position_back_to_original_source() {
        use oxc_sourcemap::SourceMapBuilder;
        // inner (plugin map): intermediate (0,0) -> original src.tsx (5,2).
        let mut ib = SourceMapBuilder::default();
        let sid = ib.add_source_and_content("src.tsx", "original source");
        ib.add_token(0, 0, 5, 2, Some(sid), None);
        let inner = ib.into_sourcemap();
        // outer (oj/oxc map): served (1,4) -> intermediate (0,0).
        let mut ob = SourceMapBuilder::default();
        let iid = ob.add_source_and_content("intermediate.js", "intermediate");
        ob.add_token(1, 4, 0, 0, Some(iid), None);
        let outer = ob.into_sourcemap();

        let composed = compose_two(&outer, &inner);
        let lut = composed.generate_lookup_table();
        let vt = composed
            .lookup_source_view_token(&lut, 1, 4)
            .expect("served (1,4) should map");
        // The served position now points at the ORIGINAL source, not the intermediate.
        assert_eq!(
            vt.get_source(),
            Some("src.tsx"),
            "source is the original file"
        );
        assert_eq!(
            vt.get_src_line(),
            5,
            "original line preserved through compose"
        );
        assert_eq!(
            vt.get_src_col(),
            2,
            "original column preserved through compose"
        );
    }

    #[test]
    fn compose_input_maps_folds_and_degrades_gracefully() {
        use oxc_sourcemap::{SourceMap, SourceMapBuilder};
        let mut ib = SourceMapBuilder::default();
        let sid = ib.add_source_and_content("app.tsx", "let x = 1;");
        ib.add_token(0, 0, 9, 3, Some(sid), None);
        let plugin_map = ib.into_sourcemap().to_json_string();

        let mut ob = SourceMapBuilder::default();
        let iid = ob.add_source_and_content("app.plugin.js", "intermediate");
        ob.add_token(0, 0, 0, 0, Some(iid), None);
        let oj_map = ob.into_sourcemap();

        // The fold traces through the plugin map to the original file.
        let folded = compose_two(&oj_map, &SourceMap::from_json_string(&plugin_map).unwrap())
            .to_json_string();
        assert!(
            folded.contains("app.tsx"),
            "folded map references the original source: {folded}"
        );

        // The composed map is raw JSON; the serve-time encoder turns it into
        // the inline data URL (Vite's genSourceMapUrl split).
        let json = compose_input_maps(&oj_map, &[InputMap::Json(&plugin_map)]);
        assert!(json.trim_start().starts_with('{'), "raw JSON map: {json}");
        let url = map_json_to_data_url(&json);
        assert!(
            url.starts_with("data:application/json") && url.contains("base64,"),
            "emits an inline data URL: {url}",
        );

        // Garbage input maps degrade to oj's own map rather than erroring.
        let fallback = compose_input_maps(&oj_map, &[InputMap::Json("not json")]);
        assert_eq!(fallback, oj_map.to_json_string());
    }

    /// The fold as it ran before maps were composed in memory: every step
    /// through a JSON string.
    fn compose_through_json(oj_map: &oxc_sourcemap::SourceMap, input_maps: &[String]) -> String {
        use oxc_sourcemap::SourceMap;
        let mut acc = oj_map.to_json_string();
        for pm in input_maps.iter().rev() {
            let outer = SourceMap::from_json_string(&acc).unwrap();
            let Ok(inner) = SourceMap::from_json_string(pm) else {
                continue;
            };
            acc = compose_two(&outer, &inner).to_json_string();
        }
        SourceMap::from_json_string(&acc).unwrap().to_json_string()
    }

    #[test]
    fn the_in_memory_fold_serializes_what_the_json_fold_did() {
        use oxc_sourcemap::SourceMapBuilder;
        let mut first = SourceMapBuilder::default();
        let id = first.add_source_and_content("app.tsx", "const é = 1;\nexport { é };\n");
        for (line, col) in [(0, 0), (0, 6), (0, 10), (2, 0), (2, 9)] {
            first.add_token(line, col, line.min(1), col / 2, Some(id), None);
        }
        let first = first.into_sourcemap();
        let mut second = SourceMapBuilder::default();
        let id = second.add_source_and_content("app.stylex.js", "intermediate one");
        let name = second.add_name("é");
        for (line, col) in [(0, 0), (1, 2), (1, 8), (3, 0), (3, 4)] {
            second.add_token(line, col, line.saturating_sub(1), col, Some(id), Some(name));
        }
        let second = second.into_sourcemap();
        let mut oj = SourceMapBuilder::default();
        let id = oj.add_source_and_content("app.plugin.js", "intermediate two");
        for (line, col) in [(0, 0), (0, 4), (1, 0), (2, 3), (4, 1), (5, 0)] {
            oj.add_token(line, col, line.min(3), col, Some(id), None);
        }
        oj.add_token(6, 0, 0, 0, None, None);
        let oj_map = oj.into_sourcemap();

        let json = [first.to_json_string(), second.to_json_string()];
        let garbage = "not json".to_string();
        for maps in [
            vec![],
            vec![json[0].clone()],
            vec![json[0].clone(), json[1].clone()],
            vec![json[0].clone(), garbage.clone(), json[1].clone()],
            vec![garbage.clone()],
        ] {
            let expected = compose_through_json(&oj_map, &maps);
            let as_json: Vec<InputMap> = maps.iter().map(|m| InputMap::Json(m)).collect();
            assert_eq!(compose_input_maps(&oj_map, &as_json), expected);
            let as_parsed: Vec<InputMap> = maps
                .iter()
                .map(|m| match oxc_sourcemap::SourceMap::from_json_string(m) {
                    Ok(map) => InputMap::Parsed(map),
                    Err(_) => InputMap::Json(m),
                })
                .collect();
            assert_eq!(compose_input_maps(&oj_map, &as_parsed), expected);
        }
    }
}
