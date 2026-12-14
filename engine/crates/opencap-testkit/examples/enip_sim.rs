//! A small EtherNet/IP device for trying the web UI by hand: `cargo run -p opencap-testkit --example enip_sim`.
//! Prints `listening on 127.0.0.1:<port>` and serves until it is killed. A drive's Identity object, an input assembly (100)
//! with a status word, a speed, a counter and some bits, an output-state assembly (101), and a parameter object (class
//! 0x0F) with a text attribute. Loopback only.

use std::time::Duration;

use opencap_testkit::{EnipOptions, EnipSim};

#[tokio::main]
async fn main() {
    let sim = EnipSim::start(EnipOptions::default()).await.expect("bind a loopback port");
    // assembly 100: status word, speed (REAL), counter (UDINT), temperature (INT, 0.1 degC), a byte of flags
    let mut data = vec![0u8; 16];
    data[0..2].copy_from_slice(&0x0083u16.to_le_bytes());
    data[2..6].copy_from_slice(&1450.0f32.to_le_bytes());
    data[8..10].copy_from_slice(&215i16.to_le_bytes());
    data[10] = 0b0000_0101;
    sim.set_assembly(100, &data);
    sim.set_assembly(101, &[0x01, 0x00, 0x2C, 0x01]);
    sim.set_attribute(0x0F, 7, 1, &[5, b'P', b'u', b'm', b'p', b'1']);
    sim.set_attribute(0x0F, 7, 2, &1200u16.to_le_bytes());
    println!("listening on 127.0.0.1:{}", sim.port());
    let mut n = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        n += 1;
        data[6..10].copy_from_slice(&n.to_le_bytes());
        data[2..6].copy_from_slice(&(1450.0 + (n % 10) as f32).to_le_bytes());
        data[8..10].copy_from_slice(&(215 + (n % 7) as i16).to_le_bytes());
        sim.set_assembly(100, &data);
    }
}
