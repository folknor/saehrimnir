//! Boolean filter trees shared by JMAP query methods.

use serde_json::{Value, json};

pub(crate) enum Filter<T> {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Vec<Self>),
    Condition(T),
}

impl<T> Filter<T> {
    pub(crate) fn parse(
        raw: Option<&Value>,
        condition: impl Fn(&str, &Value) -> Result<T, Value>,
    ) -> Result<Self, Value> {
        match raw {
            None | Some(Value::Null) => Ok(Self::And(Vec::new())),
            Some(value) => Self::parse_node(value, &condition),
        }
    }

    fn parse_node(
        value: &Value,
        condition: &impl Fn(&str, &Value) -> Result<T, Value>,
    ) -> Result<Self, Value> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid("filter must be an object"))?;
        if let Some(operator) = object.get("operator") {
            let conditions = object
                .get("conditions")
                .and_then(Value::as_array)
                .filter(|_| object.len() == 2)
                .ok_or_else(|| {
                    invalid("FilterOperator must contain only operator and a conditions array")
                })?;
            let combine = match operator.as_str() {
                Some("AND") => Self::And,
                Some("OR") => Self::Or,
                Some("NOT") => Self::Not,
                _ => return Err(invalid("operator must be AND, OR, or NOT")),
            };
            let children = conditions
                .iter()
                .map(|value| Self::parse_node(value, condition))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(combine(children));
        }
        if object.contains_key("conditions") {
            return Err(invalid("filter.conditions requires an operator"));
        }
        let children = object
            .iter()
            .map(|(key, value)| condition(key, value).map(Self::Condition))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::And(children))
    }

    pub(crate) fn matches(&self, predicate: &impl Fn(&T) -> bool) -> bool {
        match self {
            Self::And(children) => children.iter().all(|child| child.matches(predicate)),
            Self::Or(children) => children.iter().any(|child| child.matches(predicate)),
            Self::Not(children) => !children.iter().any(|child| child.matches(predicate)),
            Self::Condition(condition) => predicate(condition),
        }
    }
}

fn invalid(description: &str) -> Value {
    json!({"type": "invalidArguments", "description": description})
}
