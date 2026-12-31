//! A foreground query owns its connection. A single wall deadline covers
//! opening, refreshing and running SQL; progress doesn't extend the budget.
use super::*;
use std::cell::Cell;
use std::time::Instant;

thread_local! {
    static END: Cell<Option<Instant>> = const { Cell::new(None) };
}

struct Restore(Option<Instant>);

impl Drop for Restore {
    fn drop(&mut self) {
        END.set(self.0);
    }
}

pub(crate) fn with_query_deadline(
    duration: Option<Duration>,
    query: impl FnOnce() -> Result<Option<SearchRun>, String>,
) -> Result<Option<SearchRun>, String> {
    let Some(end) = duration.and_then(|d| Instant::now().checked_add(d)) else {
        return query();
    };
    let _restore = Restore(END.replace(Some(end)));
    let timed_out = || {
        Ok(Some(SearchRun {
            lines: Vec::new(),
            timed_out: true,
            incomplete: false,
        }))
    };
    if Instant::now() >= end {
        return timed_out();
    }
    let result = query();
    if Instant::now() >= end {
        timed_out()
    } else {
        result
    }
}

pub(super) fn current() -> Option<Instant> {
    END.get()
}

pub(super) fn configure(conn: &Connection, busy: Duration) -> Result<(), String> {
    let timeout = if let Some(end) = current() {
        conn.progress_handler(1024, Some(move || Instant::now() >= end));
        busy.min(end.saturating_duration_since(Instant::now()))
    } else {
        busy
    };
    conn.busy_timeout(timeout).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expensive_sql_is_interrupted_and_budget_does_not_leak() {
        let result = with_query_deadline(Some(Duration::from_millis(10)),||{
            let conn = Connection::open_in_memory().unwrap();
            configure(&conn,Duration::from_secs(1))?;
            let error = conn.execute_batch(
                "WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM seq WHERE x<100000000) SELECT SUM(x) FROM seq;"
            ).unwrap_err();
            assert_eq!(error.sqlite_error_code(),Some(rusqlite::ErrorCode::OperationInterrupted));
            Err(error.to_string())
        }).unwrap().unwrap();
        assert!(result.timed_out);
        assert!(current().is_none());
    }
}
