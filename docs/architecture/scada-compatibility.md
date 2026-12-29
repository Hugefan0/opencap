# SCADA compatibility matrix

Goal: every SCADA system that talks to KEPServerEX today can talk to OpenTag, with no
change on the SCADA side beyond pointing it at a new server. Strategy and rationale:
[ADR-0009](../adr/0009-scada-connectivity-strategy.md).

**Every claim about a product has a link to a public page, most of them the vendor's. What has none is marked *verify*.** Checked on 2026-12-28 for issue #17, through a search
engine's extracts of those pages, because the vendors' sites could not be opened from the place of work: open the page for your version before you rely on a detail. The recipes in
[docs/scada](../scada/index.md) say "not verified" until someone runs the [L2 checklist](../scada/l2-checklist.md) against the product. Vendor product
names are used only to describe compatibility.

## Matrix

| SCADA / consumer | Primary path to OpenTag | Alternatives | Not possible | Notes |
|---|---|---|---|---|
| Inductive Automation Ignition | OPC UA server, through an [OPC UA connection](https://www.docs.inductiveautomation.com/docs/8.3/ignition-modules/opc-ua/opc-ua-connections) of the gateway | MQTT Sparkplug B through [Cirrus Link's MQTT Engine](https://forum.inductiveautomation.com/t/cirrus-link-mqtt-modules/113327.md); Modbus TCP server (*verify*) | — | [Ignition's OPC UA stack is Eclipse Milo](https://inductiveautomation.com/blog/the-foundation-beneath-the-foundation-why-true-digital-transformation-starts-with-opc-ua), so Milo is our L1 test client |
| AVEVA InTouch / System Platform (Wonderware) | OPC UA through AVEVA's OI Gateway: OPC UA is one of the [sources it reads](https://docs-be.aveva.com/bundle/sp-cdp-drivers-2023-r2-sp1/raw/resource/enus/sp-cdp-drivers-2023-r2-sp1.pdf) (2023 R2 SP1), and it was in [2020 R2](https://industrial-software.com/wp-content/uploads/Communication_Drivers/oi-communication-drivers-pack-2020-r2/Readme_Gateway.html); the first version is *verify* | OPC DA through OI Gateway (same document; needs the OPC DA bridge). OI Gateway [replaces FSGateway](https://industrial-software.com/training-support/downloads/gateway-oi-server-4-0) | SuiteLink, FastDDE (proprietary, undocumented) | Sites that read KEPServerEX over SuiteLink repoint their tags to an OI Gateway topic; how many do is *verify* |
| Siemens WinCC V7/V8 | OPC UA: the "OPC UA WinCC Channel", [new in V7.4](https://cache.industry.siemens.com/dl/files/216/109736216/att_879785/v1/WinCC_GeneralInfo_Installation_Readme_en-US_en-US.pdf) and there in [V8.1](https://support.industry.siemens.com/dl/files/381/109986381/att_1320207/v2/WinCC_Communication_Part2_en-US_en-US.pdf) | OPC DA (OPC channel, needs the bridge; *verify*) | — | [One WinCC tag holds one element of an array](https://support.industry.siemens.com/cs/attachments/109746486/109746486_WinCCV7_OPCUAclient_Arrays_en.pdf) |
| Siemens WinCC Unified | OPC UA: [Siemens' guide to the client](https://support.industry.siemens.com/cs/attachments/109990876/WinCC_OPCUAClient_Manual_en.pdf) | *verify* | — | A tag's address has the server's application URI and the NodeId (same guide) |
| Siemens WinCC OA | OPC UA: its [OPC UA client](https://www.winccoa.com/documentation/WinCCOA/latest/en_US/OPC_UA/opc_ua_c_configuration.html) | MQTT: its [MQTT client](https://www.winccoa.com/documentation/WinCCOA/latest/en_US/Treiber_MQTT/mqtt_configuration.html) | — | |
| Rockwell FactoryTalk View SE | OPC UA through the [FactoryTalk Linx OPC UA Connector](https://www.rockwellautomation.com/en-hu/docs/factorytalk-services-platform/6-60/factorytalk-services-platform-help-ditamap/ftlx-opc-uac-help/user-interface/opc-ua-servers.html); the [design guide](https://support.rockwellautomation.com/cc/okcsFattachCustom/get/32549_19) has it with redundancy from 6.20, the first version is *verify* | Classic OPC as a [client of other OPC servers](https://literature.rockwellautomation.com/idc/groups/literature/documents/um/viewse-um006_-en-e.pdf) (needs the bridge) | — | FactoryTalk Linx **Gateway** goes the other way: it is an [OPC server](https://literature.rockwellautomation.com/idc/groups/literature/documents/gr/ftlg-gr001_-en-e.pdf) that gives Rockwell data to others |
| Rockwell FactoryTalk View ME | *verify*: no page found that says it reads OPC UA | OPC DA on a computer (*verify*, needs the bridge) | OPC on PanelView Plus terminals with anything but KEPServer Enterprise, says its [user guide](https://literature.rockwellautomation.com/idc/groups/literature/documents/um/viewme-um004_-en-e.pdf) (an old one) | |
| Rockwell FactoryTalk Optix | OPC UA: its [OPC UA client](https://www.rockwellautomation.com/en-nl/docs/factorytalk-optix/current/contents-ditamap/creating-projects/opc-ua/opcua-client/add-an-opc-ua-client.html) | MQTT (*verify*) | — | |
| GE Vernova Proficy iFIX | OPC UA: the [OPC UA Client Driver](https://www.gevernova.com/software/documentation/ifix/version2024/pdf/OPC%20UA%20Client%20Driver.pdf), installed by default from iFIX 6.5 | OPC DA: iFIX [installs an OPC client driver](https://digitalsupport.ge.com/en_US/Article/Is-it-possible-to-use-iFIX-for-training-purposes-without-actual-I-O) (needs the bridge) | iFIX native IGS interface (proprietary) | GE's [IGS](https://www.gevernova.com/software/resources/datasheet/seamless-data-integration-industrial-gateway-server) is an OEM KEPServerEX (*verify*: GE's pages do not say so); IGS sites are a primary audience |
| GE CIMPLICITY | OPC UA: [client and server from 9.5](https://digitalsupport.ge.com/communities/en_US/Article/Where-to-find-the-certificate-for-CIMPLICITY-OPC-UA-client-server) | OPC DA: the [OPC Client](https://www.gevernova.com/software/documentation/cimplicity/version2024/pdf/bm_cimplicity_getting_started_master.pdf) over COM and DCOM (needs the bridge) | — | |
| AVEVA Plant SCADA (Citect) | OPC UA: the OPCUA driver, [announced for Citect SCADA 2016](https://www.citect.aveva.com/news/9129-citect-scada-opc-ua-client-driver-now-available) | Modbus TCP server, with the [MODNET driver](https://docs.aveva.com/bundle/plant-scada/page/852266.html); OPC DA (*verify*) | — | It reads by [subscription](https://docs.aveva.com/bundle/plant-scada/page/843709.html), three at most for a device |
| Schneider Geo SCADA (ClearSCADA) | DNP3 outstation ([DNP3 client driver](https://community.se.com/t5/Geo-SCADA-Knowledge-Base/Supported-Interface-and-Protocol-Versions/ba-p/278019)) | From the same table: OPC UA (client driver [from 2021](https://product-help.schneider-electric.com/RemoteOperations/Geo%20SCADA%20Expert%202023/Content/WhatsNew/WhatsNew2021.htm)), IEC 104 server, Modbus TCP server, OPC DA 2.05a (needs the bridge) | — | That utilities prefer DNP3 is our experience, not a vendor's claim |
| Trihedral VTScada | OPC UA: the [OPC UA Client Driver](https://www.vtscada.com/help/Content/D_Tags/D_OPCUA_Tag.htm) | DNP3 outstation ([DNP3 Driver](https://www.vtscada.com/help/Content/D_Tags/Dev_DNP3Driver.htm)); IEC 104 server ([IEC 60870-5-104 Driver](https://www.vtscada.com/help/Content/D_Tags/Dev_IEC_Driver.htm)); Modbus TCP server (*verify*) | — | |
| COPA-DATA zenon | OPC UA: the [OPCUA32 driver](https://download.copadata.com/fileadmin/user_upload/Downloads/Dokumentation/800SP0/ENGLISH/Driver/OPCUA32.pdf) (manual of 8.00) | IEC 104 server, with the [IEC870 driver](https://download.copadata.com/fileadmin/user_upload/Downloads/Dokumentation/820SP0/ENGLISH/Driver/IEC870.pdf) as master (8.20); DNP3 outstation, with [DNP3_TG](https://download.copadata.com/fileadmin/user_upload/Downloads/Dokumentation/720SP0/FRENCH/Driver/DNP3_TG.pdf) (7.20) | — | |
| AVEVA Edge (InduSoft) | OPC UA client, in [every runtime edition](https://www.aveva.com/content/dam/aveva/documents/flyers/Flyer_AVEVA_Edge_Runtime.pdf) | MQTT Sparkplug B through a broker (same flyer) | — | Its OPC DA client is [deprecated since 2020](https://industrial-software.com/wp-content/uploads/InTouch-Edge-2020-ReadMe.html) and off in new projects (flyer) |
| AVEVA PI (OSIsoft) | [AVEVA Adapter for OPC UA](https://docs.aveva.com/bundle/adapter-configuration-utility/page/1612856.html); PI Connector for OPC UA (*verify*) | AVEVA Adapter for MQTT (*verify*); [PI Interface for OPC DA](https://cdn.osisoft.com/interfaces/3424/PI_OPCInt_2.5.0.9a.pdf), Windows only (needs the bridge) | — | |
| AWS IoT SiteWise | OPC UA, as a [source of a SiteWise Edge gateway](https://docs.aws.amazon.com/iot-sitewise/latest/userguide/configure-opcua-source.html) | MQTT (*verify*) | — | |
| Azure IoT | OPC UA: the [connector of Azure IoT Operations](https://learn.microsoft.com/en-us/azure/iot-operations/discover-manage-assets/overview-opc-ua-connector) or [OPC Publisher](https://azure.github.io/Industrial-IoT/opc-publisher/) | MQTT (*verify*) | — | |
| Node-RED, Grafana, IT systems | MQTT: [Node-RED's own nodes](https://flowfuse.com/docs/node-red/core-nodes/network/mqtt-in/), [Grafana's data source](https://grafana.com/docs/plugins/grafana-mqtt-datasource/latest/); REST | OPC UA in Node-RED with a [community node](https://flows.nodered.org/node/node-red-contrib-opcua) | — | Grafana's MQTT source shows live values only and speaks MQTT 3.1.x, not 5 |
| Energy SCADA / RTU masters | IEC 60870-5-104 server, DNP3 outstation | — | — | A kind of system, not a product: see zenon, VTScada and Geo SCADA for three of them |

## North servers needed, by number of SCADA rows they unlock

Status 2026-12-16: the OPC UA, Modbus TCP, IEC 104 and DNP3 servers and Sparkplug B are built; the OPC DA bridge is designed ([RFC 0004](../rfc/0004-opc-da-bridge.md)) and not built. The per-product recipes are under [docs/scada](../scada/index.md); none has been run against its product (level L2).

1. **OPC UA server** — almost every row. In flight (`opcua`, Python), Rust port in M3.
2. **OPC DA bridge (Windows)** — FactoryTalk View, older WinCC, iFIX, AVEVA via OI Gateway.
3. **MQTT Sparkplug B** — Ignition MQTT architectures, cloud.
4. **Modbus TCP server** — universal fallback; every SCADA has a Modbus master.
5. **DNP3 outstation / IEC 104 server** — utilities and energy.

## OPC UA features SCADA clients depend on

The OPC UA server must support, and the L1 suite must test: GetEndpoints with the policies
of [03 §3.7](03-deep-dive.md#37-security); anonymous and username tokens; Browse and
TranslateBrowsePathsToNodeIds on a 100k-node address space; Read of `Value`, `DataType`,
`AccessLevel`, `EURange`; subscriptions with data-change filters (status, status-value,
status-value-timestamp; absolute deadband); arrays and strings; `ServerStatus`, `ServiceLevel`
(redundancy); limits on sessions and monitored items; KEPServerEX-compatible NodeIds
`ns=<idx>;s=Channel.Device.Tag`.

What the vendors' pages say about their client. An empty cell means that nothing was found, not that there is nothing.

| Client | Security policies | What else matters to a server |
|---|---|---|
| [Ignition 8.3](https://www.docs.inductiveautomation.com/docs/8.3/ignition-modules/opc-ua/opc-ua-connections) | those the server offers | up to 8192 nodes in one request (*Max Per Operation*) |
| [AVEVA OI Gateway](https://docs.aveva.com/bundle/sp-cdp-drivers/page/GATEWAY4OI4OPCUA.html) | None, Basic256Sha256, the two Aes policies, two deprecated ones | with security on, InTouch's help asks for [Basic256Sha256, Sign and Encrypt](https://docs.aveva.com/bundle/intouch-hmi/page/732922.html); the first test fails and fetches the certificate |
| [WinCC V8.1](https://support.industry.siemens.com/dl/files/381/109986381/att_1320207/v2/WinCC_Communication_Part2_en-US_en-US.pdf) | those the server offers | one array element for each tag, so `IndexRange` |
| [WinCC OA](https://www.winccoa.com/documentation/WinCCOA/latest/en_US/OPC_UA/opc_ua_c_security.html) | None, Basic256Sha256, the two Aes policies, two deprecated ones | |
| [FactoryTalk Linx OPC UA Connector 6.60](https://www.rockwellautomation.com/en-hu/docs/factorytalk-services-platform/6-60/factorytalk-services-platform-help-ditamap/-ftsp--help/build-a--ft--system/manage-servers/add-a--ftlx---opc--ua-connector/add-an--opc--ua-server.html) | None, Basic256Sha256 (recommended), two deprecated ones | loads the namespace into a cache and [asks every 0.5 s](https://www.rockwellautomation.com/en-hu/docs/factorytalk-services-platform/6-60/factorytalk-services-platform-help-ditamap/ftlx-opc-uac-help/supported-data-constructs/predefined-tags.html) by default |
| [iFIX 2024](https://www.gevernova.com/software/documentation/ifix/version2024/pdf/OPC%20UA%20Client%20Driver.pdf) | mode, policy and login are settings of the endpoint | the server must trust iFIX's certificate first |
| [Plant SCADA](https://docs.aveva.com/bundle/plant-scada/page/843709.html) | | publishes every 400 ms by default, samples at half of that |
| [VTScada](https://www.vtscada.com/help/Content/D_DataSharing/D_OPCUASupport.htm) | None, Basic256Sha256, the two Aes policies, two deprecated ones | takes the most secure endpoint |
| [AWS SiteWise Edge](https://docs.aws.amazon.com/cli/latest/reference/iotsitewise/update-gateway-capability-configuration.html) | None, Basic256Sha256, the two Aes policies, two deprecated ones | the server must trust the gateway's certificate |
| [Azure OPC Publisher](https://azure.github.io/Industrial-IoT/opc-publisher/) | set for each endpoint; none unless it is asked for | |

So `Basic256Sha256` with Sign & Encrypt, the recipes' setting, is offered by every client whose list we could read. OpenTag offers it and the two Aes policies, not the
deprecated Basic128Rsa15 and Basic256, and it serves one element or a slice of an array by `IndexRange` ([gaps](../northbound/opcua-server/gaps.md)).

## Test levels

| Level | What | Where | Who |
|---|---|---|---|
| L1 | Automated conformance with OSS clients: Eclipse Milo (Ignition's stack), open62541 client, asyncua; Eclipse Tahu / Sparkplug TCK; pymodbus client; DNP3/IEC 104 masters from OSS test tools | CI | engineers |
| L2 | Manual connection test with the real SCADA product (trial or owner licence), using a recipe in the docs | owner's lab | owner (or delegated) |
| L3 | Formal certification (OPC Foundation CTT/certification lab) | external, paid | owner decision |

## Recipes

One page per SCADA under `docs/scada/<product>.md` (created by the SCADA research issue):
connection type, endpoint and security settings, how tag paths map
(`Channel.Device.Tag`), what changes when migrating from KEPServerEX, known limits.
