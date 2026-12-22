use std::ops::RangeInclusive;

use foreman_protocol::{is_hex_len, is_sha256_hex};
use serde_json::{Map, Value};

use super::{ScenarioFinding, json_pointer, push_finding};

struct Field {
    name: &'static str,
    rule: Rule,
    required: bool,
}

const fn required(name: &'static str, rule: Rule) -> Field {
    Field {
        name,
        rule,
        required: true,
    }
}

const fn optional(name: &'static str, rule: Rule) -> Field {
    Field {
        name,
        rule,
        required: false,
    }
}

enum Rule {
    Object(&'static [Field]),
    List(&'static List),
    Text,
    Check(fn(&Value) -> bool, &'static str, &'static str),
    Pattern(fn(&str) -> bool, &'static str),
}

struct List {
    item: Rule,
    type_message: &'static str,
    size: Option<(RangeInclusive<usize>, &'static str, &'static str)>,
}

const fn list_of(fields: &'static [Field]) -> List {
    List {
        item: Rule::Object(fields),
        type_message: "Expected an array.",
        size: None,
    }
}

const TEXT_LIST: Rule = Rule::List(&List {
    item: Rule::Check(
        non_blank,
        "invalid_value",
        "Expected a non-empty, non-blank string.",
    ),
    type_message: "Expected an array of strings.",
    size: Some((
        1..=usize::MAX,
        "min_items",
        "Expected at least one text item.",
    )),
});

const ACCEPTANCE: &[Field] = &[
    required("details", TEXT_LIST),
    required(
        "accepted_differences",
        Rule::List(&list_of(&[
            required("id", Rule::Text),
            required("reason", Rule::Text),
            optional(
                "owner",
                Rule::Pattern(is_issue_owner, "owner must match '#<positive integer>'."),
            ),
        ])),
    ),
    optional(
        "data_bound",
        Rule::List(&list_of(&[
            required("id", Rule::Text),
            required("where", Rule::Text),
            required(
                "kind",
                Rule::Check(
                    |v| {
                        matches!(
                            v.as_str(),
                            Some(
                                "tint"
                                    | "unknown_value"
                                    | "number"
                                    | "date"
                                    | "seeded_text"
                                    | "count"
                            )
                        )
                    },
                    "invalid_enum",
                    "Invalid data_bound.kind value.",
                ),
            ),
            optional("values", TEXT_LIST),
        ])),
    ),
    optional(
        "collections",
        Rule::List(&list_of(&[
            required("id", Rule::Text),
            required("where", Rule::Text),
            required("record", Rule::Text),
            required("source", Rule::Text),
            required("measurement", Rule::Text),
            optional(
                "ordered",
                Rule::Check(
                    Value::is_boolean,
                    "invalid_type",
                    "ordered must be a boolean.",
                ),
            ),
            optional(
                "expected",
                Rule::Object(&[
                    required(
                        "digest",
                        Rule::Pattern(
                            is_sha256_hex,
                            "expected.digest must be 64-character lowercase hex.",
                        ),
                    ),
                    required(
                        "members",
                        Rule::List(&List {
                            item: Rule::Check(
                                Value::is_string,
                                "invalid_type",
                                "Expected a string.",
                            ),
                            type_message: "expected.members must be an array of strings.",
                            size: Some((
                                0..=64,
                                "max_items",
                                "expected.members supports at most 64 items.",
                            )),
                        }),
                    ),
                ]),
            ),
        ])),
    ),
];

const REFERENCE: &[Field] = &[
    required(
        "kind",
        Rule::Check(
            |v| {
                matches!(
                    v.as_str(),
                    Some("approved_design" | "accepted_regression_baseline")
                )
            },
            "invalid_enum",
            "reference.kind must be 'approved_design' or 'accepted_regression_baseline'.",
        ),
    ),
    required("revision", Rule::Text),
    required(
        "sha256",
        Rule::Pattern(
            is_sha256_hex,
            "reference.sha256 must be 64-character lowercase hex.",
        ),
    ),
    optional("path", Rule::Text),
    optional(
        "scope",
        Rule::Check(
            |v| v.as_str() == Some("viewport"),
            "invalid_enum",
            "reference.scope must be 'viewport'.",
        ),
    ),
    optional(
        "unavailable",
        Rule::Check(
            |v| v.as_bool() == Some(true),
            "invalid_const",
            "reference.unavailable must be true.",
        ),
    ),
    optional("reason", Rule::Text),
];

const DECLARATION: &[Field] = &[
    required(
        "version",
        Rule::Check(
            |v| v.as_i64() == Some(1),
            "invalid_const",
            "version must be 1.",
        ),
    ),
    optional(
        "issue",
        Rule::Check(
            positive_integer,
            "invalid_value",
            "issue must be an integer >= 1.",
        ),
    ),
    required(
        "repository",
        Rule::Pattern(is_repository, "repository must match '<owner>/<repo>'."),
    ),
    required(
        "implementation",
        Rule::Object(&[required(
            "commit",
            Rule::Pattern(
                |s| is_hex_len(s, 40),
                "implementation.commit must be a 40-character lowercase hex SHA.",
            ),
        )]),
    ),
    required("reference", Rule::Object(REFERENCE)),
    required(
        "state",
        Rule::Object(&[required("scenario", Rule::Text), required("id", Rule::Text)]),
    ),
    optional(
        "viewport",
        Rule::Object(&[
            required(
                "width",
                Rule::Check(
                    positive_integer,
                    "invalid_value",
                    "viewport.width must be an integer >= 1.",
                ),
            ),
            required(
                "height",
                Rule::Check(
                    positive_integer,
                    "invalid_value",
                    "viewport.height must be an integer >= 1.",
                ),
            ),
            required(
                "scale",
                Rule::Check(
                    |v| v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0),
                    "invalid_value",
                    "viewport.scale must be a number > 0.",
                ),
            ),
        ]),
    ),
    optional(
        "native",
        Rule::Object(&[
            required(
                "platform",
                Rule::Check(
                    |v| matches!(v.as_str(), Some("ios" | "android")),
                    "invalid_enum",
                    "native.platform must be 'ios' or 'android'.",
                ),
            ),
            required("device_profile", Rule::Text),
            required("os_version", Rule::Text),
        ]),
    ),
    required("fixture", Rule::Object(&[required("identity", Rule::Text)])),
    required(
        "recipe",
        Rule::Object(&[
            required(
                "reference",
                Rule::Pattern(
                    is_recipe_reference,
                    "recipe.reference must match '<dir>#<check-id>'.",
                ),
            ),
            required(
                "revision",
                Rule::Pattern(
                    |s| s == "declaration" || is_hex_len(s, 40),
                    "recipe.revision must be a 40-char lowercase SHA or 'declaration'.",
                ),
            ),
        ]),
    ),
    required("acceptance", Rule::Object(ACCEPTANCE)),
    optional(
        "evaluator",
        Rule::Object(&[
            required(
                "key_digest",
                Rule::Pattern(
                    is_sha256_hex,
                    "evaluator.key_digest must be 64-character lowercase hex.",
                ),
            ),
            required("key_ref", Rule::Text),
        ]),
    ),
];

impl Rule {
    fn validate(&self, value: &Value, path: &str, out: &mut Vec<ScenarioFinding>) {
        match self {
            Self::Object(fields) => match value.as_object() {
                Some(object) => validate_object(object, fields, path, out),
                None => push_finding(out, "invalid_type", path, "Expected an object."),
            },
            Self::List(list) => list.validate(value, path, out),
            Self::Text if !non_blank(value) => {
                let name = path.rsplit('/').next().unwrap_or_default();
                push_finding(
                    out,
                    "invalid_value",
                    path,
                    format!("{name} must be a non-empty, non-blank string."),
                );
            }
            Self::Check(predicate, code, message) if !predicate(value) => {
                push_finding(out, code, path, *message);
            }
            Self::Pattern(predicate, message) if !value.as_str().is_some_and(predicate) => {
                push_finding(out, "invalid_pattern", path, *message);
            }
            _ => {}
        }
    }
}

impl List {
    fn validate(&self, value: &Value, path: &str, out: &mut Vec<ScenarioFinding>) {
        let Some(items) = value.as_array() else {
            push_finding(out, "invalid_type", path, self.type_message);
            return;
        };
        if let Some((range, code, message)) = &self.size
            && !range.contains(&items.len())
        {
            push_finding(out, code, path, *message);
        }
        for (index, item) in items.iter().enumerate() {
            self.item.validate(item, &format!("{path}/{index}"), out);
        }
    }
}

fn validate_object(
    object: &Map<String, Value>,
    fields: &[Field],
    path: &str,
    out: &mut Vec<ScenarioFinding>,
) {
    for field in fields {
        let at = json_pointer(path, field.name);
        match object.get(field.name) {
            Some(value) => field.rule.validate(value, &at, out),
            None if field.required => push_finding(
                out,
                "missing_field",
                &at,
                format!("Missing required field {:?}.", field.name),
            ),
            None => {}
        }
    }
    for key in object
        .keys()
        .filter(|key| !fields.iter().any(|field| field.name == *key))
    {
        push_finding(
            out,
            "unknown_field",
            &json_pointer(path, key),
            format!("Unexpected field {key:?} is not allowed."),
        );
    }
}

pub(super) fn validate(declaration: &Value, out: &mut Vec<ScenarioFinding>) {
    let Some(root) = declaration.as_object() else {
        push_finding(
            out,
            "invalid_type",
            "",
            "Declaration root must be a JSON object.",
        );
        return;
    };
    validate_object(root, DECLARATION, "", out);
    if !root.contains_key("viewport") && !root.contains_key("native") {
        push_finding(
            out,
            "anyOf",
            "",
            "Provide at least one of viewport or native.",
        );
    }
    if let Some(reference) = root.get("reference").and_then(Value::as_object) {
        validate_reference_branch(reference, declaration, out);
    }
}

fn validate_reference_branch(
    reference: &Map<String, Value>,
    declaration: &Value,
    out: &mut Vec<ScenarioFinding>,
) {
    let fields = ["path", "unavailable", "reason"].map(|key| reference.contains_key(key));
    if !matches!(fields, [true, false, false] | [false, true, true]) {
        push_finding(
            out,
            "oneOf",
            "/reference",
            "Provide either reference.path or unavailable: true with reason, exclusively.",
        );
    }
    if reference.get("kind").and_then(Value::as_str) == Some("accepted_regression_baseline")
        && declaration
            .pointer("/acceptance/accepted_differences")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        push_finding(
            out,
            "min_items",
            "/acceptance/accepted_differences",
            "accepted_regression_baseline requires at least one accepted_differences entry.",
        );
    }
}

fn non_blank(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn positive_integer(value: &Value) -> bool {
    value.as_i64().is_some_and(|n| n > 0)
}

fn is_repository(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    owner
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !repo.is_empty()
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_recipe_reference(value: &str) -> bool {
    let Some((dir, check)) = value.split_once('#') else {
        return false;
    };
    !dir.split('/').any(|seg| matches!(seg, "" | "." | ".."))
        && !dir.bytes().any(|b| b.is_ascii_whitespace() || b == b'\\')
        && check.split('-').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_issue_owner(value: &str) -> bool {
    matches!(value.as_bytes(), [b'#', b'1'..=b'9', digits @ ..] if digits.iter().all(u8::is_ascii_digit))
}
