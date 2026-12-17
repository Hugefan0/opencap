# L2 checklist: connect a real SCADA to opencap

Run this once per product and version, then put the result in the product's page ("Verified" line) and send it back so the
recipe can be corrected. Use a test opencap node with the simulator driver or a bench PLC, never a production line.

| # | Step | Expected | Result |
|---|---|---|---|
| 1 | Enable the OPC UA server with `Basic256Sha256_SignAndEncrypt` and a user (see [index](index.md)) | status page says `running: true` | |
| 2 | Add the endpoint in the SCADA and connect | first attempt refused: the SCADA certificate appears under *rejected* in opencap | |
| 3 | Trust the SCADA's certificate in opencap, trust opencap's certificate in the SCADA, connect again | connected, session visible in OPC UA Server, Clients | |
| 4 | Browse the address space | `Channel` > `Device` > (`Group`) > `Tag` folders and variables | |
| 5 | Add 10 tags of different types (bool, int16, int32, float, string) | values appear, quality Good | |
| 6 | Add an array tag | the SCADA shows an array, or a documented limit | |
| 7 | Change a value in the device (or a simulator tag) | the SCADA shows it within two scan periods | |
| 8 | Stop the device (or set the simulator fault switch) | quality goes Bad in the SCADA; recovers when the device returns | |
| 9 | Restart opencap with `POST /reload` and then the process | the SCADA reconnects by itself and values resume | |
| 10 | Try to write a tag from the SCADA | refused (`BadNotWritable`); nothing reaches the device | |
| 11 | Subscribe 1,000 tags at 1 s | no errors; note the CPU of opencap and the SCADA | |
| 12 | Import a tag list or a KEPServerEX-based project, repointed to opencap | tags resolve with the same names | |

Write down: product, version, opcua client settings you changed from the defaults, anything that needed a workaround, and
the opencap version (`opencap-engine --version`).
