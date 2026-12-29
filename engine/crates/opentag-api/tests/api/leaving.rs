//! A client that closes its connection before it has its answer (D-724). The server drops the future of the answer then,
//! at whatever `await` it has come to; a test does the same when it aborts its request.

use std::future::IntoFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use opentag_api::{router, ApiOptions, EngineView};
use opentag_testkit::wait::eventually;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::client::{people, Api, ADMIN};

/// An engine whose reload waits for the test.
struct Slow {
    begun: AtomicBool,
    go_on: Semaphore,
    done: AtomicBool,
}

impl Slow {
    fn new() -> Arc<Self> {
        Arc::new(Self { begun: AtomicBool::new(false), go_on: Semaphore::new(0), done: AtomicBool::new(false) })
    }
}

#[async_trait]
impl EngineView for Slow {
    async fn reload_by(&self, _who: &str, _via: &str) -> Result<Value, String> {
        self.begun.store(true, Ordering::SeqCst);
        self.go_on.acquire().await.unwrap().forget();
        self.done.store(true, Ordering::SeqCst);
        Ok(json!({"reloaded": true}))
    }

    async fn test_device(&self, _device: Value) -> Result<Value, String> {
        panic!("a fault in the engine");
    }
}

#[tokio::test]
async fn a_reload_runs_to_its_end_without_its_client() {
    let engine = Slow::new();
    let api = Api::bare(engine.clone(), people());
    let client = tokio::spawn(api.post("/api/v1/reload").by(ADMIN).into_future());
    eventually("the reload has begun", 20, || engine.begun.load(Ordering::SeqCst)).await;
    client.abort();
    assert!(client.await.is_err(), "the client is gone");
    engine.go_on.add_permits(1);
    eventually("the reload has come to its end", 20, || engine.done.load(Ordering::SeqCst)).await;
}

/// Its task is not the one of the connection, so the client gets an answer.
#[tokio::test]
async fn a_panic_is_an_answer() {
    let api = Api::bare(Slow::new(), people());
    let said = api.post("/api/v1/devices/test").by(ADMIN).json(json!({})).await.expect(500);
    assert_eq!(said["detail"], "the request failed, a fault of the engine: its output says where");
}

/// An engine that says on which thread it was asked.
struct Whereabouts;

fn here() -> Value {
    json!(std::thread::current().name())
}

#[async_trait]
impl EngineView for Whereabouts {
    async fn reload_by(&self, _who: &str, _via: &str) -> Result<Value, String> {
        Ok(json!({"thread": here(), "task": tokio::spawn(async { here() }).await.unwrap()}))
    }

    fn readiness(&self) -> Value {
        json!({"ready": true, "thread": here()})
    }
}

/// What changes something runs with the engine, and so does all that it starts; what is read does not (D-789).
#[test]
fn a_change_runs_on_the_runtime_of_the_engine_and_a_read_does_not() {
    let runtime = |name: &str| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name(name).enable_all().build().unwrap()
    };
    let (engine, serving) = (runtime("the-engine"), runtime("the-api"));
    let options = ApiOptions { engine: Some(engine.handle().clone()), ..Default::default() };
    let api = Api::new(router(Arc::new(Whereabouts), people(), options));
    let asked = serving.spawn(async move {
        let changed = api.post("/api/v1/reload").by(ADMIN).await.expect(200);
        (changed, api.get("/health/ready").await.expect(200))
    });
    let (changed, read) = serving.block_on(asked).unwrap();
    assert_eq!((&changed["thread"], &changed["task"]), (&json!("the-engine"), &json!("the-engine")), "{changed}");
    assert_eq!(read["thread"], "the-api");
}
