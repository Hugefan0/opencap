//! Long actions (#132, D-784): a `POST` that says `Prefer: respond-async` is answered with 202 and a job, and
//! `GET /api/v1/jobs/{id}` says how it went. A job runs in a task of its own, so it does not end with the request
//! that started it (D-724). Jobs are in memory only. A finished one is kept for `ttl_s` and is then gone.
//!
//! What a job changes, it changes through the configuration writer, which audits it; no job does so today.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use opentag_core::config::Permission;
use opentag_core::sync::lock;
use opentag_shared::child::new_secret;

/// Jobs of one action that run at once. One more is told to come back (429).
pub(crate) const RUNNING_PER_ACTION: usize = 4;
/// Finished jobs of one action that are held; the oldest goes first. A result of a browse can be megabytes.
pub(crate) const KEPT_PER_ACTION: usize = 16;
/// What the `Retry-After` of a 429 says.
pub(crate) const RETRY_AFTER_S: u64 = 2;
pub(crate) const TTL_DEFAULT_S: u64 = 30;
pub(crate) const TTL_MAX_S: u64 = 300;

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Browse,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Self::Browse => "browse",
        }
    }

    /// What it takes to start one, and to read how it went.
    pub fn permission(self) -> Permission {
        match self {
            Self::Browse => Permission::ProbeDevices,
        }
    }
}

/// Who asked for a job, and about what.
#[derive(Debug, Clone)]
pub(crate) struct Asked {
    pub action: Action,
    pub name: String,
    pub person: u64,
    /// The device it is about, whose station says who may read it. `None`: a device that is not saved.
    pub device: Option<String>,
    pub ttl_s: u64,
}

#[derive(Debug, Clone)]
enum State {
    Running,
    Done(Arc<Value>),
    Failed(String),
}

#[derive(Debug, Clone)]
struct Job {
    asked: Asked,
    /// The order they were started in.
    number: u64,
    state: State,
}

/// A job as it is now.
pub(crate) struct Found {
    id: String,
    pub asked: Asked,
    state: State,
}

impl Found {
    /// `{id, href, action, device, started_by, ttl_s, state, error, result}`.
    pub fn document(&self) -> Value {
        let (state, error, result) = match &self.state {
            State::Running => ("running", None, None),
            State::Done(result) => ("done", None, Some(result.as_ref())),
            State::Failed(why) => ("failed", Some(why), None),
        };
        json!({"id": self.id, "href": href(&self.id), "action": self.asked.action.name(), "device": self.asked.device,
               "started_by": self.asked.name, "ttl_s": self.asked.ttl_s, "state": state, "error": error,
               "result": result})
    }
}

pub(crate) fn href(id: &str) -> String {
    format!("/api/v1/jobs/{id}")
}

#[derive(Debug)]
pub(crate) enum NotStarted {
    /// As many of this action run as may.
    Busy,
    /// The system has no random numbers for an id.
    NoId(std::io::Error),
}

#[derive(Default)]
struct Held {
    jobs: BTreeMap<String, Job>,
    started: u64,
}

#[derive(Default, Clone)]
pub(crate) struct Jobs(Arc<Mutex<Held>>);

impl Jobs {
    /// Start `work` and give back the job, which is running.
    pub fn start(
        &self,
        asked: Asked,
        work: impl Future<Output = Result<Value, String>> + Send + 'static,
    ) -> Result<Found, NotStarted> {
        let id = new_secret().map_err(NotStarted::NoId)?;
        {
            let mut held = lock(&self.0);
            let of_action = |job: &&Job| job.asked.action == asked.action;
            let running = held.jobs.values().filter(of_action).filter(|j| matches!(j.state, State::Running)).count();
            if running >= RUNNING_PER_ACTION {
                return Err(NotStarted::Busy);
            }
            while held.jobs.values().filter(of_action).count() - running >= KEPT_PER_ACTION {
                let finished = held.jobs.iter().filter(|(_, j)| of_action(j) && !matches!(j.state, State::Running));
                let Some(oldest) = finished.min_by_key(|(_, j)| j.number).map(|(id, _)| id.clone()) else { break };
                held.jobs.remove(&oldest);
            }
            held.started += 1;
            let job = Job { asked: asked.clone(), number: held.started, state: State::Running };
            held.jobs.insert(id.clone(), job);
        }
        let (held, key, ttl) = (self.0.clone(), id.clone(), Duration::from_secs(asked.ttl_s));
        tokio::spawn(async move {
            // in a task of its own, so that a panic is a job that failed and not one that runs for ever
            let state = match tokio::spawn(work).await {
                Ok(Ok(result)) => State::Done(Arc::new(result)),
                Ok(Err(why)) => State::Failed(why),
                Err(_) => State::Failed("the job broke off; the log of the engine says why".into()),
            };
            if let Some(job) = lock(&held).jobs.get_mut(&key) {
                job.state = state;
            }
            tokio::time::sleep(ttl).await;
            lock(&held).jobs.remove(&key);
        });
        Ok(Found { id, asked, state: State::Running })
    }

    pub fn get(&self, id: &str) -> Option<Found> {
        let held = lock(&self.0);
        let job = held.jobs.get(id)?;
        Some(Found { id: id.into(), asked: job.asked.clone(), state: job.state.clone() })
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;
    use tokio::time::advance;

    use super::*;

    fn asked(ttl_s: u64) -> Asked {
        Asked { action: Action::Browse, name: "ann".into(), person: 1, device: Some("L/PLC".into()), ttl_s }
    }

    /// Let the tasks of the jobs run as far as they can.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    fn state(jobs: &Jobs, id: &str) -> Option<Value> {
        jobs.get(id).map(|job| job.document()["state"].clone())
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_job_is_kept_for_its_ttl_and_then_gone() {
        let jobs = Jobs::default();
        let (go, may) = oneshot::channel::<()>();
        let work = async move {
            may.await.map_err(|e| e.to_string())?;
            Ok(json!({"nodes": []}))
        };
        let id = jobs.start(asked(30), work).unwrap().id;
        advance(Duration::from_secs(3600)).await;
        assert_eq!(state(&jobs, &id), Some(json!("running")), "the ttl counts from the end");
        go.send(()).unwrap();
        settle().await;
        assert_eq!(jobs.get(&id).unwrap().document()["result"], json!({"nodes": []}));
        advance(Duration::from_secs(29)).await;
        settle().await;
        assert_eq!(state(&jobs, &id), Some(json!("done")));
        advance(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(state(&jobs, &id), None);
    }

    #[tokio::test(start_paused = true)]
    async fn one_job_more_than_the_limit_is_refused_until_one_has_ended() {
        let jobs = Jobs::default();
        let mut go = Vec::new();
        for _ in 0..RUNNING_PER_ACTION {
            let (tx, rx) = oneshot::channel::<()>();
            go.push(tx);
            jobs.start(asked(30), async move { rx.await.map(|()| Value::Null).map_err(|e| e.to_string()) }).unwrap();
        }
        assert!(matches!(jobs.start(asked(30), async { Ok(Value::Null) }), Err(NotStarted::Busy)));
        go.pop().unwrap().send(()).unwrap();
        settle().await;
        assert!(jobs.start(asked(30), async { Ok(Value::Null) }).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn the_oldest_finished_job_makes_room_and_a_job_that_panics_has_failed() {
        let jobs = Jobs::default();
        let broken = jobs.start(asked(300), async { panic!("a driver") }).unwrap().id;
        settle().await;
        assert_eq!(state(&jobs, &broken), Some(json!("failed")));
        let mut ids = Vec::new();
        for _ in 0..KEPT_PER_ACTION {
            ids.push(jobs.start(asked(300), async { Ok(Value::Null) }).unwrap().id);
            settle().await;
        }
        assert_eq!(state(&jobs, &broken), None, "the oldest");
        assert!(ids.iter().all(|id| state(&jobs, id).is_some()));
    }
}
