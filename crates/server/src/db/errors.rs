//! What a failed statement means: to the log, to a batch, and to the callers that speak
//! `core::Error`.

use magnetar_core::error::Error;

pub(crate) fn db(e: sqlx::Error) -> Error {
    Error::Store(e.to_string())
}

/// `db`, telling apart what may be gone at the next try: no free connection, a lock or a statement
/// that took too long, a connection that was lost, a Postgres that is restarting.
pub(crate) fn db_passing(e: sqlx::Error) -> Error {
    match &e {
        sqlx::Error::PoolTimedOut => Error::Timeout(e.to_string()),
        sqlx::Error::Io(_) => Error::Network(e.to_string()),
        sqlx::Error::Database(d) => match d.code().as_deref() {
            // lock_timeout, deadlock, serialization, too many connections, transaction_timeout,
            // cancelled or statement_timeout
            Some("55P03" | "40P01" | "40001" | "53300" | "25P04" | "57014") => {
                Error::Timeout(e.to_string())
            }
            // connection exceptions, shutdown, crash, starting up
            Some(c) if c.starts_with("08") || c.starts_with("57P") => Error::Network(e.to_string()),
            _ => db(e),
        },
        _ => db(e),
    }
}

/// A loggable description of an error that cannot carry a bound value (a torrent name): the
/// SQLSTATE for database errors, the error kind otherwise.
pub fn error_class(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(d) => format!(
            "database error {}",
            d.code().as_deref().unwrap_or("(no SQLSTATE)")
        ),
        sqlx::Error::PoolTimedOut => "pool timed out".into(),
        sqlx::Error::PoolClosed => "pool closed".into(),
        sqlx::Error::Io(e) => format!("io: {}", e.kind()),
        sqlx::Error::Encode(_) => "encode error".into(),
        _ => "other sqlx error".into(),
    }
}

/// A statement waited longer for a lock than its connection allows (SQLSTATE 55P03): nothing was
/// written, and the same batch passes once the other writer is done.
pub fn is_lock_timeout(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "55P03")
}

/// The same transaction may pass later: anything but the values of a row ([`row_level`]) and a pool
/// that was closed, which stays closed.
pub(crate) fn may_pass_later(e: &sqlx::Error) -> bool {
    !row_level(e) && !matches!(e, sqlx::Error::PoolClosed)
}

/// A failure that belongs to one row, so the same bytes would fail the same way: the values
/// could not be encoded, or the database refused them by SQLSTATE class (D110). The batch goes
/// on without the row. Anything else aborts the batch and keeps its leases, to be retried:
/// I/O, pool, protocol, and database errors that a retry can clear (deadlock or serialization
/// 40, resources 53, lock timeout 55, cancel or statement timeout 57) or that we do not know.
pub(crate) fn row_level(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Encode(_) => true,
        sqlx::Error::Database(d) => d.code().is_some_and(|c| row_level_sqlstate(&c)),
        _ => false,
    }
}

/// SQLSTATE classes that describe the row's values: 22 data exception, 23 integrity
/// constraint, 54 program limit, P0 PL/pgSQL raise.
fn row_level_sqlstate(code: &str) -> bool {
    matches!(code.get(..2), Some("22" | "23" | "54" | "P0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_value_errors_close_a_row() {
        // D110 review: the row's own values (data, constraint, size limit, a trigger's raise).
        for c in ["22001", "22P02", "23505", "54000", "P0001"] {
            assert!(row_level_sqlstate(c), "{c}");
        }
        // A retry can clear these (deadlock, serialization, out of memory, disk full, lock
        // timeout, statement timeout or cancel), or we do not know them: the batch fails.
        for c in [
            "40P01", "40001", "53200", "53100", "55P03", "57014", "08006", "XX000", "42601", "",
        ] {
            assert!(!row_level_sqlstate(c), "{c}");
        }
        assert!(!row_level(&sqlx::Error::PoolTimedOut));
        assert!(may_pass_later(&sqlx::Error::PoolTimedOut));
        assert!(!may_pass_later(&sqlx::Error::PoolClosed));
        assert!(!may_pass_later(&sqlx::Error::Encode("a value".into())));
    }
}
