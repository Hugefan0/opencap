//! A small IEC 60870-5-104 station for trying the web UI by hand: `cargo run -p opentag-testkit --example iec104_sim`.
//! Prints `listening on 127.0.0.1:<port>` and serves until it is killed. Common address 47 (a feeder: a temperature, a
//! current, a breaker, a switch, an energy counter, one not topical value) and common address 48 (a pump). A temperature
//! is also sent spontaneously every half second. Loopback only. With `-- redundant` the station has two ports and data
//! transfer on one connection at a time, for trying a redundancy group.

use std::time::Duration;

use opentag_testkit::iec104::{Data, Point, NT};
use opentag_testkit::Iec104Sim;

#[tokio::main]
async fn main() {
    let redundant = std::env::args().nth(1).as_deref() == Some("redundant");
    let sim = if redundant { Iec104Sim::start_redundant(2, None).await } else { Iec104Sim::start().await };
    let sim = sim.expect("bind a loopback port");
    sim.set(47, 1001, Point::new(Data::Float(21.5)));
    sim.set(47, 1002, Point::new(Data::Float(12.25)));
    sim.set(47, 1003, Point::new(Data::Single(true)));
    sim.set(47, 1004, Point::new(Data::Double(2)));
    sim.set(47, 1005, Point::new(Data::Counter(123_456)));
    sim.set(47, 1006, Point::new(Data::Float(3.5)).with_quality(NT));
    sim.set(47, 1007, Point::new(Data::Scaled(-1234)));
    sim.set(48, 1, Point::new(Data::Float(1450.0)));
    sim.set(48, 2, Point::new(Data::Single(false)));
    println!("listening on 127.0.0.1:{}", sim.port());
    if redundant {
        println!("listening on 127.0.0.1:{}", sim.port_of(1));
    }
    let mut n = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        n += 1;
        sim.spontaneous(47, 1001, Point::new(Data::Float(21.5 + (n % 10) as f32 * 0.1)));
    }
}
