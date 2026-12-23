//! What one session has been told about its open folder.

use crate::fetch::Reply;
use crate::store::Folder;

#[derive(Clone)]
pub(crate) struct View {
    uid_validity: u32,
    /// UID and `MODSEQ` by sequence number.
    messages: Vec<(u32, u64)>,
}

impl View {
    pub(crate) fn of(folder: &Folder) -> Self {
        Self {
            uid_validity: folder.uid_validity,
            messages: folder
                .messages
                .iter()
                .map(|message| (message.uid, message.modseq))
                .collect(),
        }
    }

    /// The untagged responses that bring the session up to date. A new `UIDVALIDITY` has none
    /// that could, so the client is only told that the number of messages changed.
    pub(crate) fn catch_up(&mut self, folder: &Folder) -> Vec<Reply> {
        if self.uid_validity != folder.uid_validity {
            *self = Self::of(folder);
            return vec![Reply::line(format!("* {} EXISTS", self.messages.len()))];
        }
        let mut replies = Vec::new();
        let mut sequence = 0;
        while let Some(&(uid, modseq)) = self.messages.get(sequence) {
            let Some(message) = folder.messages.iter().find(|message| message.uid == uid) else {
                self.messages.remove(sequence);
                replies.push(Reply::line(format!("* {} EXPUNGE", sequence + 1)));
                continue;
            };
            sequence += 1;
            if message.modseq != modseq {
                self.messages[sequence - 1].1 = message.modseq;
                let flags: Vec<&str> = message.flags.iter().map(String::as_str).collect();
                replies.push(Reply::line(format!(
                    "* {sequence} FETCH (UID {uid} FLAGS ({}))",
                    flags.join(" ")
                )));
            }
        }
        let last = self.messages.last().map_or(0, |&(uid, _)| uid);
        let known = self.messages.len();
        self.messages.extend(
            folder
                .messages
                .iter()
                .filter(|message| message.uid > last)
                .map(|message| (message.uid, message.modseq)),
        );
        if self.messages.len() > known {
            replies.push(Reply::line(format!("* {} EXISTS", self.messages.len())));
        }
        replies
    }
}
