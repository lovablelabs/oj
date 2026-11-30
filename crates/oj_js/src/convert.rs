// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! JSON across the Rust/V8 boundary, through V8's own JSON parser rather than
//! serde_v8: with serde_json's "arbitrary_precision" feature enabled anywhere
//! in the build, serde_v8 serializes numbers as an internal struct, which V8
//! sees as an object.

use deno_core::v8;
use deno_runtime::worker::MainWorker;

use crate::EngineError;

pub(crate) fn js_err(e: impl std::fmt::Display) -> EngineError {
    EngineError::Js(e.to_string())
}

/// The result of a call's promise, as `call_with_args` settles it.
pub(crate) type SettledResult = Result<v8::Global<v8::Value>, Box<deno_core::error::JsError>>;

pub(crate) fn settled_to_json(
    worker: &mut MainWorker,
    result: SettledResult,
) -> Result<serde_json::Value, EngineError> {
    match result {
        Ok(global) => {
            deno_core::scope!(scope, &mut worker.js_runtime);
            let local = v8::Local::new(scope, global);
            Ok(v8_to_json(scope, local))
        }
        Err(e) => Err(EngineError::Js(e.to_string())),
    }
}

/// One argument of a call, as its caller holds it: JSON, or text the
/// caller shares (a module's code, which a hook call carries beside the
/// key its concurrent twins are found by), read in place into V8.
#[derive(Clone, Debug)]
pub enum CallArg {
    Json(serde_json::Value),
    Str(std::sync::Arc<str>),
    /// A list of strings, one JavaScript array.
    Strs(std::sync::Arc<[std::sync::Arc<str>]>),
}

impl From<serde_json::Value> for CallArg {
    fn from(value: serde_json::Value) -> Self {
        CallArg::Json(value)
    }
}

pub(crate) fn arg_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    arg: &CallArg,
) -> Result<v8::Local<'s, v8::Value>, EngineError> {
    match arg {
        CallArg::Json(value) => json_to_v8(scope, value),
        CallArg::Str(text) => Ok(v8_string(scope, text)?.into()),
        CallArg::Strs(texts) => {
            let mut elements = Vec::with_capacity(texts.len());
            for text in texts.iter() {
                elements.push(v8_string(scope, text)?.into());
            }
            Ok(v8::Array::new_with_elements(scope, &elements).into())
        }
    }
}

fn v8_string<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    text: &str,
) -> Result<v8::Local<'s, v8::String>, EngineError> {
    v8::String::new(scope, text)
        .ok_or_else(|| EngineError::Js("argument is too large for V8".into()))
}

/// The value built in V8 member by member: a string is one copy into V8
/// (hook arguments are mostly strings: module code, ids, maps), where the
/// JSON text was an escape, a copy and a `JSON.parse`. A number no double
/// holds goes through V8's parser as before.
pub(crate) fn json_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: &serde_json::Value,
) -> Result<v8::Local<'s, v8::Value>, EngineError> {
    Ok(match value {
        serde_json::Value::Null => v8::null(scope).into(),
        serde_json::Value::Bool(flag) => v8::Boolean::new(scope, *flag).into(),
        serde_json::Value::Number(number) => match number.as_f64() {
            Some(double) => v8::Number::new(scope, double).into(),
            None => return parsed_json(scope, value),
        },
        serde_json::Value::String(text) => v8_string(scope, text)?.into(),
        serde_json::Value::Array(items) => {
            let mut elements = Vec::with_capacity(items.len());
            for item in items {
                elements.push(json_to_v8(scope, item)?);
            }
            v8::Array::new_with_elements(scope, &elements).into()
        }
        serde_json::Value::Object(members) => {
            let object = v8::Object::new(scope);
            for (key, item) in members {
                let key = v8_string(scope, key)?;
                let item = json_to_v8(scope, item)?;
                // An own property whatever the key, as `JSON.parse` defines
                // one (`__proto__` included).
                if object
                    .create_data_property(scope, key.into(), item)
                    .is_none()
                {
                    return Err(EngineError::Js("argument could not be built in V8".into()));
                }
            }
            object.into()
        }
    })
}

fn parsed_json<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: &serde_json::Value,
) -> Result<v8::Local<'s, v8::Value>, EngineError> {
    let text = serde_json::to_string(value).map_err(js_err)?;
    let text = v8_string(scope, &text)?;
    v8::json::parse(scope, text).ok_or_else(|| EngineError::Js("argument is not valid JSON".into()))
}

/// `null` when the value has no JSON representation (functions, undefined,
/// cycles).
pub(crate) fn v8_to_json(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<v8::Value>,
) -> serde_json::Value {
    // The plugin host replies with one JSON string; escaping it again only
    // to parse it straight back would cost two passes over the payload.
    if value.is_string() {
        return serde_json::Value::String(value.to_rust_string_lossy(scope));
    }
    v8::json::stringify(scope, value)
        .map(|text| text.to_rust_string_lossy(scope))
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a call's arguments are in V8 is what `JSON.parse` of their text
    /// would be: echoed back, they are the JSON that went in, an own
    /// `__proto__` property and a shared string list included.
    #[tokio::test]
    async fn arguments_reach_a_call_as_their_json() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"name":"fixture-app","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("job.mjs"),
            "export function echo(...args) { return args; }\n\
             export function ownProto(o) { return Object.hasOwn(o, \"__proto__\"); }\n",
        )
        .unwrap();
        let engine =
            crate::JsEngine::spawn(crate::EngineConfig::new(root.path()), None, None).unwrap();
        let value = serde_json::json!({
            "a": [1, 2.5, -3, true, null, "s\"\n\u{2028}é", [], {}],
            "__proto__": { "x": 1 },
            "": "empty key",
            "n": 4503599627370496i64,
        });
        let strs: std::sync::Arc<[std::sync::Arc<str>]> = ["code\n", "/src/a.ts"]
            .into_iter()
            .map(std::sync::Arc::from)
            .collect();
        let echoed = engine
            .call_with(
                "job.mjs",
                "echo",
                vec![
                    CallArg::Json(value.clone()),
                    CallArg::Str("x".into()),
                    CallArg::Strs(strs),
                ],
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            echoed,
            serde_json::json!([value, "x", ["code\n", "/src/a.ts"]])
        );
        let own = engine
            .call_with(
                "job.mjs",
                "ownProto",
                vec![CallArg::Json(
                    serde_json::json!({ "__proto__": { "x": 1 } }),
                )],
                None,
            )
            .await
            .unwrap();
        assert_eq!(own, serde_json::json!(true));
    }
}
