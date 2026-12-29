# AVEVA (Wonderware InTouch, System Platform, Plant SCADA, Edge)

**Verified:** not verified.

## InTouch and System Platform

Most InTouch sites that use KEPServerEX read it through **SuiteLink** or **FastDDE**. OpenTag does not offer either: they
are closed protocols (ADR-0009 §5). The supported route is AVEVA's **OI Gateway** (Operations Integration), which connects
to OpenTag as an **OPC UA client** and presents the values to InTouch as a topic:

1. Install the OI Gateway. OPC UA is among its sources in the Communication Drivers Pack
   [2020 R2](https://industrial-software.com/wp-content/uploads/Communication_Drivers/oi-communication-drivers-pack-2020-r2/Readme_Gateway.html) and
   [2023 R2 SP1](https://docs-be.aveva.com/bundle/sp-cdp-drivers-2023-r2-sp1/raw/resource/enus/sp-cdp-drivers-2023-r2-sp1.pdf); check an older version yourself.
2. Configure an OPC UA connection to `opc.tcp://<opentag host>:4840/opentag` with `Basic256Sha256` Sign & Encrypt and a
   user ([index](index.md#connection-settings-that-apply-to-every-opc-ua-client)). AVEVA's help asks for the same policy and mode, and says that
   [the first test fails and fetches the certificate](https://docs.aveva.com/bundle/intouch-hmi/page/732922.html): trust it, then test again.
3. In InTouch, repoint the tags' access names from the old SuiteLink topic to the OI Gateway topic. Item names follow the
   OPC UA browse path: that is the one-time repointing work.

## Plant SCADA (Citect) and AVEVA Edge

Both have an OPC UA client: Plant SCADA in its OPCUA driver, [announced for Citect SCADA 2016](https://www.citect.aveva.com/news/9129-citect-scada-opc-ua-client-driver-now-available), and AVEVA Edge
[in every runtime edition](https://www.aveva.com/content/dam/aveva/documents/flyers/Flyer_AVEVA_Edge_Runtime.pdf). Use the same endpoint and security settings. For Plant SCADA, a Modbus TCP
connection (the protocol `MODNET`) to OpenTag's [Modbus server](../northbound/modbus-server.md) is a fallback for plain numeric tags.
