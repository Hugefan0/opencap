# Stress test: how many tags before something gives

Measured on 2026-12-16 with `tests/stress/stress.py` (the script is in the repository, so you can repeat it on your own
hardware). **These are one machine's numbers**: a 4 vCPU Intel Xeon at 2.3 GHz with 15 GB of RAM, Linux, the release build of
`opencap-engine`. The broker (Mosquitto 2.0.18), the Modbus slave and the measuring script ran on the **same machine**, so they
took CPU from the engine. A bigger machine, a real network and real devices will give different numbers; no PLC was involved.

Each step writes a project, starts the engine with MQTT publishing on, waits for the first complete scan, warms up for 10 s and
then measures 20 s. A step is marked **broken** when the engine dies, does not get ready, misses its scan period (overruns),
serves tags that are not good quality, falls behind on MQTT publishing (the outbox grows) or needs more RAM than the limit set.

**MQTT publishing was measured again on 2026-12-17**, after the drain was changed from a stop-and-wait window to a sliding
window (D-620): the same machine type (4 vCPU Xeon 2.3 GHz, Mosquitto 2.0.18 as the script configures it: queue limits off and `set_tcp_nodelay` not set, so Nagle's algorithm is on), the release build,
`--tags-per-device 100`. Other builds were running on the machine during these steps (load average 4 to 6 on 4 cores), so
the numbers are lower bounds. The rows measured on 2026-12-16 that were not repeated are marked in the tables.

```bash
python3 tests/stress/stress.py <opencap-engine> --kind sim --tags-per-device 1000 --steps 100000,250000,500000,1000000
python3 tests/stress/stress.py <opencap-engine> --kind modbus --tags-per-device 500 --steps 25000,100000,250000
```

## Where it breaks, in short

| Limit | Where | What happens |
|---|---|---|
| **MQTT publishing** | **at least 4,100 messages per second** through the store-and-forward outbox (QoS 1, in order, a sliding window of `mqtt.max_inflight` = 64, Mosquitto without `set_tcp_nodelay` on the same machine). Until 2026-12-16 it was **about 720** (stop-and-wait windows of 32) | At 100 tags per device and a 1 s publish interval it kept up with 3,000 devices (2,979 messages/s, no growth of the outbox). At 400,000 tags (4,000 devices) it published 4,100 messages/s and the backlog fell, but polling had already fallen behind; at 500,000 tags (5,000 devices) the outbox grew by 23,477 messages in 20 s while it published 3,845 messages/s. Which of the engine, Mosquitto and the shared machine is the limit there was not investigated. Over a link with a round trip time `T` the rate is at most `max_inflight` / `T`. |
| **Polling, simulator, 1 s scan** | **500,000 tags works**, 1,000,000 does not | At 1,000,000 tags (1000 devices of 1000) 16,189 scans overran in 20 s, the p99 cycle was 2 s and the engine used 11 GB of RAM. |
| **Polling, 100 ms scan** | 100,000 tags works, **250,000 does not** | 1,185 of 2,500 cycles per second were completed. |
| **One device with many tags** | 250,000 tags on one device works, **500,000 do not** (3 overruns, p99 2 s) | The API's value list of such a device takes 0.8 s at 250,000 and 1.5 s at 500,000 tags. |
| **Memory** | **about 11 to 12 KB of RAM per tag**, linearly | 100,000 tags use 1.1 GB, 500,000 use 5.5 GB, 1,000,000 use 11 GB. This is the limit that decides the size of the machine. |
| **Modbus TCP on loopback** | 250,000 tags (500 devices, 4,000 requests/s) works, **500,000 do not** | The engine used about 1 core; the Python test slave had reached about 5,000 requests/s, so this limit is **at least partly the test slave**, not the engine. |

## Simulator driver, 1 s scan, 100 tags per device

| Tags | Devices | Ready | CPU (cores) | RAM | Poll cycles/s (expected) | p99 cycle | MQTT msgs/s | Outbox growth in 20 s | Result |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 25,000 (2026-12-16) | 250 | 0.5 s | 0.12 | 315 MB | 250 (250) | 0.05 s | 248 | 30 | ok |
| 50,000 (2026-12-16) | 500 | 0.7 s | 0.22 | 604 MB | 500 (500) | 0.05 s | 498 | 30 | ok |
| 100,000 | 1,000 | 2.3 s | 0.35 | 1,182 MB | 997 (1,000) | 0.25 s | 997 | 0 | ok (2026-12-16 with the old drain: 722 messages/s and **5,536** growth, **MQTT behind**) |
| 200,000 | 2,000 | 5.9 s | 0.71 | 2,328 MB | 2,007 (2,000) | 0.5 s | 1,986 | 0 | ok |
| 300,000 | 3,000 | 6.9 s | 1.05 | 3,354 MB | 2,979 (3,000) | 0.5 s | 2,979 | 0 | ok |
| 400,000 | 4,000 | 7.4 s | 1.39 | 4,564 MB | **3,425** (4,000) | **2.0 s** | 4,100 | -2,600 (backlog draining) | **63,762 overruns** (polling) |
| 500,000 | 5,000 | 12.9 s | 1.34 | 6,156 MB | **1,987** (5,000) | **5.0 s** | 3,845 | **23,477** | **overruns, MQTT behind** |

The 100,000-tag step is the one of 2026-12-16 repeated with the same command
(`stress.py <engine> --kind sim --tags-per-device 100 --steps 100000 --warm 10 --sample 20 --keep-going`); the 200,000 to 500,000
steps (`--max-rss-mb 8000` for the last two) are new. The last two rows break on polling first: the engine's cycles fall behind
before the outbox does, and at 500,000 tags both.

## Simulator driver, 1 s scan, 1,000 tags per device

| Tags | Devices | Ready | CPU (cores) | RAM | Poll cycles/s (expected) | p99 cycle | MQTT msgs/s | Result |
|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 100,000 | 100 | 1.4 s | 0.23 | 1,161 MB | 100 (100) | 0.1 s | 100 | ok |
| 250,000 | 250 | 3.4 s | 0.58 | 2,856 MB | 250 (250) | 0.25 s | 250 | ok |
| 500,000 | 500 | 7.7 s | 1.12 | 5,491 MB | 502 (500) | 0.5 s | 499 | ok |
| 1,000,000 | 1,000 | 15.5 s | 2.03 | 10,986 MB | **862** (1,000) | **2.0 s** | 558 | **overruns, MQTT behind, RAM** |

## Simulator driver, 100 ms scan, 1,000 tags per device

| Tags | Devices | CPU (cores) | RAM | Poll cycles/s (expected) | p99 cycle | Result |
|---:|---:|---:|---:|---:|---:|---|
| 25,000 | 25 | 0.30 | 306 MB | 250 (250) | 0.05 s | ok |
| 50,000 | 50 | 0.58 | 600 MB | 500 (500) | 0.05 s | ok |
| 100,000 | 100 | 0.97 | 1,129 MB | 999 (1,000) | 0.1 s | ok |
| 250,000 | 250 | 1.53 | 2,790 MB | **1,185** (2,500) | 0.25 s | **23,713 overruns** |

## One device with all the tags (simulator, 1 s scan)

| Tags | Ready | CPU (cores) | RAM | p99 cycle | API value list | Result |
|---:|---:|---:|---:|---:|---:|---|
| 10,000 | 0.5 s | 0.02 | 150 MB | 0.05 s | 23 ms | ok |
| 100,000 | 1.5 s | 0.21 | 1,183 MB | 0.25 s | 237 ms | ok |
| 250,000 | 3.9 s | 0.67 | 2,810 MB | 0.5 s | 794 ms | ok |
| 500,000 | 9.2 s | 1.44 | 5,452 MB | 2.0 s | 1,499 ms | **3 overruns** |

## Modbus TCP over loopback, 1 s scan, 500 tags per device (float32)

| Tags | Devices | Modbus requests/s | CPU (cores) | RAM | Poll cycles/s (expected) | p99 cycle | Result |
|---:|---:|---:|---:|---:|---:|---:|---|
| 5,000 | 10 | 91 | 0.01 | 87 MB | 10 (10) | 0.05 s | ok |
| 25,000 | 50 | 454 | 0.06 | 319 MB | 50 (50) | 0.05 s | ok |
| 50,000 | 100 | 897 | 0.13 | 615 MB | 100 (100) | 0.25 s | ok |
| 100,000 | 200 | 1,723 | 0.23 | 1,171 MB | 200 (200) | 0.25 s | ok |
| 250,000 | 500 | 4,024 | 0.57 | 2,937 MB | 500 (500) | 1.0 s | ok (the p99 reaches the scan period) |
| 500,000 | 1,000 | 4,997 | 0.96 | 5,857 MB | **699** (1,000) | 2.0 s | **14,000 overruns** (the slave is at its limit too) |
| 750,000 | 1,500 | 4,587 | 1.14 | 8,655 MB | **673** (1,500) | 5.0 s | **13,500 overruns** |

No tag was ever served with bad quality in any step, and no device went offline: the engine fell behind (late scans, a growing
outbox) before it failed.

## The web UI under load

The browser run `tests/ui/explore_large.js` opens every page of the web UI on a node with the OPC UA server, the Modbus TCP
server, the IEC 104 server and the DNP3 outstation all on, a live broker, an alarm and a derived tag. With 100,000 tags in
500 devices every page showed in under 400 ms and the browser logged no error; the engine used 1.6 GB. The API took 411 ms for
the device list and 84 ms for the project at that size.

## The OPC UA server at 100,000 tags

The OPC UA server was measured on its own with `engine/north/opcua/tests/scale.rs` (the async-opcua client in the same process, a
release build): 100,000 tags are built in about 0.4 s, a client browses the whole tree in 0.4 to 0.6 s, reads 10,000 nodes in 15 ms
and subscribes to all 100,000 tags at 58,000 notifications a second; memory is 1.9 KB a node. The full table is in
[northbound/opcua-server/gaps.md](northbound/opcua-server/gaps.md). One request was slow and is not any more:
**translating 200 browse paths into one folder of 100,000 tags** (what a SCADA that resolves its tag list by path does when it
connects) took **13.8 to 15.7 s** because the stack's node manager walks every child of the folder for every path, and takes
**78 to 119 ms** with the folder's index (D-600; four runs of the walk and six of the index, 2026-12-17, the 4 vCPU Xeon 2.3 GHz of the other tables, release
build). The index of that folder holds 14.3 MB. It is built the first time a path goes through a folder of 32 or more references.
Repeat it with `cargo test --release -p opencap-north-opcua --test scale -- --ignored --nocapture --exact
one_flat_device_of_a_hundred_thousand_tags`, and with `OPENCAP_SCALE_PLAIN_TRANSLATE=1` for the stack's own walk.

## What to do with this

- Plan **about 12 KB of RAM per tag** and keep below half of the machine's RAM.
- The MQTT outbox is no longer the first limit on this machine: it drained 3,000 devices publishing every second without a
  backlog. Its rate is at most `mqtt.max_inflight` / round trip time, so over a WAN or a satellite link raise
  `max_inflight` (AWS IoT Core allows 100 unacknowledged QoS 1 messages per connection) or **publish fewer, larger messages**
  (more tags per device, a longer `interval_ms`); `mqtt_inflight` at `max_inflight` while the backlog does not fall says the
  window is the limit. A Mosquitto that you run yourself should have `set_tcp_nodelay true` in `mosquitto.conf`.
- Measure on your own hardware with the script above before you size a production node. The numbers here carry no promise.
