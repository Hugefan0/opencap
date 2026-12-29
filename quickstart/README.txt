opentag quick start (Linux x86_64, version 3.1.0)

WHAT THIS IS
The opentag engine. It reads PLCs and publishes JSON to an MQTT broker.
Drivers: modbus_tcp, modbus_rtu, ab_logix, ab_pccc, ab_df1, s7, melsec_mc, omron_fins, dnp3, bacnet_ip, snmp, iec104, ads, enip,
opcua_client, simulator. All of them are tested against simulators, NONE on field equipment yet.
OPC UA client: polled reads, or subscriptions with "update_mode": "subscribe" in the params of the device. Secured sessions are tested
against test servers, not against a real PLC. The engine also has an OPC UA SERVER (read-only), off by default.

NEEDS: the program opentag-engine in this folder (it is in the .tar.gz of a release), and an MQTT broker (for a quick test:
`sudo apt install mosquitto mosquitto-clients`, it listens on 1883).

STEP 0, no PLC needed (checks the build works on your machine)
  ./opentag-engine check --config config-sim -v
  ./opentag-engine run   --config config-sim
  in another terminal:  mosquitto_sub -h 127.0.0.1 -t '#' -v
  and:                  curl localhost:8080/health/ready
  Stop with Ctrl-C.

  The first start moves project.json and node.yaml of the folder into a database, opentag.db, and keeps them as
  *.imported. From then on change the configuration in the web UI (http://127.0.0.1:8080/ui/), or take in a file again:
  ./opentag-engine config import my-project.json --config config-sim     (any name; it says project.json or node.yaml)

STEP 1, your PLC over Modbus TCP
  1. Before the first start edit config-modbus/project.json (or use the web UI after it): replace PLC_IP_HERE with the PLC address; set the tags
     (address 400001 = holding register 1, dtype uint16 | int16 | uint32 | float32 ...).
  2. ./opentag-engine check --config config-modbus -v          (shows the read plan)
  3. ./opentag-engine read "Plant/PLC1" --config config-modbus (one read, no MQTT)
  4. ./opentag-engine run  --config config-modbus              (polls and publishes)
  5. mosquitto_sub -h 127.0.0.1 -t '#' -v                      (see the data)

STEP 1b, your PLC over OPC UA (use this if Modbus is not available on the PLC)
  Same as Step 1 but with config-opcua: set PLC_IP_HERE and port (4840 usually), and put real NodeIds as tag addresses
  (ns=2;s=Name or i=1234). The sample tag i=2259 is the server's own State and works on any OPC UA server.

WEB UI, while `run` is active: http://localhost:8080/ui/ on the same computer
  The first time it asks for a user name and a password for you, the first admin. You can edit the project there in place of the files.

OUTAGE TEST (store-and-forward)
  With `run` active: stop the broker (sudo systemctl stop mosquitto), wait 30 s, start it again.
  The data from the gap should arrive afterwards (the outbox is data/saf.sqlite).

WRITES TO A PLC are built in and off: nothing is written until the node, the device and the tag enable it, and a user has the role
for it. The configurations here do not enable it. See docs/configuration/writes.md.

WHEN SOMETHING FAILS send back: the terminal output of `check`, `read` and the first 30 lines of `run`,
and `./opentag-engine info --config DIR` (safe to paste: it hides addresses).
