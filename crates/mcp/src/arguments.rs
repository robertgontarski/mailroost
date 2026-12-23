//! The arguments of a call. An error says what to send instead and repeats nothing that was sent.

use mailroost_daemon::protocol::Person;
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
        self.number("id")?
            .ok_or_else(|| "give `id` as a whole number from 1, such as 42".to_owned())
    }

    /// The number of a message.
    pub(crate) fn number(&self, name: &str) -> Result<Option<i64>, String> {
        self.get(name)
            .map(|value| {
                value
                    .as_i64()
                    .filter(|id| *id >= 1)
                    .ok_or_else(|| format!("give `{name}` as a whole number from 1, such as 42"))
            })
            .transpose()
    }

    /// A list of recipients.
    pub(crate) fn people(&self, name: &str) -> Result<Option<Vec<Person>>, String> {
        let wrong = || {
            format!(
                "`{name}` must be a list such as [{{\"address\": \"anna@example.com\", \"name\": \
                 \"Anna\"}}], where `name` can be left out"
            )
        };
        self.get(name)
            .map(|value| {
                value
                    .as_array()
                    .ok_or_else(wrong)?
                    .iter()
                    .map(|entry| {
                        let entry = entry.as_object().ok_or_else(wrong)?;
                        let mut person = Person {
                            name: None,
                            address: String::new(),
                        };
                        for (key, value) in entry {
                            match (key.as_str(), value) {
                                ("address", Value::String(address)) => {
                                    person.address.clone_from(address);
                                }
                                ("name", Value::String(name)) => person.name = Some(name.clone()),
                                ("name", Value::Null) => {}
                                _ => return Err(wrong()),
                            }
                        }
                        if person.address.is_empty() {
                            return Err(wrong());
                        }
                        Ok(person)
                    })
                    .collect()
            })
            .transpose()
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
