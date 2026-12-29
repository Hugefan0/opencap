//! The three runtimes of a running engine (D-789). What polls the devices does not wait for what serves people, however much
//! they ask, because the two never share a thread:
//!
//! - **polls**: a task for each polled device with its driver, and nothing else;
//! - **engine**: all that the engine does with the values and with itself (the north agents, the logger, the alarms, the
//!   streams, the derived tags, the pair, reloads), and the requests of the API that change something;
//! - **api**: the connections of the API, everything it is asked to read, the live feeds.
//!
//! On Linux the threads of the last one also give way to the others when the processor is taken ([`give_way`]).
//!
//! A timer or a socket belongs to the runtime it was made on, so work is handed over as a task ([`Handle::spawn`]) and not by
//! polling its future from somewhere else.

use std::path::Path;
use std::time::{Duration, Instant};

use opentag_core::config::loader::load_node;
use opentag_core::metrics::METRICS;
use tokio::runtime::{Builder, Handle, Runtime};

/// How much lower than the rest of the process the threads of the API stand: each step of "nice" is about a tenth less of a
/// processor that is asked for by more threads than it can run. An idle processor is theirs as before.
#[cfg(target_os = "linux")]
const API_NICE: i32 = 5;

/// The runtimes of the process. `polls` and `api` are missing for a command that does not run the engine.
pub struct Runtimes {
    engine: Runtime,
    others: Option<(Runtime, Runtime)>,
}

/// Where the parts of the engine run. The engine itself runs where [`run`](crate::run::run) is called.
#[derive(Clone)]
pub struct Lanes {
    pub polls: Handle,
    pub api: Handle,
}

impl Lanes {
    /// Everything on the runtime of the caller.
    #[cfg(test)]
    pub fn here() -> Self {
        Self { polls: Handle::current(), api: Handle::current() }
    }

    /// Say in `/metrics` how many threads each has. Where one runtime is all of them, it is counted once for each.
    pub fn count_threads(&self) {
        let of = |runtime: &Handle| i64::try_from(runtime.metrics().num_workers()).unwrap_or(i64::MAX);
        METRICS.engine_worker_threads.set(of(&self.polls));
        for (name, runtime) in [("polls", &self.polls), ("engine", &Handle::current()), ("api", &self.api)] {
            METRICS.engine_runtime_threads.with_label_values(&[name]).set(of(runtime));
        }
    }
}

impl Runtimes {
    /// The runtime of a command that does not run the engine.
    pub fn one() -> std::io::Result<Self> {
        Ok(Self { engine: Builder::new_multi_thread().enable_all().build()?, others: None })
    }

    /// The runtimes of the engine, with as many threads as the setting of the node says (D-782). Without it tokio takes
    /// `TOKIO_WORKER_THREADS`, else the CPUs the process may use (affinity and, on Linux, the cgroup quota). The settings are read
    /// here once, before there is a runtime; what is wrong with them `run` says.
    pub fn of_the_engine(config: &Path) -> std::io::Result<Self> {
        let set = load_node(config).ok().and_then(|node| node.runtime.worker_threads);
        let make = |name: &str, threads: Option<usize>| {
            let mut builder = Builder::new_multi_thread();
            builder.enable_all().thread_name(name);
            if let Some(threads) = threads {
                builder.worker_threads(threads);
            }
            builder
        };
        let polls = make("opentag-polls", set).build()?;
        let threads = polls.metrics().num_workers();
        let engine = make("opentag-engine", Some(threads)).build()?;
        // its answers that take long are made on threads of their own, on half the CPUs at most (D-656)
        let api = make("opentag-api", Some(threads.div_ceil(2))).on_thread_start(give_way()).build()?;
        Ok(Self { engine, others: Some((polls, api)) })
    }

    pub fn lanes(&self) -> Lanes {
        let engine = self.engine.handle();
        let (polls, api) = self.others.as_ref().map_or((engine, engine), |(polls, api)| (polls.handle(), api.handle()));
        Lanes { polls: polls.clone(), api: api.clone() }
    }

    pub fn block_on<F: std::future::Future>(&self, work: F) -> F::Output {
        self.engine.block_on(work)
    }

    /// End what still runs, and wait at most `limit` for work that cannot be ended in the middle: a write to the disk. The API is
    /// the first and the polls are the last, so nothing is left that asks for something that has gone.
    pub fn shutdown(self, limit: Duration) {
        let until = Instant::now() + limit;
        let (polls, api) = self.others.unzip();
        for runtime in [api, Some(self.engine), polls].into_iter().flatten() {
            runtime.shutdown_timeout(until.saturating_duration_since(Instant::now()));
        }
    }
}

/// What a thread of the API does when it starts: it lets the threads of the others go first when there is not enough processor for
/// all. The priority of the process is the one its service manager gave it. This only ever lowers it, which everybody may do; where
/// it is refused the thread stays as it is.
#[cfg(target_os = "linux")]
fn give_way() -> impl Fn() + Send + Sync {
    use rustix::process::{getpriority_process, setpriority_process};
    // `None` is the thread that asks. A thread begins with the priority of the one that started it, which can be one of the API's:
    // what it is to have is worked out here, once
    let lower = getpriority_process(None).map(|now| (now + API_NICE).min(19));
    move || {
        if let Ok(lower) = lower {
            let _ = setpriority_process(None, lower);
        }
    }
}

/// Windows and macOS have no call for it without unsafe code of our own (D-790).
#[cfg(not(target_os = "linux"))]
fn give_way() -> impl Fn() + Send + Sync {
    || {}
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn runtimes(settings: &str) -> Runtimes {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opentag-lanes-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("node.yaml"), settings).unwrap();
        let made = Runtimes::of_the_engine(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        made
    }

    fn threads(runtimes: &Runtimes) -> [usize; 3] {
        let lanes = runtimes.lanes();
        [&lanes.polls, runtimes.engine.handle(), &lanes.api].map(|runtime| runtime.metrics().num_workers())
    }

    #[test]
    fn the_setting_is_for_the_polls_and_the_engine_and_the_api_has_half_of_it() {
        for (set, expected) in [(1, [1, 1, 1]), (2, [2, 2, 1]), (5, [5, 5, 3])] {
            let made = runtimes(&format!("runtime: {{worker_threads: {set}}}\n"));
            assert_eq!(threads(&made), expected);
            made.shutdown(Duration::ZERO);
        }
    }

    /// The point of it all: with every thread of the API and of the engine busy, the polls go on.
    #[test]
    fn a_poll_does_not_wait_for_the_api_or_the_engine() {
        let made = runtimes("runtime: {worker_threads: 1}\n");
        let lanes = made.lanes();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        let may_go_on = std::sync::Arc::new(std::sync::Mutex::new(may_go_on));
        let (begun, has_begun) = std::sync::mpsc::channel();
        for runtime in [&lanes.api, made.engine.handle()] {
            let (begun, may_go_on) = (begun.clone(), may_go_on.clone());
            runtime.spawn(async move {
                begun.send(()).unwrap();
                let _ = may_go_on.lock().unwrap().recv(); // the thread, not the task, waits
            });
        }
        let limit = Duration::from_secs(20);
        (0..2).for_each(|_| has_begun.recv_timeout(limit).expect("both are busy"));
        let (polled, was_polled) = std::sync::mpsc::channel();
        lanes.polls.spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            polled.send(()).unwrap();
        });
        was_polled.recv_timeout(limit).expect("the poll has threads and a timer of its own");
        drop(go_on);
        made.shutdown(limit);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_threads_of_the_api_stand_lower_and_no_others() {
        let made = runtimes("runtime: {worker_threads: 2}\n");
        let lanes = made.lanes();
        let nice = || rustix::process::getpriority_process(None).unwrap();
        let here = nice();
        let of = |runtime: &Handle, on_a_worker: bool| {
            let (say, said) = std::sync::mpsc::channel();
            let ask = move || say.send(nice()).unwrap();
            runtime.spawn(async move {
                if on_a_worker {
                    ask();
                } else {
                    tokio::task::spawn_blocking(ask).await.unwrap();
                }
            });
            said.recv_timeout(Duration::from_secs(20)).unwrap()
        };
        for on_a_worker in [true, false] {
            assert_eq!(of(&lanes.polls, on_a_worker), here);
            assert_eq!(of(made.engine.handle(), on_a_worker), here);
            assert_eq!(of(&lanes.api, on_a_worker), (here + API_NICE).min(19));
        }
        made.shutdown(Duration::from_secs(20));
    }
}
