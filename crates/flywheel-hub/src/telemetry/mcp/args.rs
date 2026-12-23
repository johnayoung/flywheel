use serde_json::{Map, Value};

const EXPLAINS_WHAT_IS_MISSING: &[&str] = &[
    super::ASK_TOOL,
    super::SPEC_START_TOOL,
    super::SPEC_ASK_TOOL,
    super::SPEC_DRAFT_TOOL,
];

const ALSO_TAKEN: &[(&str, &str)] = &[(super::ASK_TOOL, "question")];

pub(super) fn problem(tools: &[Value], tool: &str, args: &Value) -> Option<String> {
    let schema = &tools.iter().find(|t| t["name"] == tool)?["inputSchema"];
    let none = Value::Object(Map::new());
    let args = if args.is_null() { &none } else { args };
    let check = Check {
        tool,
        missing: !EXPLAINS_WHAT_IS_MISSING.contains(&tool),
    };
    check
        .value("", schema, args)
        .map(|why| format!("{why}. Nothing was done: call {tool} again with the names it takes."))
}

struct Check<'a> {
    tool: &'a str,
    missing: bool,
}

impl Check<'_> {
    fn place(&self, at: &str) -> String {
        if at.is_empty() {
            self.tool.to_owned()
        } else {
            format!("{} {at}", self.tool)
        }
    }

    fn value(&self, at: &str, schema: &Value, value: &Value) -> Option<String> {
        if let Some(shapes) = schema["anyOf"].as_array() {
            let shape = shapes.iter().find(|s| fits(s, value))?;
            return self.value(at, shape, value);
        }
        match schema["type"].as_str()? {
            "object" => match value.as_object() {
                Some(given) => self.object(at, schema, given),
                None => Some(format!(
                    "{} takes an object of named arguments: {}",
                    self.place(at),
                    taken(schema)
                )),
            },
            "array" => match value.as_array() {
                Some(items) => items.iter().enumerate().find_map(|(i, item)| {
                    self.value(&format!("{at}[{i}]"), &schema["items"], item)
                }),
                None => Some(format!("{} must be a list", self.place(at))),
            },
            "string" if !value.is_string() => Some(format!("{} must be text", self.place(at))),
            _ => None,
        }
    }

    fn object(&self, at: &str, schema: &Value, given: &Map<String, Value>) -> Option<String> {
        let known = schema["properties"].as_object()?;
        let alias = |key: &str| at.is_empty() && ALSO_TAKEN.contains(&(self.tool, key));
        let unknown: Vec<&str> = given
            .keys()
            .map(String::as_str)
            .filter(|key| !known.contains_key(*key) && !alias(key))
            .collect();
        let missing: Vec<&str> = required(schema)
            .filter(|key| self.missing && given.get(*key).is_none_or(Value::is_null))
            .collect();
        if !unknown.is_empty() || !missing.is_empty() {
            let mut said = self.place(at);
            if !unknown.is_empty() {
                said.push_str(&format!(" does not take {}", quoted(&unknown)));
            }
            if !missing.is_empty() {
                let joint = if unknown.is_empty() { "" } else { " and" };
                said.push_str(&format!("{joint} needs {}", quoted(&missing)));
            }
            return Some(format!("{said}. It takes: {}", taken(schema)));
        }
        given
            .iter()
            .filter(|(_, value)| !value.is_null())
            .find_map(|(key, value)| {
                let at = if at.is_empty() {
                    key.clone()
                } else {
                    format!("{at}.{key}")
                };
                self.value(&at, known.get(key)?, value)
            })
    }
}

fn fits(shape: &Value, value: &Value) -> bool {
    match shape["type"].as_str() {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("string") => value.is_string(),
        Some("integer") => value.is_i64() || value.is_u64(),
        _ => false,
    }
}

fn required(schema: &Value) -> impl Iterator<Item = &str> {
    schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn quoted(names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("{n:?}")).collect();
    names.join(", ")
}

fn taken(schema: &Value) -> String {
    let needed: Vec<&str> = required(schema).collect();
    let Some(known) = schema["properties"].as_object().filter(|p| !p.is_empty()) else {
        return "no arguments".to_owned();
    };
    let mut names: Vec<String> = needed.iter().map(|n| format!("{n} (required)")).collect();
    names.extend(
        known
            .keys()
            .filter(|k| !needed.contains(&k.as_str()))
            .cloned(),
    );
    names.join(", ")
}
