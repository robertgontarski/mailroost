//! The words of a text as the search index splits it.

use rusqlite::Connection;

use super::DbError;
use super::values::from_integer;

/// How many words the index would take from `text`, those between quotes included.
// why: asked of the tokenizer of the index itself, on an empty database in memory that holds only
// this text, so that nothing is asked of the stored mail
pub fn count(text: &str) -> Result<u64, DbError> {
    let scratch = Connection::open_in_memory()?;
    scratch.execute_batch(
        "CREATE VIRTUAL TABLE text USING fts5 (words, tokenize = 'unicode61 remove_diacritics 2');
         CREATE VIRTUAL TABLE each_word USING fts5vocab (text, instance);",
    )?;
    scratch.execute(
        "INSERT INTO text (words) VALUES (?1)",
        [text.replace(char::is_control, " ")],
    )?;
    let count = scratch.query_row("SELECT count(*) FROM each_word", [], |row| row.get(0))?;
    from_integer(count)
}
