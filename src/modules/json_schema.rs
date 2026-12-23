//! JSON Schema validation (a practical subset of draft-07).
//!
//! Two scalar functions:
//!
//! * `json_schema_valid(doc, schema)` -> `1` when `doc` validates against
//!   `schema`, `0` otherwise.
//! * `json_schema_errors(doc, schema)` -> a JSON array of error objects, each
//!   shaped `{"path": "/a/0", "keyword": "type", "message": "..."}`. The array
//!   is empty (`[]`) when the document is valid.
//!
//! Both arguments are JSON text. Malformed JSON, NULL and non-text arguments
//! yield NULL instead of an error, matching the other JSON modules.
//!
//! Supported keywords: `type` (string, number, integer, boolean, object,
//! array, null), `enum`, `const`, `minimum`, `maximum`, `exclusiveMinimum`,
//! `exclusiveMaximum`, `multipleOf`, `minLength`, `maxLength`, `pattern`,
//! `items` (schema or array of schemas), `minItems`, `maxItems`,
//! `uniqueItems`, `contains`, `properties`, `required`,
//! `additionalProperties` (bool or schema), `minProperties`, `maxProperties`,
//! `patternProperties`, `propertyNames`, `anyOf`, `allOf`, `oneOf`, `not`,
//! `if`/`then`/`else`, `$ref` (local `#/definitions/...`, `#/$defs/...` or
//! `#` only), and the `definitions`/`$defs` containers.
//!
//! **Unsupported keywords are ignored, never reported as errors** (for
//! example `format`, `title`, `description`, `default`, `examples`,
//! `dependencies`, `additionalItems`, `minContains`, `exclusiveMinimum` as a
//! boolean, or remote `$ref` targets). Unknown `type` names likewise match
//! anything.
//!
//! Guards against hostile input: parsing inherits serde_json's nesting
//! limit; validation stops at [`MAX_DEPTH`] levels of schema recursion, at
//! [`MAX_STEPS`] validation steps and at [`MAX_ERRORS`] collected errors, so a
//! pathological schema cannot hang the connection or exhaust memory.

use crate::util::flags;
use regex::Regex;
use rusqlite::{functions::Context, Connection, Result};
use serde_json::{json, Map, Value};

/// Maximum schema recursion depth during validation.
const MAX_DEPTH: usize = 64;
/// Maximum number of reported errors (the array is truncated beyond this).
const MAX_ERRORS: usize = 1000;
/// Maximum validation steps, a guard against exponential combinator blow-up.
const MAX_STEPS: usize = 1_000_000;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("json_schema_valid", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(schema)) => match run(doc, schema) {
                Some(errors) => Some(i64::from(errors.is_empty())),
                None => None,
            },
            _ => None,
        })
    })?;
    db.create_scalar_function("json_schema_errors", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(schema)) => run(doc, schema).map(format_errors),
            _ => None,
        })
    })?;
    Ok(())
}

/// Reads a TEXT argument by reference, turning NULL or non-text values into
/// `None` (no copy is made).
fn text<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a str> {
    ctx.get_raw(i).as_str_or_null().ok().flatten()
}

// ---------------------------------------------------------------------------
// Errors and validation state
// ---------------------------------------------------------------------------

struct SchemaError {
    path: String,
    keyword: &'static str,
    message: String,
}

/// Shared state of one validation run.
struct Cx<'a> {
    /// Root schema, used to resolve local `$ref`s.
    root: &'a Value,
    errors: Vec<SchemaError>,
    steps: usize,
    budget_reported: bool,
}

impl Cx<'_> {
    fn push(&mut self, path: &str, keyword: &'static str, message: impl Into<String>) {
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(SchemaError {
                path: path.to_string(),
                keyword,
                message: message.into(),
            });
        }
    }

    /// Consumes one step; false once the step budget is exhausted.
    fn tick(&mut self) -> bool {
        self.steps += 1;
        if self.steps <= MAX_STEPS {
            return true;
        }
        if !self.budget_reported {
            self.budget_reported = true;
            self.push("", "$budget", "validation step budget exceeded");
        }
        false
    }
}

/// Validates and returns the collected errors, or `None` for malformed JSON.
fn run(doc: &str, schema: &str) -> Option<Vec<SchemaError>> {
    let instance: Value = serde_json::from_str(doc).ok()?;
    let schema: Value = serde_json::from_str(schema).ok()?;
    let mut cx = Cx {
        root: &schema,
        errors: Vec::new(),
        steps: 0,
        budget_reported: false,
    };
    validate(&instance, &schema, "", 0, &mut cx);
    Some(cx.errors)
}

fn format_errors(errors: Vec<SchemaError>) -> String {
    let array: Vec<Value> = errors
        .into_iter()
        .map(|e| json!({"path": e.path, "keyword": e.keyword, "message": e.message}))
        .collect();
    Value::Array(array).to_string()
}

// ---------------------------------------------------------------------------
// Core validation
// ---------------------------------------------------------------------------

fn validate<'a>(instance: &Value, schema: &'a Value, path: &str, depth: usize, cx: &mut Cx<'a>) {
    if depth > MAX_DEPTH {
        cx.push(path, "$depth", "maximum schema nesting depth exceeded");
        return;
    }
    if !cx.tick() {
        return;
    }
    match schema {
        // Boolean schemas: true accepts everything, false accepts nothing.
        Value::Bool(true) => {}
        Value::Bool(false) => cx.push(path, "false", "boolean schema false matches nothing"),
        Value::Object(obj) => validate_object(instance, obj, path, depth, cx),
        // A non-object, non-boolean schema is invalid; treat it as empty.
        _ => {}
    }
}

/// Runs a subschema only to learn whether it matches, discarding its errors
/// (used by `anyOf`, `oneOf`, `not`, `contains` and `if`).
fn probe<'a>(
    instance: &Value,
    schema: &'a Value,
    path: &str,
    depth: usize,
    cx: &mut Cx<'a>,
) -> bool {
    let saved = std::mem::take(&mut cx.errors);
    validate(instance, schema, path, depth, cx);
    let matches = cx.errors.is_empty();
    cx.errors = saved;
    matches
}

fn validate_object<'a>(
    instance: &Value,
    obj: &'a Map<String, Value>,
    path: &str,
    depth: usize,
    cx: &mut Cx<'a>,
) {
    // draft-07: when `$ref` is present, sibling keywords are ignored.
    if let Some(Value::String(reference)) = obj.get("$ref") {
        if let Some(target) = resolve_ref(cx.root, reference) {
            validate(instance, target, path, depth + 1, cx);
        } else if reference.starts_with('#') {
            cx.push(path, "$ref", format!("unresolved reference '{reference}'"));
        }
        // Remote refs are unsupported and silently ignored.
        return;
    }

    check_type(instance, obj.get("type"), path, cx);
    check_enum_const(instance, obj, path, cx);
    check_numbers(instance, obj, path, cx);
    check_string(instance, obj, path, cx);

    match instance {
        Value::Array(items) => check_array(items, obj, path, depth, cx),
        Value::Object(map) => check_object(map, obj, path, depth, cx),
        _ => {}
    }

    check_combinators(instance, obj, path, depth, cx);
}

// --- type / enum / const ----------------------------------------------------

fn check_type(instance: &Value, schema_type: Option<&Value>, path: &str, cx: &mut Cx<'_>) {
    let Some(schema_type) = schema_type else {
        return;
    };
    let matches = match schema_type {
        Value::String(name) => type_matches(instance, name),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| type_matches(instance, name)),
        // Malformed `type` is ignored.
        _ => true,
    };
    if !matches {
        cx.push(
            path,
            "type",
            format!(
                "expected {}, got {}",
                describe_type(schema_type),
                kind_of(instance)
            ),
        );
    }
}

fn type_matches(instance: &Value, name: &str) -> bool {
    match name {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => match instance {
            Value::Number(n) => {
                n.as_i64().is_some()
                    || n.as_u64().is_some()
                    || n.as_f64()
                        .map_or(false, |f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        // Unknown type names never reject a value.
        _ => true,
    }
}

fn describe_type(schema_type: &Value) -> String {
    match schema_type {
        Value::String(name) => name.clone(),
        Value::Array(names) => names
            .iter()
            .map(|v| match v {
                Value::String(name) => name.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join("|"),
        other => other.to_string(),
    }
}

fn kind_of(instance: &Value) -> &'static str {
    match instance {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_enum_const(instance: &Value, obj: &Map<String, Value>, path: &str, cx: &mut Cx<'_>) {
    if let Some(Value::Array(options)) = obj.get("enum") {
        if !options.iter().any(|option| json_equal(option, instance)) {
            cx.push(path, "enum", "value is not one of the allowed values");
        }
    }
    if let Some(expected) = obj.get("const") {
        if !json_equal(expected, instance) {
            cx.push(path, "const", "value does not equal the constant");
        }
    }
}

// --- numbers ---------------------------------------------------------------

fn check_numbers(instance: &Value, obj: &Map<String, Value>, path: &str, cx: &mut Cx<'_>) {
    let Some(value) = instance.as_f64() else {
        return;
    };
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
        if value < min {
            cx.push(path, "minimum", format!("{value} is less than {min}"));
        }
    }
    if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
        if value > max {
            cx.push(path, "maximum", format!("{value} is greater than {max}"));
        }
    }
    // draft-07: exclusiveMinimum/exclusiveMaximum are numbers. The boolean
    // (draft-04) form is unsupported and ignored.
    if let Some(min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
        if value <= min {
            cx.push(
                path,
                "exclusiveMinimum",
                format!("{value} is not greater than {min}"),
            );
        }
    }
    if let Some(max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
        if value >= max {
            cx.push(
                path,
                "exclusiveMaximum",
                format!("{value} is not less than {max}"),
            );
        }
    }
    if let Some(divisor) = obj.get("multipleOf").and_then(Value::as_f64) {
        if divisor > 0.0 && !is_multiple_of(value, divisor) {
            cx.push(
                path,
                "multipleOf",
                format!("{value} is not a multiple of {divisor}"),
            );
        }
    }
}

/// Floating-point tolerant `value % divisor == 0`.
fn is_multiple_of(value: f64, divisor: f64) -> bool {
    let quotient = value / divisor;
    if !quotient.is_finite() {
        return false;
    }
    let nearest = quotient.round();
    (quotient - nearest).abs() <= 1e-9 * nearest.abs().max(1.0)
}

// --- strings ---------------------------------------------------------------

fn check_string(instance: &Value, obj: &Map<String, Value>, path: &str, cx: &mut Cx<'_>) {
    let Value::String(text) = instance else {
        return;
    };
    let len = text.chars().count();
    if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
        if (len as u64) < min {
            cx.push(
                path,
                "minLength",
                format!("string length {len} is less than {min}"),
            );
        }
    }
    if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
        if (len as u64) > max {
            cx.push(
                path,
                "maxLength",
                format!("string length {len} is greater than {max}"),
            );
        }
    }
    if let Some(pattern) = obj.get("pattern").and_then(Value::as_str) {
        // An invalid regular expression in the schema is ignored, like any
        // other unsupported construct.
        if let Ok(regex) = Regex::new(pattern) {
            if !regex.is_match(text) {
                cx.push(
                    path,
                    "pattern",
                    format!("string does not match pattern '{pattern}'"),
                );
            }
        }
    }
}

// --- arrays ----------------------------------------------------------------

fn check_array<'a>(
    items: &[Value],
    obj: &'a Map<String, Value>,
    path: &str,
    depth: usize,
    cx: &mut Cx<'a>,
) {
    if let Some(item_schema) = obj.get("items") {
        match item_schema {
            // Positional schemas: extra items are unconstrained (no
            // `additionalItems` support).
            Value::Array(schemas) => {
                for (index, item) in items.iter().enumerate() {
                    if let Some(schema) = schemas.get(index) {
                        validate(item, schema, &child_path(path, index), depth + 1, cx);
                    }
                }
            }
            schema => {
                for (index, item) in items.iter().enumerate() {
                    validate(item, schema, &child_path(path, index), depth + 1, cx);
                }
            }
        }
    }
    if let Some(min) = obj.get("minItems").and_then(Value::as_u64) {
        if (items.len() as u64) < min {
            cx.push(
                path,
                "minItems",
                format!("array has {} items, fewer than {min}", items.len()),
            );
        }
    }
    if let Some(max) = obj.get("maxItems").and_then(Value::as_u64) {
        if (items.len() as u64) > max {
            cx.push(
                path,
                "maxItems",
                format!("array has {} items, more than {max}", items.len()),
            );
        }
    }
    if obj.get("uniqueItems") == Some(&Value::Bool(true)) {
        for (i, a) in items.iter().enumerate() {
            for (j, b) in items.iter().enumerate().skip(i + 1) {
                if json_equal(a, b) {
                    cx.push(
                        path,
                        "uniqueItems",
                        format!("array items {i} and {j} are equal"),
                    );
                    break;
                }
            }
        }
    }
    if let Some(contains) = obj.get("contains") {
        if !items
            .iter()
            .enumerate()
            .any(|(index, item)| probe(item, contains, &child_path(path, index), depth + 1, cx))
        {
            cx.push(path, "contains", "no array item matches the schema");
        }
    }
}

// --- objects ---------------------------------------------------------------

fn check_object<'a>(
    map: &Map<String, Value>,
    obj: &'a Map<String, Value>,
    path: &str,
    depth: usize,
    cx: &mut Cx<'a>,
) {
    let properties = obj.get("properties").and_then(Value::as_object);
    if let Some(properties) = properties {
        for (key, schema) in properties {
            if let Some(value) = map.get(key) {
                validate(value, schema, &child_path(path, key), depth + 1, cx);
            }
        }
    }
    if let Some(Value::Array(required)) = obj.get("required") {
        for name in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(name) {
                cx.push(
                    path,
                    "required",
                    format!("missing required property '{name}'"),
                );
            }
        }
    }
    let pattern_properties = obj.get("patternProperties").and_then(Value::as_object);
    for (key, value) in map {
        let mut matched_pattern = false;
        if let Some(patterns) = pattern_properties {
            for (pattern, schema) in patterns {
                let Ok(regex) = Regex::new(pattern) else {
                    continue;
                };
                if regex.is_match(key) {
                    matched_pattern = true;
                    validate(value, schema, &child_path(path, key), depth + 1, cx);
                }
            }
        }
        let declared = properties.map_or(false, |props| props.contains_key(key));
        if declared || matched_pattern {
            continue;
        }
        match obj.get("additionalProperties") {
            Some(Value::Bool(false)) => cx.push(
                path,
                "additionalProperties",
                format!("additional property '{key}' is not allowed"),
            ),
            Some(Value::Bool(true)) | None => {}
            Some(schema) => validate(value, schema, &child_path(path, key), depth + 1, cx),
        }
    }
    if let Some(schema) = obj.get("propertyNames") {
        for key in map.keys() {
            validate(
                &Value::String(key.clone()),
                schema,
                &child_path(path, key),
                depth + 1,
                cx,
            );
        }
    }
    if let Some(min) = obj.get("minProperties").and_then(Value::as_u64) {
        if (map.len() as u64) < min {
            cx.push(
                path,
                "minProperties",
                format!("object has {} properties, fewer than {min}", map.len()),
            );
        }
    }
    if let Some(max) = obj.get("maxProperties").and_then(Value::as_u64) {
        if (map.len() as u64) > max {
            cx.push(
                path,
                "maxProperties",
                format!("object has {} properties, more than {max}", map.len()),
            );
        }
    }
}

// --- combinators -----------------------------------------------------------

fn check_combinators<'a>(
    instance: &Value,
    obj: &'a Map<String, Value>,
    path: &str,
    depth: usize,
    cx: &mut Cx<'a>,
) {
    if let Some(Value::Array(schemas)) = obj.get("allOf") {
        for schema in schemas {
            validate(instance, schema, path, depth + 1, cx);
        }
    }
    if let Some(Value::Array(schemas)) = obj.get("anyOf") {
        if !schemas
            .iter()
            .any(|schema| probe(instance, schema, path, depth + 1, cx))
        {
            cx.push(path, "anyOf", "no subschema matched");
        }
    }
    if let Some(Value::Array(schemas)) = obj.get("oneOf") {
        let matches = schemas
            .iter()
            .filter(|schema| probe(instance, schema, path, depth + 1, cx))
            .count();
        if matches != 1 {
            cx.push(
                path,
                "oneOf",
                format!("expected exactly one matching subschema, got {matches}"),
            );
        }
    }
    if let Some(schema) = obj.get("not") {
        if probe(instance, schema, path, depth + 1, cx) {
            cx.push(path, "not", "value matches the disallowed schema");
        }
    }
    if let Some(condition) = obj.get("if") {
        if probe(instance, condition, path, depth + 1, cx) {
            if let Some(then_schema) = obj.get("then") {
                validate(instance, then_schema, path, depth + 1, cx);
            }
        } else if let Some(else_schema) = obj.get("else") {
            validate(instance, else_schema, path, depth + 1, cx);
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolves a local JSON pointer reference (`#`, `#/definitions/x`, ...)
/// against the root schema. Remote references and plain-name anchors are not
/// resolved.
fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    if !pointer.starts_with('/') {
        return None;
    }
    root.pointer(pointer)
}

/// Appends one pointer token to `base`, escaping `~` and `/`.
fn child_path(base: &str, token: impl std::fmt::Display) -> String {
    let token = token.to_string();
    let mut out = String::with_capacity(base.len() + token.len() + 2);
    out.push_str(base);
    out.push('/');
    for ch in token.chars() {
        match ch {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            _ => out.push(ch),
        }
    }
    out
}

/// Structural equality that treats `1` and `1.0` as the same number, as JSON
/// Schema equality does (serde_json's `PartialEq` distinguishes them).
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| y.get(key).map_or(false, |other| json_equal(value, other)))
        }
        _ => a == b,
    }
}
