use std::fs;
use std::io::{self, Read};
use std::path::Path;

use runvil::Prompt;
use serde_json::{Map, Value};

use crate::cli::InputArg;
use crate::diagnostics::{Diagnostic, EXIT_USAGE_OR_CHECK, SourceSpan, read_line_from_str};

const ABOVE_INTEGERS: f64 = 9_223_372_036_854_775_808.0;

pub fn resolve_args(
    prompt: &Prompt,
    input: Option<&InputArg>,
    validate_when_omitted: bool,
    stdin_override: Option<&str>,
) -> Result<String, Diagnostic> {
    let schema = prompt.frontmatter().args().as_json();
    match input {
        None => {
            let empty = Value::Object(Map::new());
            if validate_when_omitted {
                validate_object(schema, &empty, false)?;
            }
            Ok(String::from("{}"))
        }
        Some(InputArg::Inline(text)) => {
            if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) {
                let value = Value::Object(object);
                validate_object(schema, &value, false)?;
                return Ok(value.to_string());
            }
            let field = select_input_field(schema);
            let mut object = Map::new();
            object.insert(field, Value::String(text.clone()));
            let value = Value::Object(object);
            validate_object(schema, &value, true)?;
            Ok(value.to_string())
        }
        Some(InputArg::File(path)) => {
            let raw = read_utf8_file(path)?;
            let parsed = parse_json_object(&raw, &path.to_string_lossy())?;
            validate_object(schema, &parsed, false)?;
            Ok(parsed.to_string())
        }
        Some(InputArg::Stdin) => {
            let raw = match stdin_override {
                Some(text) => text.to_owned(),
                None => read_stdin()?,
            };
            let parsed = parse_json_object(&raw, "<stdin>")?;
            validate_object(schema, &parsed, false)?;
            Ok(parsed.to_string())
        }
    }
}

fn read_utf8_file(path: &Path) -> Result<String, Diagnostic> {
    fs::read_to_string(path).map_err(|error| {
        let (code, fix) = match error.kind() {
            io::ErrorKind::NotFound => (
                "cli.file_not_found",
                format!(
                    "Verify the `--input-file` path {path:?} exists, or pass `--input-file -` to read JSON from stdin."
                ),
            ),
            io::ErrorKind::InvalidData => (
                "cli.invalid_utf8",
                format!("Convert {path:?} to valid UTF-8 encoded JSON."),
            ),
            _ => (
                "cli.io_error",
                format!("Verify read permissions on input file {path:?}."),
            ),
        };
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            code,
            format!("cannot read input file {path:?}: {error}"),
            fix,
        )
        .with_fact("path", Value::from(path.to_string_lossy().into_owned()))
    })
}

fn read_stdin() -> Result<String, Diagnostic> {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).map_err(|error| {
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.io_error",
            format!("cannot read JSON from stdin: {error}"),
            "Pipe UTF-8 JSON to stdin when using `--input-file -`.",
        )
    })?;
    String::from_utf8(bytes).map_err(|error| {
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.invalid_utf8",
            format!("stdin is not valid UTF-8: {error}"),
            "Encode the JSON piped to `--input-file -` as valid UTF-8.",
        )
    })
}

fn parse_json_object(raw: &str, source_name: &str) -> Result<Value, Diagnostic> {
    let parsed = serde_json::from_str::<Value>(raw).map_err(|error| {
        let line = u32::try_from(error.line()).unwrap_or(1).max(1);
        let column = u32::try_from(error.column()).unwrap_or(1).max(1);
        let source_line = read_line_from_str(raw, line);
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.invalid_json",
            format!("invalid JSON in {source_name}: {error}"),
            format!(
                "Fix the JSON syntax error in {source_name} at line {line}, column {column} and re-run."
            ),
        )
        .with_span(SourceSpan {
            file: source_name.to_owned(),
            line,
            column,
            end_line: None,
            end_column: None,
            source_line,
            label: Some(String::from("JSON syntax error")),
        })
        .with_fact("path", Value::from(source_name))
    })?;

    if !parsed.is_object() {
        return Err(Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.invalid_args",
            format!(
                "prompt arguments in {source_name} must be a JSON object, got {}",
                json_kind(&parsed)
            ),
            "Wrap the input in a JSON object matching the prompt's `args:` schema, such as `{\"text\": \"...\"}`.",
        )
        .with_fact("path", Value::from(source_name))
        .with_fact("reason", Value::from("not_an_object")));
    }

    Ok(parsed)
}

fn select_input_field(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::from("text");
    };
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();

    let is_string_property = |name: &str| {
        properties
            .get(name)
            .and_then(|node| node.get("type"))
            .and_then(Value::as_str)
            == Some("string")
    };

    if required.len() == 1 && is_string_property(required[0]) {
        return required[0].to_owned();
    }

    if properties.len() == 1
        && let Some((only_name, _)) = properties.iter().next()
        && is_string_property(only_name)
    {
        return only_name.clone();
    }

    if required.is_empty() {
        if is_string_property("text") {
            return String::from("text");
        }
        let string_properties = properties
            .iter()
            .filter(|(_, node)| node.get("type").and_then(Value::as_str) == Some("string"))
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        if string_properties.len() == 1 {
            return string_properties[0].to_owned();
        }
    }

    String::from("text")
}

fn validate_object(
    schema: &Value,
    value: &Value,
    from_inline_text: bool,
) -> Result<(), Diagnostic> {
    let mut path = String::new();
    validate_node(schema, value, &mut path).map_err(|mismatch| {
        let fix = if from_inline_text {
            String::from(
                "This prompt's `args:` schema does not match a single plain string; pass a JSON object via `--input '{...}'` or `--input-file <PATH>`.",
            )
        } else {
            String::from(
                "Update the JSON arguments to match the prompt's `args:` schema (`--input '{...}'` or `--input-file <PATH>`).",
            )
        };
        let mut diag = Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.invalid_args",
            format!("argument `{}` {}", mismatch.name, mismatch.detail),
            fix,
        )
        .with_fact("reason", Value::from(mismatch.reason));
        if !mismatch.name.is_empty() {
            diag = diag.with_fact("name", Value::from(mismatch.name));
        }
        diag
    })
}

struct Mismatch {
    reason: &'static str,
    name: String,
    detail: String,
}

fn validate_node(schema: &Value, value: &Value, path: &mut String) -> Result<(), Mismatch> {
    let Some(kind) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    match kind {
        "string" => {
            let Some(text) = value.as_str() else {
                return Err(wrong_type(path, "a string", value));
            };
            if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
                let allowed = choices.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                if !allowed.contains(&text) {
                    let formatted = allowed
                        .iter()
                        .map(|choice| format!("{choice:?}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(Mismatch {
                        reason: "enum",
                        name: path.clone(),
                        detail: format!("must be one of {formatted}, got {text:?}"),
                    });
                }
            }
            Ok(())
        }
        "boolean" => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err(wrong_type(path, "a boolean", value))
            }
        }
        "number" => {
            if value.is_number() {
                Ok(())
            } else {
                Err(wrong_type(path, "a number", value))
            }
        }
        "integer" => {
            let integer = whole_i64(value).map_err(|detail| Mismatch {
                reason: "type",
                name: path.clone(),
                detail,
            })?;
            if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
                let allowed = choices.iter().filter_map(Value::as_i64).collect::<Vec<_>>();
                if !allowed.contains(&integer) {
                    let formatted = allowed
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(Mismatch {
                        reason: "enum",
                        name: path.clone(),
                        detail: format!("must be one of {formatted}, got {integer}"),
                    });
                }
            }
            Ok(())
        }
        "array" => {
            let Some(items) = value.as_array() else {
                return Err(wrong_type(path, "an array", value));
            };
            let Some(item_schema) = schema.get("items") else {
                return Ok(());
            };
            let prev = path.len();
            for (idx, item) in items.iter().enumerate() {
                path.push_str(&format!("[{idx}]"));
                validate_node(item_schema, item, path)?;
                path.truncate(prev);
            }
            Ok(())
        }
        "object" => {
            let Some(fields) = value.as_object() else {
                return Err(wrong_type(path, "an object", value));
            };
            validate_object_fields(schema, fields, path)
        }
        _ => Ok(()),
    }
}

fn validate_object_fields(
    schema: &Value,
    fields: &Map<String, Value>,
    path: &mut String,
) -> Result<(), Mismatch> {
    let properties = schema.get("properties").and_then(Value::as_object);
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let allow_additional = schema
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let prev = path.len();
    if let Some(properties) = properties {
        for (field, field_schema) in properties {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(field);

            let is_required = required.contains(&field.as_str());
            let has_default = field_schema.get("default").is_some();

            match fields.get(field) {
                Some(Value::Null) if !is_required => {}
                Some(Value::Null) => {
                    return Err(Mismatch {
                        reason: "required",
                        name: path.clone(),
                        detail: String::from("is required, got null"),
                    });
                }
                Some(value) => validate_node(field_schema, value, path)?,
                None if is_required && !has_default => {
                    return Err(Mismatch {
                        reason: "required",
                        name: path.clone(),
                        detail: String::from("is required"),
                    });
                }
                None => {}
            }

            path.truncate(prev);
        }
    }

    if !allow_additional {
        for key in fields.keys() {
            let declared = properties.is_some_and(|props| props.contains_key(key));
            if !declared {
                let full_name = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                let declared_names = properties
                    .map(|props| {
                        props
                            .keys()
                            .map(|name| format!("`{name}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let suffix = if declared_names.is_empty() {
                    String::from("no fields are declared")
                } else {
                    format!("declared fields are {declared_names}")
                };
                return Err(Mismatch {
                    reason: "undeclared",
                    name: full_name,
                    detail: format!("is not declared; {suffix}"),
                });
            }
        }
    }

    Ok(())
}

fn wrong_type(path: &str, expected: &str, value: &Value) -> Mismatch {
    Mismatch {
        reason: "type",
        name: path.to_owned(),
        detail: format!("must be {expected}, got {}", json_kind(value)),
    }
}

fn whole_i64(value: &Value) -> Result<i64, String> {
    let Some(number) = value.as_number() else {
        return Err(format!("must be an integer, got {}", json_kind(value)));
    };
    if let Some(integer) = number.as_i64() {
        return Ok(integer);
    }
    match number.as_f64() {
        Some(float) if float.fract() != 0.0 => Err(String::from("must be an integer, got number")),
        Some(float) if !number.is_u64() && float.abs() < ABOVE_INTEGERS => Ok(float as i64),
        _ => Err(format!(
            "must be an integer that fits in 64 bits, got {number}"
        )),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use runvil::Host;
    use runvil::harness::FindTextPrompt;

    use super::*;

    #[test]
    fn maps_inline_text_and_json_objects_against_schema() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n    depth: { type: string, default: quick }\n  required: [company]\n---\n\n## Run\n\n```lua\nreturn args.company\n```\n",
        );

        let plain = resolve_args(
            &prompt,
            Some(&InputArg::Inline(String::from("Alphabet Inc."))),
            true,
            None,
        )
        .unwrap();
        assert_eq!(plain, r#"{"company":"Alphabet Inc."}"#);

        let json_inline = resolve_args(
            &prompt,
            Some(&InputArg::Inline(String::from(
                r#"{"company":"Alphabet Inc.","depth":"deep"}"#,
            ))),
            true,
            None,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json_inline).unwrap(),
            serde_json::json!({"company": "Alphabet Inc.", "depth": "deep"})
        );
    }

    #[test]
    fn parses_stdin_json_and_reports_syntax_line_column() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn args.text\n```\n",
        );

        let ok = resolve_args(
            &prompt,
            Some(&InputArg::Stdin),
            true,
            Some(r#"{"text":"from stdin"}"#),
        )
        .unwrap();
        assert_eq!(ok, r#"{"text":"from stdin"}"#);

        let err = resolve_args(
            &prompt,
            Some(&InputArg::Stdin),
            true,
            Some("{\n  \"text\": \n}"),
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), EXIT_USAGE_OR_CHECK);
        assert_eq!(err.code(), "cli.invalid_json");
        let span = err.span().unwrap();
        assert_eq!(span.file, "<stdin>");
        assert_eq!(span.line, 3);
    }

    #[test]
    fn check_mode_skips_omitted_args_validation_while_run_enforces_required() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n  required: [company]\n---\n\n## Run\n\n```lua\nreturn args.company\n```\n",
        );

        assert_eq!(resolve_args(&prompt, None, false, None).unwrap(), "{}");

        let err = resolve_args(&prompt, None, true, None).unwrap_err();
        assert_eq!(err.code(), "cli.invalid_args");
        assert_eq!(err.message(), "argument `company` is required");
    }

    fn parse_prompt(source: &str) -> std::sync::Arc<Prompt> {
        let host = Host::builder(FindTextPrompt::new("test.md", source)).build();
        host.parse("test.md").unwrap()
    }
}
