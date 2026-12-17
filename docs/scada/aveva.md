# AVEVA (Wonderware InTouch, System Platform, Plant SCADA, Edge)

**Verified:** not verified.

## InTouch and System Platform

Most InTouch sites that use KEPServerEX read it through **SuiteLink** or **FastDDE**. opencap does not offer either: they
are closed protocols (ADR-0009 §5). The supported route is AVEVA's **OI Gateway** (Operations Integration), which connects
to opencap as an **OPC UA client** and presents the values to InTouch as a topic:

1. Install the OI Gateway of a version that has the OPC UA client connection (check your version).
2. Configure an OPC UA connection to `opc.tcp://<opencap host>:4840/opencap` with `Basic256Sha256` Sign & Encrypt and a
   user ([index](index.md#connection-settings-that-apply-to-every-opc-ua-client)).
3. In InTouch, repoint the tags' access names from the old SuiteLink topic to the OI Gateway topic. Item names follow the
   OPC UA browse path: that is the one-time repointing work.

## Plant SCADA (Citect) and AVEVA Edge

Both can use an OPC UA client driver (check the version); use the same endpoint and security settings. A Modbus TCP
connection to opencap's [Modbus server](../northbound/modbus-server.md) is a fallback for plain numeric tags.
