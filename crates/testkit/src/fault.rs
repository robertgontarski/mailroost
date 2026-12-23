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
    /// Asks for the content of `APPEND`, reads half of it, then closes. Nothing is stored.
    DropInContent,
    /// Tagged `NO`, with this response code, after the untagged responses of the other UIDs.
    No(Option<&'static str>),
    Bad,
    /// Sends this many untagged responses, then a tagged `NO`. The connection stays.
    NoAfter(usize),
    /// `* BYE`, then closes.
    Bye(Option<&'static str>),
    /// Keeps the connection open and never answers.
    Silence,
    /// Answers `OK` but leaves the chosen UIDs out, all of them when none were chosen.
    Omit,
}

/// One planned failure. It fires once unless told otherwise.
///
/// `Drop`, `No`, `Bad`, `Bye`, `Silence` and `DropInContent` leave the command without effect; the
/// other actions let it take effect. [`applied`](Self::applied) overrides that. For `IDLE` the
/// effect is the waiting itself: without it the fault answers in place of `+`, with it the fault
/// acts after `+`, and `No`, `Bad` and the `DropBeforeOk` pair act on `DONE`.
///
/// `No` aimed [`for_uids`](Self::for_uids) at `UID MOVE` moves the other messages only.
#[derive(Debug, Clone)]
pub struct Fault {
    command: String,
    containing: Option<String>,
    pub(crate) uids: BTreeSet<u32>,
    skip: usize,
    remaining: Option<usize>,
    applied: Option<bool>,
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
            applied: None,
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

    /// Whether the command takes effect all the same, or does not.
    pub fn applied(mut self, applied: bool) -> Self {
        self.applied = Some(applied);
        self
    }

    /// Whether this is a `No` that lets `UID MOVE` move the messages it was not aimed at.
    pub(crate) fn splits_move(&self, line: &str) -> bool {
        self.applied.is_none()
            && matches!(self.action, Action::No(_))
            && !self.uids.is_empty()
            && line.to_ascii_uppercase().starts_with("UID MOVE")
    }

    pub(crate) fn takes_effect(&self) -> bool {
        self.applied.unwrap_or(!matches!(
            self.action,
            Action::No(_)
                | Action::Bad
                | Action::Bye(_)
                | Action::Drop
                | Action::DropInContent
                | Action::Silence
        ))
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
                && (fault.action != Action::DropInLiteral || has_literal)
                && (fault.action != Action::DropInContent || line.starts_with("APPEND"));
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
