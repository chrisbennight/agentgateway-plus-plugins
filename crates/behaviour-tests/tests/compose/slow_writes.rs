//! What a failed test needs to tell a slow database from a fault of the gateway.
//!
//! Every request waits for its audit record, so a database or disk that stops for two seconds makes
//! the gateway refuse requests. The services' logs do not show that. [`Watch`] therefore notes, from
//! outside the services, which statements ran long and what they waited for, and how busy the disk
//! was. It prints this only when the test fails. Nothing in it can fail a test: what cannot be
//! collected is missing from the output, which says how much was looked at.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::rolling::now;
use crate::{COMPANIONS, Stack};

/// How often to look.
const EVERY: Duration = Duration::from_millis(200);

/// Prints a line for each time it looks, and one for each statement that began over 200 ms ago and
/// is still running, or whose transaction is open and idle: what it waits for, the time, the
/// milliseconds since it began, and its text, which has no values. The first three columns tell one
/// statement, and each thing it waited for, from another.
const LONG_STATEMENTS: &str = r"SELECT 'looked'
    UNION ALL
    SELECT concat_ws('|', pid, query_start,
        CASE WHEN state = 'active'
            THEN coalesce(wait_event_type || '/' || wait_event, 'not waiting')
            ELSE state || ' since the statement ended' END,
        to_char(clock_timestamp() AT TIME ZONE 'utc', 'HH24:MI:SS.MS'),
        round(extract(epoch FROM clock_timestamp() - query_start) * 1000) || ' ms',
        left(regexp_replace(query, '\s+', ' ', 'g'), 120))
    FROM pg_stat_activity
    WHERE state <> 'idle' AND pid <> pg_backend_pid()
        AND clock_timestamp() - query_start > interval '200 ms' \watch 0.2
";

#[derive(Default)]
struct Seen {
    looks_at_database: usize,
    /// The latest look at each long statement, by its first three columns, so that a wait stays
    /// known when the statement goes on.
    statements: BTreeMap<String, String>,
    looks_at_disk: usize,
    /// When something waited for the disk for at least half the time, or the test itself was held
    /// up for over a second.
    disk: Vec<String>,
}

/// Watches the database and the disk of a running stack until it is dropped.
pub struct Watch {
    project: String,
    database: Option<Child>,
    stopped: Arc<AtomicBool>,
    seen: Arc<Mutex<Seen>>,
}

impl Watch {
    pub fn start(stack: &Stack) -> Self {
        let seen = Arc::default();
        let stopped = Arc::default();
        watch_disk(&seen, &stopped);
        Self {
            project: stack.project.clone(),
            database: watch_database(&stack.project, &seen),
            stopped,
            seen,
        }
    }

    fn print(&self) {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        eprintln!(
            "statements that took over 200 ms, by their start, process and each wait, at the last \
             of {} looks that saw it:",
            seen.looks_at_database
        );
        for (statement, shown) in &seen.statements {
            eprintln!("  {statement}|{shown}");
        }
        eprintln!(
            "when the disk was busy, in {} looks (0 where the system does not say):",
            seen.looks_at_disk
        );
        for busy in &seen.disk {
            eprintln!("  {busy}");
        }
        for instance in COMPANIONS {
            eprintln!("slow audit writes of {instance}:");
            let log = Command::new("docker")
                .args(["logs", &format!("{}-{instance}-1", self.project)])
                .output();
            let Some(log) = log.ok().filter(|log| log.status.success()) else {
                eprintln!("  its log could not be read");
                continue;
            };
            let log = [log.stdout, log.stderr].concat();
            for line in String::from_utf8_lossy(&log)
                .lines()
                .filter(|line| line.contains("slow audit batch"))
            {
                eprintln!("  {line}");
            }
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(database) = &mut self.database {
            let _ = database.kill();
            let _ = database.wait();
        }
        if std::thread::panicking() {
            self.print();
        }
    }
}

/// Runs [`LONG_STATEMENTS`] in the database's container, over one connection.
fn watch_database(project: &str, seen: &Arc<Mutex<Seen>>) -> Option<Child> {
    let mut psql = Command::new("docker")
        .args(["exec", "-i", &format!("{project}-postgres-1")])
        .args(["psql", "--no-psqlrc", "--tuples-only", "--no-align"])
        .args(["--username", "companion", "--dbname", "companion"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let lines = BufReader::new(psql.stdout.take()?).lines();
    let _ = psql.stdin.take()?.write_all(LONG_STATEMENTS.as_bytes());
    let seen = seen.clone();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            if line == "looked" {
                seen.looks_at_database += 1;
            } else if let [pid, started, wait, shown] = line.splitn(4, '|').collect::<Vec<_>>()[..]
            {
                seen.statements
                    .insert(format!("{started} {pid} {wait}"), shown.to_owned());
            }
        }
    });
    Some(psql)
}

/// Reads how long something waited for the disk so far, which Linux counts in microseconds.
fn waited_for_disk() -> Option<Duration> {
    let pressure = std::fs::read_to_string("/proc/pressure/io").ok()?;
    let total = pressure.lines().next()?.rsplit_once("total=")?.1;
    total.parse().ok().map(Duration::from_micros)
}

fn watch_disk(seen: &Arc<Mutex<Seen>>, stopped: &Arc<AtomicBool>) {
    let (seen, stopped) = (seen.clone(), stopped.clone());
    std::thread::spawn(move || {
        let (mut before, mut looked) = (waited_for_disk(), Instant::now());
        while before.is_some() && !stopped.load(Ordering::Relaxed) {
            std::thread::sleep(EVERY);
            let (after, passed) = (waited_for_disk(), looked.elapsed());
            looked = Instant::now();
            let waited = after
                .unwrap_or_default()
                .saturating_sub(before.unwrap_or_default());
            before = after;
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.looks_at_disk += 1;
            if waited * 2 >= passed || passed > Duration::from_secs(1) {
                seen.disk.push(format!(
                    "{}: waited {} of the last {} ms",
                    now(),
                    waited.as_millis(),
                    passed.as_millis()
                ));
            }
        }
    });
}
