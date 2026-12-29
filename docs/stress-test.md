# Stress test: how many tags before something gives

Measured with `tests/stress/stress.py` (the script is in the repository, so you can repeat it on your own hardware), first on
**2026-12-16** and again on **2026-12-17** after three changes: the MQTT drain became a sliding window (D-620 to D-623), the
north agents stopped keeping a copy of every tag (D-630 to D-633), and `Tag` got smaller. Both are shown where both were measured.
**These are one machine's numbers**: a 4 vCPU Intel Xeon at 2.3 GHz with 15 GB of RAM, Linux, the release build of
`opentag-engine`. The broker (Mosquitto 2.0.18 at its defaults, Nagle's algorithm on), the Modbus slave and the measuring script
ran on the **same machine**, so they took CPU from the engine. A bigger machine, a real network and real devices will give
different numbers; no PLC was involved.

Each step writes a project, starts the engine with MQTT publishing on, waits for the first complete scan, warms up for 10 s and
then measures 20 s. A step is marked **broken** when the engine dies, does not get ready, misses its scan period (overruns),
serves tags that are not good quality, falls behind on MQTT publishing (the outbox grows) or needs more RAM than the limit set.

```bash
python3 tests/stress/stress.py <opentag-engine> --kind sim --tags-per-device 1000 --steps 100000,250000,500000,1000000
python3 tests/stress/stress.py <opentag-engine> --kind modbus --tags-per-device 500 --steps 25000,100000,250000
tests/stress/memory_guard.sh <opentag-engine>        # 50,000 tags, fails above the memory per tag it allows
```

## Where it breaks, in short

| Limit | Before (2026-12-16) | Now (2026-12-17) |
|---|---|---|
| **Memory** | **11 to 12 KB per tag**: 100,000 tags 1.1 GB, 1,000,000 tags 11 GB | **about 2 KB per tag** (1.8 to 3.0 KB): 100,000 tags 0.2 GB, 1,000,000 tags **1.8 GB** |
| **MQTT publishing** (QoS 1, in order, store-and-forward outbox) | **about 720 messages/s** (windows of 32 with a stop between them; against Mosquitto's defaults the last acknowledgements of each window waited for a delayed ACK) | **at least 3,000 messages/s** with the outbox not growing (300,000 tags in 3,000 devices); the polling limit came first. Over a link with round trip time `T` the rate is at most `mqtt.max_inflight` (64) / `T` |
| **Polling, simulator, 1 s scan** | 500,000 tags work, **1,000,000 do not** (16,189 overruns, 11 GB) | 500,000 tags work; **1,000,000 almost do** (965 of 1,000 cycles per second, 1,568 overruns in 20 s, p99 cycle 2 s, 2.0 cores, 1.8 GB) |
| **Polling, 100 ms scan** | 100,000 tags work, **250,000 do not** | 100,000 tags work, **250,000 do not** (1,116 of 2,500 cycles per second): CPU bound, not changed |
| **One device with many tags** | 250,000 on one device work, 500,000 do not | the same: 250,000 work, **500,000 do not** (11 overruns, p99 2 s); the API's value list of such a device takes 0.8 s at 250,000 and 2.6 s at 500,000 tags |
| **Modbus TCP on loopback** | 250,000 tags (500 devices, 4,000 requests/s) work, **500,000 do not**; the Python test slave was at its limit too, so this is at least partly the test slave | not repeated |

What remains is CPU: the engine needs about 2 cores at 1,000,000 tags and a 1 s scan, and a 100 ms scan needs about five times the CPU of a 1 s scan at the same size (1.2 cores at 100,000 tags against 0.23).


## Simulator driver, 1 s scan, 100 tags per device (2026-12-17)

| Tags | Devices | Ready | CPU (cores) | RAM | KB/tag | Poll cycles/s (expected) | p99 cycle | MQTT msgs/s | Result |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 50,000 | 500 | 0.5 s | 0.21 | 145 MB | 2.98 | 499.6 (500) | 0.05 s | 499.6 | ok |
| 100,000 | 1,000 | 0.8 s | 0.49 | 256 MB | 2.62 | 998.3 (1000) | 0.25 s | 1033.9 | ok |
| 200,000 | 2,000 | 1.7 s | 0.85 | 475 MB | 2.43 | 1992.7 (2000) | 0.25 s | 1993.3 | ok |
| 300,000 | 3,000 | 2.6 s | 1.26 | 694 MB | 2.37 | 2984.4 (3000) | 0.5 s | 2984.4 | ok |

Before (2026-12-16, 100 tags per device): 100,000 tags in 1,000 devices needed 1,139 MB, published 722 messages/s and the outbox grew by 5,536 messages in 20 s (**MQTT behind**).


## Simulator driver, 1 s scan, 1,000 tags per device (2026-12-17)

| Tags | Devices | Ready | CPU (cores) | RAM | KB/tag | Poll cycles/s (expected) | p99 cycle | MQTT msgs/s | Result |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 100,000 | 100 | 0.7 s | 0.23 | 223 MB | 2.28 | 100 (100) | 0.05 s | 100 | ok |
| 250,000 | 250 | 1.8 s | 0.51 | 525 MB | 2.15 | 249.9 (250) | 0.25 s | 249.9 | ok |
| 500,000 | 500 | 3.3 s | 1.1 | 948 MB | 1.94 | 499.6 (500) | 0.5 s | 499.6 | ok |
| 1,000,000 | 1,000 | 6.7 s | 2.02 | 1,790 MB | 1.83 | 965.3 (1000) | 2.0 s | 998.3 | **1568 scan overruns; p99 poll cycle 2.0 s is longer than the 1000 ms scan** |

Before (2026-12-16): 100,000 tags 1,161 MB; 250,000 tags 2,856 MB; 500,000 tags 5,491 MB; 1,000,000 tags **10,986 MB** with 16,189 overruns.


## Simulator driver, 100 ms scan, 1,000 tags per device (2026-12-17)

| Tags | Devices | Ready | CPU (cores) | RAM | KB/tag | Poll cycles/s (expected) | p99 cycle | MQTT msgs/s | Result |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| 100,000 | 100 | 0.6 s | 1.18 | 241 MB | 2.47 | 1000 (1000) | 0.1 s | 100.4 | ok |
| 250,000 | 250 | 1.6 s | 1.64 | 517 MB | 2.12 | 1116.3 (2500) | 0.5 s | 249.8 | **22345 scan overruns; p99 poll cycle 0.5 s is longer than the 100 ms scan; only 1116.3 poll cycles/s of 2500.0 expected** |

Before (2026-12-16): 25,000 to 100,000 tags worked; 250,000 tags completed 1,185 of 2,500 cycles per second (23,713 overruns).


## One device with all the tags (simulator, 1 s scan, 2026-12-17)

| Tags | Ready | CPU (cores) | RAM | KB/tag | p99 cycle | API value list | Result |
|---:|---:|---:|---:|---:|---:|---:|---|
| 250,000 | 3.0 s | 0.86 | 600 MB | 2.46 | 1.0 s | 772 ms | ok |
| 500,000 | 5.1 s | 1.43 | 1,312 MB | 2.69 | 2.0 s | 2558 ms | **11 scan overruns; p99 poll cycle 2.0 s is longer than the 1000 ms scan** |
| 750,000 | 6.8 s | 1.62 | 1,516 MB | 2.07 | 5.0 s | 2838 ms | **10 scan overruns; p99 poll cycle 5.0 s is longer than the 1000 ms scan; only 0.5 poll cycles/s of 1.0 expected** |

Before (2026-12-16): 250,000 tags 2,810 MB; 500,000 tags 5,452 MB with 3 overruns.


## Modbus TCP over loopback, 1 s scan, 500 tags per device (float32), measured 2026-12-16

Not repeated after the changes of 2026-12-17; the memory per tag in these rows is the old figure.

| Tags | Devices | Modbus requests/s | CPU (cores) | RAM | Poll cycles/s (expected) | p99 cycle | Result |
|---:|---:|---:|---:|---:|---:|---:|---|
| 5,000 | 10 | 91.3 | 0.01 | 87 MB | 10 (10) | 0.05 s | ok |
| 25,000 | 50 | 454.2 | 0.06 | 319 MB | 50 (50) | 0.05 s | ok |
| 50,000 | 100 | 897.4 | 0.13 | 615 MB | 100 (100) | 0.25 s | ok |
| 100,000 | 200 | 1723 | 0.23 | 1,171 MB | 199.9 (200) | 0.25 s | ok |
| 250,000 | 500 | 4024.2 | 0.57 | 2,937 MB | 499.6 (500) | 1.0 s | ok |
| 500,000 | 1,000 | 4996.7 | 0.96 | 5,857 MB | 698.6 (1000) | 2.0 s | **14000 scan overruns; p99 poll cycle 2.0 s is longer than the 1000 ms scan; only 698.6 poll cycles/s of 1000.0 expected** |
| 750,000 | 1,500 | 4586.6 | 1.14 | 8,655 MB | 673.2 (1500) | 5.0 s | **13500 scan overruns; p99 poll cycle 5.0 s is longer than the 1000 ms scan; only 673.2 poll cycles/s of 1500.0 expected** |

No tag was ever served with bad quality in any step, and no device went offline: the engine fell behind (late scans, a growing
outbox) before it failed.

## The web UI under load

The browser run `tests/ui/explore_large.js` opens every page of the web UI on a node with the OPC UA server, the Modbus TCP
server, the IEC 104 server and the DNP3 outstation all on, a live broker, an alarm and a derived tag. With 100,000 tags in
500 devices every page showed in under 400 ms and the browser logged no error; the engine used 1.6 GB (2026-12-16, before the
memory change). The API took 411 ms for the device list and 84 ms for the project at that size.

## API and UI under load: does data collection hold? (2026-12-19)

Measured with `tests/stress/load_ui.js` (and `tests/stress/probe_ui.js` for one page at a time). Engine A: 2,000 simulator
devices of 100 tags (200,000 tags, 1 s scan), 20 devices of 200 tags at 100 ms, 50 derived tags, 320 limit alarms, two
data-logger groups into SQLite, MQTT (about 2,100 messages/s) and the OPC UA server; engine B reads 1,000 of its tags over OPC UA.
The load is 64 REST workers over 22 endpoints, 100 WebSocket subscribers, 4 Chromium browsers walking all 21 pages, and tag
additions through the API. **Everything, browsers included, ran on the one 4 vCPU machine above**, so the browsers took CPU from the engine.

```bash
node tests/stress/load_ui.js engine/target/release/opentag-engine /tmp/load --http 64 --ws 100 --browsers 4 --secs 120
node tests/stress/load_ui.js engine/target/release/opentag-engine /tmp/load20k --plant-devices 200 --secs 90
```

Before D-655 to D-657 every API read of the configuration read, hashed and parsed `project.json` again (0.7 to 1.9 s a request
at 200,000 tags), on the same threads as the pollers; the UI polled on a timer whatever the server's answer time. D-658 to D-661
followed in the same change: big pages draw only what is shown, the handlers D-656 missed (found with thread dumps under load) left the
poller threads, and a configuration write parses the project once.

| Run (60 to 120 s) | Poll cycles/s: before → D-655 to D-657 → D-661 | Scan overruns | MQTT msg/s |
|---|---|---|---|
| 20,000 tags, everything at once (expected 400 cycles/s, 273 msg/s) | 72 → **400** | 2,845 → **0** | 117 → **277** |
| 200,000 tags, REST only (expected 2,200 cycles/s, 2,100 msg/s) | 212 → **2,330** | 6,765 → **0** | 481 → **2,258** |
| 200,000 tags, one browser | 2,046 → **2,183** | 2,891 → **0** | normal |
| 200,000 tags, four browsers | 50 → 1,850 → **2,209** | 690 → 35,352 → **18** | 83 (44,128 behind) → 2,108 → **2,165** (none behind) |
| 200,000 tags, everything at once | 81 → 1,451 → **2,094** | 4,345 → 89,645 → 39,322 | 39 (39,480 behind) → 2,082 → **2,160** (none behind) |

Other numbers at 200,000 tags under the full load, now: 2,761 REST requests in two minutes with no error (p50 about 5 s: the heavy
answers queue, D-656), 100 WebSockets at 1,934 messages/s (lag p50 427 ms), a tag added through the API in 3.8 to 4.9 s (was 4 to
19 s), the engine at 2.9 cores and 3.9 GB at most. Browser console errors over a full run 6,584 → 25, all of them the OPC UA
certificate list answering 409 on a server that offers only the None policy; the page no longer asks in that case. Before → after
D-655: WebSocket lag p50 at 20,000 tags 950 → 116 ms; REST throughput at 20,000 tags 106 → 242 requests/s; a repeated read of
`/api/v1/project/status` 1,500 to 1,900 → 5 ms, `/api/v1/derived` 330 → 4 ms, `/api/v1/devices` 800 → 45 to 80 ms (the first read
after a change still parses, about 0.9 s).

The web UI at 2,000 devices (`#/tree/dev/Plant/D0005`, one browser): 37,658 → 11,257 DOM nodes, main thread busy 12 s → 1.6 s of
every 10 s (D-660). A browser left on any page costs the engine no measurable CPU (0.55 to 0.59 cores with or without it).

Since D-795 (2026-12-29) only the rows in view of a long list are in the page. The same project with one more device of 20,000 tags, one browser, `probe_ui.js`;
a debug build on a machine that was busy with other work, so the times are only an indication:

| Page | Elements in the page | Main thread busy, ms in 10 s |
|---|---|---|
| `#/tree` | 5,449 → 2,348 | 1,155 → 688 |
| `#/tree/ch/Plant` (2,000 devices) | 27,431 → 2,926 | 3,061 → 538 |
| `#/tree/dev/Main/Big` (20,000 tags) | 24,638 → 3,988 | 6,834 → 1,090 |
| `#/tree/sys` (62,115 system tags) | the page did not answer for 90 s → 3,148 | 1,528 |
| `#/dashboard` | 18,387 → 1,339 | 781 → 0 |
| `#/quick/Main/Big` | 20,383 → 1,441 | 959 → 124 |
| `#/device/Main/Big` | 180,424 → 948 | 5,558 → 400 |
| `#/edit/Main/Big` | 620,513 → 1,476 | 111 → 0 |
| `#/check` | 22,440 → 1,609 | 1,061 → 85 |

The tree with that device open fetched 13.4 MB in 10 s and fetches 2.5 MB (D-797); the system tags are read 200 at a time instead of 8.6 MB at once (D-796).

Memory at 200,000 tags with no client 461 MB; after one read of each configuration endpoint 707 MB (1,022 MB when the cache held
JSON); 30 s after a 30 s burst of 16 REST clients 681 MB (1,146 MB).

**With threads of its own for the polling (D-789 to D-793, 2026-12-29).** The same run with everything at once for 60 s, 200,000 tags, on a machine with nothing else to do, three times each and in turns: 3.1.0
against the version after it. Expected are 2,200 cycles/s and about 2,100 MQTT messages/s.

| Everything at once, 60 s | 3.1.0 | With D-789 to D-797 |
|---|---|---|
| Poll cycles/s | 1,283 to 1,311 | **2,111 to 2,151** |
| Scan overruns | 59,724 to 64,458 | **0** |
| MQTT msg/s | 1,465 to 1,661 | **2,040 to 2,053** |
| MQTT messages waiting at the end | 28,254 to 38,867 | **223 to 1,508** |
| REST requests/s | 23 to 25 | 24 to 35 |
| WebSocket messages/s (lag p50, p99) | 1,401 to 1,432 (323 to 365 ms, 1.3 to 3.2 s) | 1,805 to 2,087 (382 to 534 ms, 1.2 to 1.4 s) |
| Memory, most | 3.3 to 3.8 GB | 4.3 to 4.7 GB |
| Memory before the load | 1.3 GB | 1.4 GB |
| CPUs in use | 2.4 to 2.5 | 2.6 to 2.7 |

3.1.0 is slower here than in the table above, which has one run of 2026-12-19; only runs of the same day are compared. When other programs took most of the CPU as well (compilers, during development), the polling
held but MQTT fell behind and caught up afterwards: without enough CPU something has to wait (D-789).

**With another memory allocator (D-817 to D-819, 2026-12-29).** The same run, 60 s, three times each and in turns: the engine as it was the day before, with the allocator of glibc, against the one of 3.2.0.

| Everything at once, 60 s, 200,000 tags | Before D-817 to D-819 | 3.2.0 |
|---|---|---|
| Memory, most | 4.6 to 5.0 GB | **1.5 GB** |
| Memory 15 s after the load | 3.1 to 3.5 GB | **1.0 to 1.1 GB** |
| Memory before the load | 1.4 to 1.5 GB | 0.9 to 1.0 GB |
| Poll cycles/s (2,200 expected), scan overruns | 2,185 to 2,228, 0 | 2,151 to 2,155, 0 |
| MQTT msg/s | 2,114 to 2,156 | 2,050 to 2,084 |
| REST requests/s | 30 to 40 | 41 to 65 |
| WebSocket messages/s (lag p50, p99) | 1,947 to 2,117 (388 to 496 ms, 1.0 to 1.2 s) | 2,236 to 2,330 (162 to 247 ms, 0.6 to 0.8 s) |

Most of the 4.6 GB was memory that had been freed and that the allocator of glibc kept (D-818). A small project gains nothing: 50,000 tags without clients take 3.9 KB per tag instead of 3.6.
The page of one device no longer reads all its values every 2 s (2.2 MB at 20,000 tags), but those in view (D-817).

**Solved since:** a tag addition at 200,000 tags read and checked the whole project (2.8 s with no load, D-659). It now reads and checks one
device, the settings of the others and the tags that alarms and the like name (D-760, D-792); the first change after an import still takes the whole project.

## What to do with this

- Plan **about 2 KB of RAM per tag** plus about 33 MB, and keep below half of the machine's RAM.
- The outbox publishes at least 3,000 messages per second; for more devices than that publishing every second, publish fewer,
  larger messages (more tags per device, a longer `interval_ms`) or use several nodes. If the broker is Mosquitto, `set_tcp_nodelay true`
  in `mosquitto.conf` removes a 40 ms stall that matters on slow links.
- Measure on your own hardware with the script above before you size a production node. The numbers here carry no promise.
