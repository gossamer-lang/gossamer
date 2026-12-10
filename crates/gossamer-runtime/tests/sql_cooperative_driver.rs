//! A driver whose calls park their goroutine to wait runs where it is
//! called, and a pool of its connections parks a goroutine that finds every
//! connection taken, so goroutines outnumbering connections all finish on a
//! scheduler of two workers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;

use gossamer_runtime::sched_global;
use gossamer_runtime::sql::{self, ConnectionImpl, Driver, Error, StatementImpl, TransactionImpl};
use gossamer_runtime::sql_pool::{Pool, PoolConfig};

/// The goroutine each driver call ran on, `None` for a call made off any
/// goroutine, keyed by the driver's name.
static CALLS: Mutex<Vec<(String, Option<u32>)>> = Mutex::new(Vec::new());

fn record(driver: &str) {
    let gid = sched_global::current_gid().map(|gid| gid.0);
    CALLS.lock().push((driver.to_string(), gid));
}

struct TestDriver {
    name: &'static str,
    blocks: bool,
}

impl Driver for TestDriver {
    fn name(&self) -> &str {
        self.name
    }
    fn open(&self, _url: &str) -> Result<Box<dyn ConnectionImpl>, Error> {
        record(self.name);
        Ok(Box::new(TestConn {
            name: self.name,
            blocks: self.blocks,
        }))
    }
    fn blocks_os_thread(&self) -> bool {
        self.blocks
    }
}

struct TestConn {
    name: &'static str,
    blocks: bool,
}

impl ConnectionImpl for TestConn {
    fn blocks_os_thread(&self) -> bool {
        self.blocks
    }
    fn prepare(&mut self, _sql: &str) -> Result<Box<dyn StatementImpl>, Error> {
        record(self.name);
        Err(Error::driver(self.name, "no statements"))
    }
    fn begin(&mut self) -> Result<Box<dyn TransactionImpl>, Error> {
        Err(Error::driver(self.name, "no transactions"))
    }
    fn close(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Runs `f` on a goroutine and answers what it answers.
fn on_goroutine<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> (u32, T) {
    let (tx, rx) = std::sync::mpsc::channel();
    sched_global::spawn(Box::new(move || {
        let gid = sched_global::current_gid()
            .expect("a goroutine has a gid")
            .0;
        let _ = tx.send((gid, f()));
    }));
    rx.recv().expect("the goroutine answers")
}

fn calls_of(driver: &str) -> Vec<Option<u32>> {
    CALLS
        .lock()
        .iter()
        .filter(|(name, _)| name == driver)
        .map(|(_, gid)| *gid)
        .collect()
}

#[test]
fn a_cooperative_driver_runs_on_the_goroutine_that_calls_it() {
    // SAFETY: set before this test binary's first scheduler call.
    unsafe { std::env::set_var("GOSSAMER_MAX_PROCS", "2") };
    sql::register(Arc::new(TestDriver {
        name: "coop-inline",
        blocks: false,
    }));
    let (gid, failed) = on_goroutine(|| {
        use gossamer_runtime::c_abi::sql::{sql_conn_close, sql_conn_prepare, sql_open_handle};
        let conn = sql_open_handle("coop-inline", "");
        assert!(conn > 0, "the driver opens a connection");
        let prepared = sql_conn_prepare(conn, "SELECT 1");
        sql_conn_close(conn);
        prepared < 0
    });
    assert!(failed, "the test driver refuses statements");
    assert_eq!(
        calls_of("coop-inline"),
        vec![Some(gid), Some(gid)],
        "open and prepare ran on the calling goroutine"
    );
}

#[test]
fn a_driver_that_holds_its_thread_runs_on_the_blocking_pool() {
    // SAFETY: set before this test binary's first scheduler call.
    unsafe { std::env::set_var("GOSSAMER_MAX_PROCS", "2") };
    sql::register(Arc::new(TestDriver {
        name: "blocking-pool",
        blocks: true,
    }));
    let (gid, ()) = on_goroutine(|| {
        use gossamer_runtime::c_abi::sql::{sql_conn_close, sql_conn_prepare, sql_open_handle};
        let conn = sql_open_handle("blocking-pool", "");
        assert!(conn > 0, "the driver opens a connection");
        let _ = sql_conn_prepare(conn, "SELECT 1");
        sql_conn_close(conn);
    });
    let calls = calls_of("blocking-pool");
    assert_eq!(calls.len(), 2, "open and prepare ran: {calls:?}");
    assert!(
        calls.iter().all(|call| *call != Some(gid)),
        "neither ran on the calling goroutine: {calls:?}"
    );
}

const WAITERS: usize = 64;
const ROUNDS: usize = 4;

#[test]
fn goroutines_outnumbering_connections_park_until_one_is_returned() {
    // SAFETY: set before this test binary's first scheduler call.
    unsafe { std::env::set_var("GOSSAMER_MAX_PROCS", "2") };
    sql::register(Arc::new(TestDriver {
        name: "coop-pool",
        blocks: false,
    }));
    let pool = Pool::new(
        "coop-pool",
        "",
        PoolConfig::default()
            .with_max(2)
            .with_acquire_timeout(Duration::from_secs(30)),
    )
    .expect("pool opens");
    let held = Arc::new(AtomicUsize::new(0));
    let most_held = Arc::new(AtomicUsize::new(0));
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    for i in 0..WAITERS {
        let pool = pool.clone();
        let held = Arc::clone(&held);
        let most_held = Arc::clone(&most_held);
        let done_tx = done_tx.clone();
        sched_global::spawn(Box::new(move || {
            for _ in 0..ROUNDS {
                let conn = pool.get().expect("a connection comes free");
                let now = held.fetch_add(1, Ordering::AcqRel) + 1;
                most_held.fetch_max(now, Ordering::AcqRel);
                // Holding the connection across a park lets every other
                // goroutine reach the pool and find it empty.
                sched_global::sleep_until(
                    gossamer_runtime::platform::Instant::now() + Duration::from_micros(200),
                );
                held.fetch_sub(1, Ordering::AcqRel);
                drop(conn);
            }
            let _ = done_tx.send(i);
        }));
    }
    let mut finished: Vec<usize> = (0..WAITERS)
        .map(|_| {
            done_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("every goroutine gets its turn; none is left waiting")
        })
        .collect();
    finished.sort_unstable();
    assert_eq!(finished, (0..WAITERS).collect::<Vec<_>>());
    assert!(
        most_held.load(Ordering::Acquire) <= 2,
        "no more connections than the pool's cap are out at once"
    );
    assert_eq!(pool.live(), 2, "the pool opened its cap and no more");
    assert_eq!(pool.idle(), 2, "every connection came back");
}
