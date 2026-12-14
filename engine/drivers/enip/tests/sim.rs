//! The driver against the testkit's EtherNet/IP device: identity, reads of assemblies and attributes, one request per object,
//! qualities, refusals, a lost connection, a device that hangs. Only reads may reach the device: every test ends by checking
//! its counters.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use opencap_core::config::{DType, Device, Tag};
use opencap_core::driver::{Driver, DriverError};
use opencap_core::value::{Quality, TagValue, Value};
use opencap_driver_enip::EnipDriver;
use opencap_testkit::{EnipOptions, EnipSim};

fn device(port: u16, tags: Vec<Tag>) -> Device {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let name = format!("D{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let mut d = Device::new(&format!("IO/{name}"), "IO", &name, "enip", "127.0.0.1", i64::from(port), tags);
    (d.scan_ms, d.min_scan_ms, d.timeout_ms) = (200, 100, 400);
    d
}

fn tag(name: &str, address: &str, dtype: DType) -> Tag {
    Tag::new(name, address, dtype)
}

async fn drive() -> EnipSim {
    let sim = EnipSim::start(EnipOptions::default()).await.unwrap();
    let mut a = vec![0u8; 16];
    a[0..2].copy_from_slice(&0x0083u16.to_le_bytes());
    a[2..6].copy_from_slice(&1450.5f32.to_le_bytes());
    a[6..10].copy_from_slice(&123_456u32.to_le_bytes());
    a[10..12].copy_from_slice(&(-7i16).to_le_bytes());
    a[12] = 0b0000_0101;
    sim.set_assembly(100, &a);
    sim.set_assembly(101, &[1, 2, 3, 4]);
    sim.set_attribute(0x0F, 7, 1, &[5, b'P', b'u', b'm', b'p', b'1']);
    sim.set_attribute(0x0F, 7, 2, &1200u16.to_le_bytes());
    sim.set_attribute(0x0F, 7, 3, &[3, 0, b'a', b'b', b'c']);
    sim
}

async fn read_all(d: &mut EnipDriver, tags: &[Tag]) -> Result<HashMap<String, TagValue>, DriverError> {
    let refs: Vec<&Tag> = tags.iter().collect();
    let plan = d.plan(&refs);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    let mut out = HashMap::new();
    for b in &plan.blocks {
        out.extend(d.read(b.as_ref()).await?);
    }
    Ok(out)
}

fn good(v: &HashMap<String, TagValue>, name: &str) -> Value {
    let t = &v[name];
    assert_eq!(t.quality, Quality::Good, "{name}: {t:?}");
    t.value.clone().unwrap()
}

#[tokio::test]
async fn reads_an_assembly_and_attributes_with_one_request_per_object() {
    let sim = drive().await;
    let tags = vec![
        tag("Status", "asm:100", DType::Uint16),
        tag("Speed", "asm:100+2", DType::Float32),
        tag("Count", "asm:100+6", DType::Uint32),
        tag("Temp", "asm:100+10", DType::Int16),
        tag("Run", "asm:100+12.0", DType::Bool),
        tag("Fault", "asm:100+12.1", DType::Bool),
        tag("Alarm", "asm:100+12.2", DType::Bool),
        tag("Out", "asm:101+1", DType::Uint8),
        tag("Name", "attr:0x0F/7/1", DType::String),
        tag("Rpm", "attr:0x0F/7/2", DType::Uint16),
        tag("Long", "attr:0x0F/7/3:string", DType::String),
        tag("Vendor", "attr:1/1/1", DType::Uint16),
        tag("Model", "all:1/1+14", DType::String),
    ];
    let mut d = EnipDriver::new(&device(sim.port(), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read_all(&mut d, &tags).await.unwrap();
    assert_eq!(good(&v, "Status"), Value::Int(0x83));
    assert_eq!(good(&v, "Speed"), Value::Float(1450.5));
    assert_eq!(good(&v, "Count"), Value::Int(123_456));
    assert_eq!(good(&v, "Temp"), Value::Int(-7));
    assert_eq!(
        (good(&v, "Run"), good(&v, "Fault"), good(&v, "Alarm")),
        (Value::Bool(true), Value::Bool(false), Value::Bool(true))
    );
    assert_eq!(good(&v, "Out"), Value::Int(2));
    assert_eq!(good(&v, "Name"), Value::Str("Pump1".into()));
    assert_eq!(good(&v, "Rpm"), Value::Int(1200));
    assert_eq!(good(&v, "Long"), Value::Str("abc".into()));
    assert_eq!(good(&v, "Vendor"), Value::Int(1));
    assert_eq!(good(&v, "Model"), Value::Str("PowerFlex 525".into()));
    // seven assembly tags and the rest: assembly 100, assembly 101, three attributes of 0x0F/7, the Vendor attribute and the Identity instance
    let reads = sim.reads();
    assert_eq!(reads.len(), 7, "{reads:?}");
    assert!(reads.contains(&(0x0E, 4, 100, 3)) && reads.contains(&(0x01, 1, 1, 0)));
    let c = sim.counters();
    assert_eq!((c.not_reads(), c.bad_session, c.sessions), (0, 0, 1), "{c:?}");
    assert_eq!(sim.services().keys().copied().collect::<Vec<_>>(), [0x01, 0x0E]);
    d.close().await;
}

#[tokio::test]
async fn a_change_in_the_device_shows_at_the_next_read() {
    let sim = drive().await;
    let tags = vec![tag("Out", "asm:101+0", DType::Uint32)];
    let mut d = EnipDriver::new(&device(sim.port(), tags.clone())).unwrap();
    d.connect().await.unwrap();
    assert_eq!(good(&read_all(&mut d, &tags).await.unwrap(), "Out"), Value::Int(0x0403_0201));
    sim.set_assembly(101, &[9, 0, 0, 0]);
    assert_eq!(good(&read_all(&mut d, &tags).await.unwrap(), "Out"), Value::Int(9));
    assert_eq!(sim.counters().not_reads(), 0);
}

#[tokio::test]
async fn what_the_device_refuses_is_a_quality_not_an_error() {
    let sim = drive().await;
    sim.refuse_attribute(0x0F, 7, 2, 0x0F);
    let tags = vec![
        tag("NoAttr", "attr:0x0F/7/9", DType::Uint16),
        tag("NoInstance", "attr:0x0F/8/1", DType::Uint16),
        tag("NoClass", "attr:0x64/1/1", DType::Uint16),
        tag("Denied", "attr:0x0F/7/2", DType::Uint16),
        tag("Short", "asm:101+2", DType::Uint32),
        tag("Fine", "asm:101", DType::Uint8),
    ];
    let mut d = EnipDriver::new(&device(sim.port(), tags.clone())).unwrap();
    d.connect().await.unwrap();
    let v = read_all(&mut d, &tags).await.unwrap();
    assert_eq!(v["NoAttr"].quality, Quality::BadConfig, "attribute not supported");
    assert_eq!(v["NoInstance"].quality, Quality::BadConfig, "object does not exist");
    assert_eq!(v["NoClass"].quality, Quality::BadConfig, "path destination unknown");
    assert_eq!(v["Denied"].quality, Quality::BadConfig, "privilege violation");
    assert_eq!(v["Short"].quality, Quality::BadDecode, "the device sent 4 bytes and the tag needs bytes 2 to 6");
    assert_eq!(good(&v, "Fine"), Value::Int(1));
    assert_eq!(sim.counters().not_reads(), 0);
}

#[tokio::test]
async fn identity_comes_from_the_identity_object() {
    let sim = drive().await;
    let mut d = EnipDriver::new(&device(sim.port(), vec![])).unwrap();
    assert!(d.identity().await.is_empty(), "not connected: empty, no error");
    d.connect().await.unwrap();
    let i = d.identity().await;
    assert_eq!(i["model"], "PowerFlex 525");
    assert_eq!(i["firmware"], "3.011");
    assert_eq!(i["vendor_id"], 1);
    assert_eq!(i["product_code"], 43);
    assert_eq!(sim.reads(), [(0x01, 1, 1, 0)]);
    assert_eq!(sim.counters().not_reads(), 0);
}

#[tokio::test]
async fn a_device_that_does_not_answer_closes_the_connection_and_the_worker_reconnects() {
    let sim = drive().await;
    let tags = vec![tag("Out", "asm:101", DType::Uint8)];
    let mut d = EnipDriver::new(&device(sim.port(), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.silence(true);
    let started = std::time::Instant::now();
    let e = read_all(&mut d, &tags).await.unwrap_err();
    assert!(matches!(e, DriverError::ConnectionLost(_)), "{e:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(!d.connected());
    sim.silence(false);
    d.connect().await.unwrap();
    assert_eq!(good(&read_all(&mut d, &tags).await.unwrap(), "Out"), Value::Int(1));
    assert_eq!(sim.counters().sessions, 2);
}

#[tokio::test]
async fn a_closed_connection_is_a_lost_connection() {
    let sim = drive().await;
    let tags = vec![tag("Out", "asm:101", DType::Uint8)];
    let mut d = EnipDriver::new(&device(sim.port(), tags.clone())).unwrap();
    d.connect().await.unwrap();
    sim.close_connections();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let e = read_all(&mut d, &tags).await.unwrap_err();
    assert!(matches!(e, DriverError::ConnectionLost(_)), "{e:?}");
    assert!(!d.connected());
}

#[tokio::test]
async fn nothing_listens_is_a_lost_connection() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let mut d = EnipDriver::new(&device(port, vec![])).unwrap();
    assert!(matches!(d.connect().await, Err(DriverError::ConnectionLost(_))));
}

#[test]
fn bad_params_are_refused_when_the_device_is_built() {
    let mut dev = device(44818, vec![]);
    dev.params.insert("max_reply_bytes".into(), serde_json::json!(5));
    assert!(EnipDriver::new(&dev).err().unwrap().contains("max_reply_bytes"));
    dev.params.insert("max_reply_bytes".into(), serde_json::json!("big"));
    assert!(EnipDriver::new(&dev).is_err());
}
