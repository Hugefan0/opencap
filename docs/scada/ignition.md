# Ignition (Inductive Automation)

**Verified:** not verified against a real Ignition gateway. Ignition's OPC UA client is Eclipse Milo; the Milo L1 job in
`.github/workflows/opcua-clients.yml` (see [Level L1](index.md#level-l1-what-is-tested-in-ci)) is the closest check.

## OPC UA (primary path)

1. Enable the opencap OPC UA server as on the [index page](index.md#connection-settings-that-apply-to-every-opc-ua-client).
2. In the Ignition gateway web page, under **Config > OPC Client > OPC Connections**, create an **OPC UA** connection.
   Set the endpoint URL to `opc.tcp://<opencap host>:4840/opencap`, the security policy to `Basic256Sha256`, the message
   security mode to `SignAndEncrypt`, and the user name and password you set in opencap.
3. The connection stays *Faulted* until both sides trust each other's certificates: in Ignition's OPC Client security
   page trust the quarantined opencap certificate; in opencap trust the gateway's certificate under **Trusted Clients**.
4. Tags: in the Designer's OPC Browser, expand the connection to `Channel > Device > Tag`. In a tag's *OPC Item Path* a
   KEPServerEX path `ns=2;s=Channel.Device.Tag` keeps working; only the *OPC Server* (connection name) changes. Create the new
   connection with the **same name** as the old KEPServerEX connection and the tag paths should need no edit (untested).
5. Writes from Ignition are refused (`BadNotWritable`). Setpoints must go through the PLC's own path.

## MQTT and Sparkplug B (alternative)

opencap publishes Sparkplug B 3.0 (`sparkplug.enabled: true`) that the Cirrus Link MQTT Engine module reads: NBIRTH/DBIRTH
with aliases, DDATA on change, NDEATH as last will. The compatibility check against Eclipse Tahu is still open (see the
roadmap). Use this path for many remote sites over one broker.

## Migrating from KEPServerEX

Same connection name, same tag paths, new endpoint and certificate trust. Check historian tags that stored the old
server's `ns` index: opencap's index is 2 unless another namespace was added first.
