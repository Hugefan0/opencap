//! Stopping the plugin: the shutdown token ends the server too, and both can be ready when the plugin's loop looks.
//! The server ending because it was told to is not "the server stopped on its own" (an error the runtime logged at every
//! shutdown that came while the loop was busy: found by the 100k-node run, `tests/scale.rs`).

mod common;

use std::time::Duration;

use common::*;
use opencap_core::value::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_plugin_stops_without_an_error_when_it_is_told_to_even_while_values_arrive() {
    for round in 0..40 {
        let mut r = rig(200, |c| c.update_ms = 10).await;
        while !r.status.running() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // values keep arriving, so the loop is usually inside a flush when the token is cancelled
        let writer = r.writers.remove(0);
        let feeder = tokio::spawn(async move {
            let names: Vec<String> = (0..200).map(|i| format!("G.T{i:04}")).collect();
            for n in 0..1_000i64 {
                let tv = good(Value::Int(n));
                let _ = writer.update(names.iter().map(|k| (k.as_str(), &tv)));
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(30 + (round % 7) * 3)).await;
        r.shutdown.cancel();
        let joined = tokio::time::timeout(Duration::from_secs(20), r.task).await.expect("the plugin did not stop");
        feeder.abort();
        assert!(joined.is_ok(), "round {round}: the plugin returned an error at shutdown");
    }
}
