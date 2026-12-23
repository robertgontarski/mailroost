//! Failures a test plans in advance.

use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Sends the answer up to the middle of its first body literal, then closes. The fault waits
    /// for an answer that has one.
    DropInLiteral,
    /// Sends this many untagged responses, then closes.
    DropAfter(usize),
    /// Sends every untagged response, then closes without the tagged `OK`.
    DropBeforeOk,
    /// Answers in full and closes, as a connection lost between two batches.
    DropAfterOk,
    /// Closes without answering.
    Drop,
    /// Tagged `NO`, with this response code, after the untagged responses of the other UIDs.
    No(Option<&'static str>),
    Bad,
    /// `* BYE`, then closes.
    Bye(Option<&'static str>),
    /// Keeps the connection open and never answers.
    Silence,
    /// Answers `OK` but leaves the chosen UIDs out, all of them when none were chosen.
    Omit,
}

/// One planned failure. It fires once unless told otherwise.
#[derive(Debug, Clone)]
pub struct Fault {
    command: String,
    containing: Option<String>,
    pub(crate) uids: BTreeSet<u32>,
    skip: usize,
    remaining: Option<usize>,
    pub(crate) action: Action,
}

impl Fault {
    /// `command` is the start of the command, such as `UID FETCH`, `UID SEARCH` or `LOGIN`.
    pub fn new(command: &str, action: Action) -> Self {
        Self {
            command: command.to_ascii_uppercase(),
            containing: None,
            uids: BTreeSet::new(),
            skip: 0,
            remaining: Some(1),
            action,
        }
    }

    /// Only commands holding this text, such as `BODYSTRUCTURE`.
    pub fn containing(mut self, text: &str) -> Self {
        self.containing = Some(text.to_ascii_uppercase());
        self
    }

    /// Only commands that reach one of these existing UIDs.
    pub fn for_uids(mut self, uids: impl IntoIterator<Item = u32>) -> Self {
        self.uids = uids.into_iter().collect();
        self
    }

    /// Lets this many matching commands pass first.
    pub fn after(mut self, commands: usize) -> Self {
        self.skip = commands;
        self
    }

    pub fn times(mut self, times: usize) -> Self {
        self.remaining = Some(times);
        self
    }

    pub fn always(mut self) -> Self {
        self.remaining = None;
        self
    }
}

#[derive(Default)]
pub(crate) struct Plan(pub(crate) Vec<Fault>);

impl Plan {
    /// The first fault that applies to this command, counted as used.
    pub(crate) fn take(
        &mut self,
        line: &str,
        uids: &BTreeSet<u32>,
        has_literal: bool,
    ) -> Option<Fault> {
        let line = line.to_ascii_uppercase();
        for (index, fault) in self.0.iter_mut().enumerate() {
            let applies = line.starts_with(&fault.command)
                && fault
                    .containing
                    .as_ref()
                    .is_none_or(|text| line.contains(text))
                && (fault.uids.is_empty() || !fault.uids.is_disjoint(uids))
                && (fault.action != Action::DropInLiteral || has_literal);
            if !applies {
                continue;
            }
            if fault.skip > 0 {
                fault.skip -= 1;
                continue;
            }
            let fired = fault.clone();
            if let Some(remaining) = &mut fault.remaining {
                *remaining = remaining.saturating_sub(1);
                if *remaining == 0 {
                    self.0.remove(index);
                }
            }
            return Some(fired);
        }
        None
    }
}
