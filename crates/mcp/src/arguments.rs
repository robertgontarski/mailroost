//! The arguments of a call. An error says what to send instead and repeats nothing that was sent.

use rmcp::model::JsonObject;
use serde_json::Value;

use crate::tools::Tool;

pub(crate) struct Arguments(JsonObject);

impl Arguments {
    pub(crate) fn new(tool: Tool, arguments: JsonObject) -> Result<Self, String> {
        let known = tool.parameters();
        if arguments.keys().any(|name| !known.contains(&name.as_str())) {
            let accepted = if known.is_empty() {
                "no arguments".to_owned()
            } else {
                format!("only `{}`", known.join("`, `"))
            };
            return Err(format!(
                "unknown argument; {} takes {accepted}",
                tool.name()
            ));
        }
        Ok(Self(arguments))
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name).filter(|value| !value.is_null())
    }

    pub(crate) fn string(&self, name: &str) -> Result<Option<&str>, String> {
        self.get(name)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| format!("`{name}` must be a string"))
            })
            .transpose()
    }

    /// The number of a message, which has to be there.
    pub(crate) fn id(&self) -> Result<i64, String> {
        self.get("id")
            .and_then(Value::as_i64)
            .filter(|id| *id >= 1)
            .ok_or_else(|| "give `id` as a whole number from 1, such as 42".to_owned())
    }

    pub(crate) fn count(&self, name: &str, largest: u32) -> Result<Option<u32>, String> {
        self.get(name)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|count| u32::try_from(count).ok())
                    .filter(|count| (1..=largest).contains(count))
                    .ok_or_else(|| format!("`{name}` must be a whole number from 1 to {largest}"))
            })
            .transpose()
    }
}
