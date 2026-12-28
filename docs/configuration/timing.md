# Timing on the wire

A channel sends one request at a time. These settings add idle time for devices, gateways and radios that cannot take the
next request at once, and limit how long a connect may hold the channel up. None of them has to be set.

| Setting | Range, default | What it does |
|---|---|---|
| channel `inter_device_delay_ms` | 0 to 60000, 0 | the wire stays idle this long before a request to **another** device than the last one |
| device `inter_request_delay_ms` | 0 to 300000, 0 | the pause between the end of a request to this device and the next one to it |
| device `connect_timeout_ms` | 1000 to 30000, not set | the most one connect attempt may take |

```json
{"name": "Radio", "inter_device_delay_ms": 250, "devices": [
  {"id": "Radio/RTU1", "channel": "Radio", "name": "RTU1", "driver": "modbus_tcp", "host": "192.0.2.10", "port": 502,
   "inter_request_delay_ms": 40, "connect_timeout_ms": 1500, "tags": []}
]}
```

**The whole channel waits.** The request that is next holds the channel while it waits, so a pause for one device slows the
other devices of the channel down too, as in KEPServerEX. Put a slow device on a channel of its own if the others should
not notice. When both delays are due, the later one counts; they are not added. A connect is a request like a read, and so is
a [PLC write](writes.md): it waits for the same delays, and is checked once more after them. One read is one request here,
also where the driver needs several messages for it.

`opentag-engine check` adds both delays to the estimated cycle and load, and says so when a channel is overloaded. Give a
device with a long pause a scan rate it can keep: a tag without a good read for three times its rate is `stale`.

**The connect timeout can only shorten.** A driver gives up by itself, after `timeout_ms` for each step of its connect, so a
`connect_timeout_ms` above that changes nothing; raise `timeout_ms` for a device that is slow to connect. It limits
everything the driver does before it is connected: with `ab_logix` that is also the list of the controller's tags, which
takes longer than a second or two on a large program, and with `iec104` and `dnp3` the first poll of every point. A driver
that talks over UDP has no connection and ignores the setting (`snmp`, `bacnet_ip`, `omron_fins` and `melsec_mc` on UDP).
`GET /api/v1/devices/{id}` shows the limit in force and where it comes from:

```json
"connect_timeout": {"effective_ms": 1500, "source": "explicit"}
```

`source` is `explicit` (this setting), `driver` (the time the driver wants for its connect) or `request_timeout` (from
`timeout_ms`).

The settings are in the web UI's Edit device and Channel properties dialogs, in `PATCH /api/v1/channels/{channel}` and the device routes, and as
[system tags](../spec/system-tags.md) (`_InterDeviceDelayMS`, `_InterRequestDelay`, `_ConnectTimeout`) while they are set.
