#!/usr/bin/env python3
"""Stress ladder for opencap-engine: how many tags before something gives.

  python3 tests/stress/stress.py <opencap-engine> [--kind sim|modbus] [--steps 1000,10000,...] [--tags-per-device 100]
                                 [--scan-ms 1000] [--warm 15] [--sample 20] [--out results.json]

Each step writes a project of N tags (D devices of T tags), starts the engine against a local Mosquitto, waits for the first
complete scan, lets it run, then measures for `--sample` seconds: CPU, RSS, poll cycle times and overruns (from /metrics),
MQTT messages published and the outbox backlog, tags that are not good quality (from the API), and the API's latency. A step
"breaks" when the engine dies, does not get ready in time, overruns its scan period, serves bad-quality tags, falls behind
on publishing, or needs more memory than `--max-rss-mb` (or, with `--max-kb-per-tag`, more KB of RSS per tag than that: a
regression guard for the memory per tag, off by default). The ladder stops at the first broken step unless `--keep-going`;
the exit status is 1 when any step broke.

kind `sim`: the simulator driver (no network: the limit is the engine). kind `modbus`: real Modbus TCP over loopback to a
slave served by this script (one connection per device; the slave answers every read, the limit is the engine plus the wire).
Needs mosquitto on the PATH (or --mosquitto). Linux only (/proc). Nothing here talks to a PLC."""
import argparse, asyncio, json, os, re, shutil, signal, socket, struct, subprocess, sys, tempfile, threading, time, urllib.request


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


# ---------------------------------------------------------------------------------------------------- Modbus slave
class ModbusSlave:
    """Answers FC1-4 for any address (register value = address + a counter that moves every second), every unit id."""

    def __init__(self, port):
        self.port, self.requests, self.loop = port, 0, None
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.ready = threading.Event()

    async def _client(self, r, w):
        try:
            while True:
                head = await r.readexactly(7)
                tid, pid, ln, unit = struct.unpack(">HHHB", head)
                pdu = await r.readexactly(ln - 1)
                fc = pdu[0]
                self.requests += 1
                if fc in (3, 4):
                    addr, cnt = struct.unpack(">HH", pdu[1:5])
                    tick = int(time.time()) & 0xFF
                    body = b"".join(struct.pack(">H", (addr + i + tick) & 0xFFFF) for i in range(cnt))
                    out = bytes([fc, len(body)]) + body
                elif fc in (1, 2):
                    addr, cnt = struct.unpack(">HH", pdu[1:5])
                    n = (cnt + 7) // 8
                    out = bytes([fc, n]) + bytes(n)
                else:
                    out = bytes([fc | 0x80, 1])
                w.write(struct.pack(">HHHB", tid, 0, len(out) + 1, unit) + out)
                await w.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            w.close()

    def _run(self):
        self.loop = asyncio.new_event_loop(); asyncio.set_event_loop(self.loop)
        srv = self.loop.run_until_complete(asyncio.start_server(self._client, "127.0.0.1", self.port, backlog=4096))
        self.ready.set(); self.loop.run_forever(); srv.close()

    def start(self):
        self.thread.start(); self.ready.wait(10)


# ---------------------------------------------------------------------------------------------------- project
def project(kind, devices, tags, scan_ms, modbus_port):
    devs = []
    for i in range(devices):
        if kind == "sim":
            tl = [{"name": f"T{t}", "address": "SINE(60000, 20, 95)" if t % 2 == 0 else "RAMP(30000, 0, 100)", "dtype": "float32"}
                  for t in range(tags)]
            d = {"driver": "simulator", "host": "sim", "port": 0}
        else:
            # 2 registers per float32; one contiguous block per device, so the planner merges into 125-register reads
            tl = [{"name": f"T{t}", "address": str(400001 + 2 * t), "dtype": "float32"} for t in range(tags)]
            d = {"driver": "modbus_tcp", "host": "127.0.0.1", "port": modbus_port,
                 "params": {"unit_id": 1 + i % 200, "max_holding": 125}}
        d.update({"id": f"Plant/D{i:04d}", "channel": "Plant", "name": f"D{i:04d}", "scan_ms": scan_ms, "min_scan_ms": scan_ms,
                  "timeout_ms": 5000, "retries": 1,
                  "publish": {"sub_device_id": f"D{i:04d}", "mode": "interval", "interval_ms": max(scan_ms, 1000)}, "tags": tl})
        devs.append(d)
    return {"version": 2, "revision": 1, "name": "stress", "title": "Stress", "channels": [{"name": "Plant", "devices": devs}]}


def node_yaml(d, api_port, mqtt_port, extra):
    return (f"instance: stress\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: {mqtt_port}, client_id: stress}}\n"
            f"saf:\n  path: {d}/saf.sqlite\napi:\n  bind: 127.0.0.1\n  port: {api_port}\n{extra}")


# ---------------------------------------------------------------------------------------------------- measuring
def http(url, timeout=30):
    t = time.time()
    with urllib.request.urlopen(url, timeout=timeout) as r:
        body = r.read()
    return body, time.time() - t


def metrics(port):
    out = {}
    body, _ = http(f"http://127.0.0.1:{port}/metrics", 60)
    for line in body.decode().splitlines():
        if line.startswith("#") or not line.strip():
            continue
        m = re.match(r'^([a-zA-Z_:][\w:]*)(\{[^}]*\})?\s+(\S+)$', line)
        if m:
            out.setdefault(m.group(1), []).append((m.group(2) or "", float(m.group(3))))
    return out


def total(m, name, filt=None):
    return sum(v for lab, v in m.get(name, []) if filt is None or filt in lab)


def hist_p99_seconds(m0, m1, name="poll_cycle_seconds"):
    """p99 of the cycle time between two scrapes, over all devices, from the histogram bucket deltas (upper bound)."""
    b = {}
    for lab, v in m1.get(name + "_bucket", []):
        le = re.search(r'le="([^"]+)"', lab).group(1)
        b[le] = b.get(le, 0) + v
    for lab, v in m0.get(name + "_bucket", []):
        le = re.search(r'le="([^"]+)"', lab).group(1)
        b[le] = b.get(le, 0) - v
    if not b:
        return None
    items = sorted(((float("inf") if k == "+Inf" else float(k)), v) for k, v in b.items())
    n = items[-1][1]
    if n <= 0:
        return None
    for le, v in items:
        if v >= 0.99 * n:
            return le
    return float("inf")


def proc(pid):
    st = open(f"/proc/{pid}/stat").read(); f = st[st.rindex(")") + 2:].split()
    rss = next(l for l in open(f"/proc/{pid}/status") if l.startswith("VmRSS")).split()[1]
    threads = next(l for l in open(f"/proc/{pid}/status") if l.startswith("Threads")).split()[1]
    return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK"), int(rss) / 1024.0, int(threads)


def step(a, engine, n_tags, mosq_port):
    per = min(a.tags_per_device, n_tags)
    devices = max(1, n_tags // per)
    tags = per
    total_tags = devices * tags
    wd = tempfile.mkdtemp(prefix=f"stress-{total_tags}-", dir=a.work)
    os.makedirs(wd + "/cfg")
    modbus_port = free_port()
    slave = None
    if a.kind == "modbus":
        slave = ModbusSlave(modbus_port); slave.start()
    t0 = time.time()
    json.dump(project(a.kind, devices, tags, a.scan_ms, modbus_port), open(wd + "/cfg/project.json", "w"))
    api = free_port()
    open(wd + "/cfg/node.yaml", "w").write(node_yaml(wd, api, mosq_port, a.node_extra))
    gen_s = time.time() - t0
    res = {"tags": total_tags, "devices": devices, "tags_per_device": tags, "kind": a.kind, "scan_ms": a.scan_ms,
           "project_mb": round(os.path.getsize(wd + "/cfg/project.json") / 1e6, 1), "broken": []}
    # `check` validates and plans without opening a socket
    t = time.time()
    chk = subprocess.run([engine, "check", "--config", wd + "/cfg"], capture_output=True, text=True, timeout=a.ready_timeout)
    res["check_s"] = round(time.time() - t, 2); res["check_exit"] = chk.returncode
    log = open(wd + "/engine.log", "w")
    p = subprocess.Popen([engine, "run", "--config", wd + "/cfg"], cwd=wd, stdout=log, stderr=log)
    try:
        t = time.time(); ready = False
        while time.time() - t < a.ready_timeout:
            if p.poll() is not None:
                break
            try:
                body, _ = http(f"http://127.0.0.1:{api}/health", 5)
                h = json.loads(body)
                if h.get("initial_scan_complete"):
                    ready = True; res["initial_scan_ms"] = h.get("initial_scan_ms"); break
            except Exception:
                pass
            time.sleep(0.5)
        res["ready_s"] = round(time.time() - t, 1) if ready else None
        if p.poll() is not None:
            res["broken"].append(f"engine exited with {p.returncode} before it was ready"); return res
        if not ready:
            res["broken"].append(f"not ready in {a.ready_timeout} s (first scan did not complete)")
        time.sleep(a.warm)
        if p.poll() is not None:
            res["broken"].append(f"engine died during warm-up ({p.returncode})"); return res
        c0, _, _ = proc(p.pid); m0 = metrics(api); w0 = time.time()
        time.sleep(a.sample)
        if p.poll() is not None:
            res["broken"].append(f"engine died during the sample ({p.returncode})"); return res
        c1, rss, thr = proc(p.pid); m1 = metrics(api); dt = time.time() - w0
        res["cpu_cores"] = round((c1 - c0) / dt, 2); res["rss_mb"] = round(rss); res["threads"] = int(thr)
        res["rss_kb_per_tag"] = round(rss * 1024 / total_tags, 2)
        res["cycles_per_s"] = round((total(m1, "poll_cycle_seconds_count") - total(m0, "poll_cycle_seconds_count")) / dt, 1)
        res["expected_cycles_per_s"] = round(devices * 1000.0 / a.scan_ms, 1)
        res["p99_cycle_s"] = hist_p99_seconds(m0, m1)
        res["overruns"] = int(total(m1, "poll_overrun_total") - total(m0, "poll_overrun_total"))
        res["failed_reads"] = int(total(m1, "poll_failed_reads_total") - total(m0, "poll_failed_reads_total"))
        res["devices_not_ok"] = int(sum(1 for _, v in m1.get("device_state", []) if v != 0))
        res["mqtt_msgs_per_s"] = round((total(m1, "mqtt_published_total") - total(m0, "mqtt_published_total")) / dt, 1)
        res["backlog_msgs"] = int(total(m1, "north_backlog_messages", 'agent="mqtt"'))
        res["backlog_delta"] = int(total(m1, "north_backlog_messages", 'agent="mqtt"') - total(m0, "north_backlog_messages", 'agent="mqtt"'))
        if slave:
            res["modbus_requests_per_s"] = round(slave.requests / max(1.0, time.time() - t0), 1)
        # tags that are not good, over a sample of devices, and the API's latency
        bad = seen = 0; lat = []
        step_ = max(1, devices // 20)
        for i in range(0, devices, step_):
            try:
                body, l = http(f"http://127.0.0.1:{api}/api/v1/devices/Plant%2FD{i:04d}/values", 60); lat.append(l)
                for v in json.loads(body).values():
                    seen += 1; bad += v.get("quality") != "good"
            except Exception as e:
                res["broken"].append(f"API values of device {i}: {e}"); break
        res["tags_checked"], res["tags_not_good"] = seen, bad
        res["api_values_ms_max"] = round(max(lat) * 1000) if lat else None
        try:
            _, l = http(f"http://127.0.0.1:{api}/api/v1/devices", 60); res["api_devices_ms"] = round(l * 1000)
            _, l = http(f"http://127.0.0.1:{api}/metrics", 60); res["metrics_ms"] = round(l * 1000)
        except Exception as e:
            res["broken"].append(f"API: {e}")
        # verdicts
        if res["overruns"] > 0:
            res["broken"].append(f"{res['overruns']} scan overruns in {a.sample} s")
        if res["p99_cycle_s"] and res["p99_cycle_s"] * 1000 > a.scan_ms:
            res["broken"].append(f"p99 poll cycle {res['p99_cycle_s']} s is longer than the {a.scan_ms} ms scan")
        if res["cycles_per_s"] < 0.9 * res["expected_cycles_per_s"]:
            res["broken"].append(f"only {res['cycles_per_s']} poll cycles/s of {res['expected_cycles_per_s']} expected")
        if seen and bad > 0:
            res["broken"].append(f"{bad} of {seen} sampled tags not good quality")
        if res["devices_not_ok"]:
            res["broken"].append(f"{res['devices_not_ok']} devices not ok")
        if res["backlog_delta"] > max(10, res["mqtt_msgs_per_s"] * 2):
            res["broken"].append(f"MQTT outbox grew by {res['backlog_delta']} messages (publishing is behind)")
        if res["rss_mb"] > a.max_rss_mb:
            res["broken"].append(f"RSS {res['rss_mb']} MB above {a.max_rss_mb} MB")
        if a.max_kb_per_tag and res["rss_kb_per_tag"] > a.max_kb_per_tag:
            res["broken"].append(f"RSS {res['rss_kb_per_tag']} KB per tag above {a.max_kb_per_tag} KB per tag")
        if res["cpu_cores"] > a.max_cpu:
            res["broken"].append(f"CPU {res['cpu_cores']} cores above {a.max_cpu}")
        return res
    finally:
        if p.poll() is None:
            p.send_signal(signal.SIGTERM)
            try:
                p.wait(20)
            except subprocess.TimeoutExpired:
                p.kill()
        log.close()
        if slave and slave.loop:
            slave.loop.call_soon_threadsafe(slave.loop.stop)
        shutil.rmtree(wd, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("engine")
    ap.add_argument("--kind", choices=["sim", "modbus"], default="sim")
    ap.add_argument("--steps", default="1000,5000,10000,25000,50000,100000,250000,500000,1000000")
    ap.add_argument("--tags-per-device", type=int, default=100)
    ap.add_argument("--scan-ms", type=int, default=1000)
    ap.add_argument("--warm", type=int, default=15)
    ap.add_argument("--sample", type=int, default=20)
    ap.add_argument("--ready-timeout", type=int, default=180)
    ap.add_argument("--max-rss-mb", type=int, default=6000)
    ap.add_argument("--max-kb-per-tag", type=float, default=0.0,
                    help="flag a step as broken when its RSS per tag exceeds this (KB; 0 = off)")
    ap.add_argument("--max-cpu", type=float, default=3.5)
    ap.add_argument("--node-extra", default="", help="extra node.yaml text (e.g. an opcua_server: block)")
    ap.add_argument("--keep-going", action="store_true")
    ap.add_argument("--mosquitto", default=shutil.which("mosquitto") or "mosquitto")
    ap.add_argument("--work", default=tempfile.gettempdir())
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    a.engine = os.path.abspath(a.engine)
    mp = free_port()
    mdir = tempfile.mkdtemp(prefix="stress-mosq-", dir=a.work)
    open(mdir + "/m.conf", "w").write(f"listener {mp} 127.0.0.1\nallow_anonymous true\npersistence false\nmax_queued_messages 0\nmax_inflight_messages 0\n")
    mosq = subprocess.Popen([a.mosquitto, "-c", mdir + "/m.conf"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1)
    results = []
    broke = False
    try:
        for n in [int(x) for x in a.steps.split(",")]:
            print(f"== {n} tags ({a.kind}) ...", flush=True)
            r = step(a, a.engine, n, mp)
            results.append(r)
            print(json.dumps(r), flush=True)
            if a.out:
                json.dump(results, open(a.out, "w"), indent=1)
            if r["broken"]:
                broke = True
            if r["broken"] and not a.keep_going:
                print(f"BROKE at {r['tags']} tags: {'; '.join(r['broken'])}", flush=True); break
        else:
            print("no step broke", flush=True)
    finally:
        mosq.terminate()
        shutil.rmtree(mdir, ignore_errors=True)
    sys.exit(1 if broke else 0)   # a step that broke is a failure for a script that wraps this one


if __name__ == "__main__":
    main()
