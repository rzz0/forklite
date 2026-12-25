//! What an error says of the policy that refused a statement.

use crate::fail::Fail;
use crate::sql::Sql;

/// The policy a database was opened with, for its errors to name. The
/// library is what holds the SQL to it.
#[derive(Clone, Copy)]
pub(crate) struct Policy {
    /// By the name it was given with.
    pub(crate) name: &'static str,
    /// Whether the database has a page quota, which refuses savepoints under
    /// every policy, in the words of SQLite the policy has too.
    pub(crate) quota: bool,
}

impl Policy {
    /// The failure of `sql`, which ran on a pooled connection. One that is
    /// the doing of the policy says so after SQLite's own words, and keeps
    /// its code. Any other is handed back as it is.
    ///
    /// Nothing is said where the policy may not be what refused: under
    /// `"trusted"`, which refuses nothing, and with a quota where the text may
    /// name a savepoint. So with a quota a statement that the policy refused
    /// keeps SQLite's bare words if `savepoint`, `release` or `rollback` is
    /// anywhere in its text, be it in a literal or in the rest of a script.
    ///
    /// The SQL is not repeated: `rusqlite` puts it in the message of some
    /// errors, and here the words are SQLite's alone.
    pub(crate) fn explain(self, fail: Fail, sql: Sql<'_>) -> Fail {
        let Policy { name, quota } = self;
        let Some((code, words)) = fail.refusal() else {
            return fail;
        };
        // A statement about a savepoint is refused in these words.
        let maybe_the_quota = quota && words == "not authorized" && sql.may_name_a_savepoint();
        if name == "trusted" || maybe_the_quota {
            return fail;
        }
        let text = if words.ends_with("a fork has no policy") {
            // The library's words, for what a schema uses. They say all of it
            // but the name.
            format!("{words}; the policy of this database is \"{name}\"")
        } else {
            // Of `"dml_ddl"` only `"trusted"` is wider.
            let wider = match name {
                "dml_ddl" => "",
                _ => "a wider policy= may, and ",
            };
            format!(
                "{words}: the policy of the database, \"{name}\", does not allow it; {wider}a \
                 Fork (Snapshot.fork) has none"
            )
        };
        Fail::Refused { text, code }
    }
}
