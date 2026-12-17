# RFC 0004: OPC DA bridge (Windows)

- Status: **Draft for the owner** (2026-12-16). Nothing is built. This RFC is the design and licence work that the
  roadmap row "OPC DA server bridge (Windows, north)" and ADR-0009 §3 asked for before any code.
- Date: 2026-12-16
- Builds on: [ADR-0009](../adr/0009-scada-connectivity-strategy.md) (OPC DA through a separate Windows bridge),
  [ADR-0007](../adr/0007-oss-licence-policy.md) (licences), [ADR-0008](../adr/0008-read-only-by-default.md) (read-only),
  [SCADA compatibility](../architecture/scada-compatibility.md).
- Facts about third-party licences below are **the author's understanding and must be checked by the owner or a lawyer**
  before code depends on them. They are marked *(check)*.

## 1. Why

A large part of the KEPServerEX installed base exists because the SCADA side only speaks **OPC DA** (FactoryTalk View
SE/ME, older WinCC and iFIX, AVEVA through OI Gateway, PI interfaces for DA). Those clients cannot use opencap's OPC UA
server. Until opencap can answer OPC DA, those sites cannot leave KEPServerEX, whatever else opencap does.

OPC DA is a COM/DCOM technology: Windows only, 32-bit and 64-bit clients, DCOM security. That is why it is a separate
process and not part of the cross-platform engine.

## 2. Goals and non-goals

Goals (read-only, as everything north of the engine):

- An **OPC DA 2.05a and 3.0 server** that browses, reads (sync and async), and subscribes (groups, update rate,
  deadband, `IOPCDataCallback`) to opencap tags, with OPC DA quality and FILETIME time stamps.
- Item ids equal to opencap's tag path `Channel.Device[.Group].Tag`, the same as KEPServerEX, so a DA client needs only a
  new ProgID or server name.
- Runs as a Windows service next to the engine, installed by the MSI as an optional feature.

Non-goals:

- **Writes.** `IOPCSyncIO::Write` and `IOPCAsyncIO2::Write` return `OPC_E_BADRIGHTS` (items are `OPC_READABLE`). Writing
  to PLCs stays on the audited path of [RFC 0002](0002-write-safety.md).
- OPC HDA, OPC A&E (classic), OPC XML-DA.
- An OPC DA **client** driver (south); a separate roadmap row that can reuse the COM layer of this work.
- Linux or macOS.

## 3. Design

```
SCADA (OPC DA client, 32 or 64 bit)
      │  COM / DCOM
┌─────▼──────────────────────────────────┐
│ opencap-opcda-bridge.exe (Windows svc)  │  COM local server: ProgID OpenCap.OPCDA.1
│  address space = engine's tag tree      │
│  groups, items, callbacks, deadband     │
└─────▲──────────────────────────────────┘
      │  loopback only: engine values API (WebSocket or OPC UA, see §4)
┌─────┴──────────────┐
│ opencap-engine      │
└─────────────────────┘
```

- **Process:** a COM out-of-process server (`LocalServer32`) written in Rust with the `windows` crate (MIT or Apache-2.0) and
  `windows-implement` for the COM objects. One process, one COM class factory, one engine connection shared by all DA
  clients (a client's groups are views on a local cache of the engine's values).
- **Interfaces** (the set clients actually use): `IOPCServer`, `IOPCCommon`, `IConnectionPointContainer`,
  `IOPCItemProperties`, `IOPCBrowseServerAddressSpace` (DA 2.05a) and `IOPCBrowse` (DA 3.0); per group `IOPCGroupStateMgt`,
  `IOPCGroupStateMgt2`, `IOPCItemMgt`, `IOPCSyncIO`, `IOPCSyncIO2`, `IOPCAsyncIO2`, `IOPCAsyncIO3` and `IConnectionPoint`
  for `IOPCDataCallback`; `IOPCShutdown` toward the client. `IOPCServerPublicGroups` and `IOPCPublicGroupStateMgt`
  return `E_NOTIMPL` (rarely used; to confirm against the clients in §8).
- **Quality mapping:** good `0xC0`; stale with value `0x40|substatus last usable (0x44)`; bad communication
  `0x18 (device failure)` or `0x14 (last known)` per the existing conformance table
  `tests/conformance/quality/map.json`; bad configuration `0x04`; initial data not yet read `0x20 (waiting for initial data)`.
- **Data types:** `VT_BOOL`, `VT_I2`, `VT_I4`, `VT_I8` (DA 3.0 clients only), `VT_R4`, `VT_R8`, `VT_BSTR`, arrays as
  `VT_ARRAY | VT_x`. Requested data types are converted with `VariantChangeType` rules; a failed conversion gives
  `OPC_E_BADTYPE` per item.
- **Update rate and deadband:** the group update rate is revised to a multiple of the engine's fastest scan of the
  item's device; percent deadband only for items with an engineering range, as in the OPC UA server.
- **Security:** DCOM is configured by the installer for a named local group (`opencap-opcda-clients`), not "Everyone";
  authentication level `PKT_INTEGRITY` or higher, with a documented DCOM setup for the remote-client case. The bridge
  talks to the engine only over loopback with the engine's bearer token from a protected file.
- **32/64-bit:** the bridge is a 64-bit local server. COM marshals to 32-bit clients (older FactoryTalk, iFIX) through the
  OPC proxy/stub DLL for the type library (§5); the installer registers both the 32-bit and 64-bit views.

## 4. Where the bridge gets its values *(decision for the owner)*

| Option | For | Against |
|---|---|---|
| **A. Engine values API** (WebSocket on loopback, the one the web UI's live values use) | No OPC UA stack in the bridge; change events pushed; a few hundred lines; the bearer token is already the access control | A second client of an API that is not versioned for third parties; needs a documented, stable subscription message |
| **B. opencap's own OPC UA server over loopback** | Reuses a tested, standard interface; the bridge is a pure "UA to DA wrapper" like the OPC Foundation's | Needs an OPC UA client in the bridge (async-opcua is already a workspace dependency); the UA server must be enabled |

Recommended: **A**, with the values API documented as an internal interface (versioned with the engine), because it keeps
the OPC UA server optional and the bridge small. B is the fallback if the API turns out to be too unstable.

## 5. Licensing questions *(owner / lawyer; these gate all code)*

1. **The DA interface definitions.** The OPC DA IDL files and type libraries (`opcda.idl`, `opccomn.idl`, `opcda.tlb`) and the
   marshalling proxy/stub DLL (`opccomn_ps.dll`, `opcproxy.dll`) are the OPC Foundation's. Their licence (the *OPC
   Foundation Redistributable Licence / "Core Components"* terms) *(check)* has historically allowed free redistribution
   with a product but is not an open-source licence. Questions: may the Apache-2.0 repository **contain** the IDL; may the
   MSI **ship** the proxy/stub DLL; is membership of the OPC Foundation required to ship a *server*?
   - If shipping is allowed: the MSI installs them as a separate component under their own licence (the way an installer
     ships a runtime), and `NOTICE`/`deny.toml` document it.
   - If not: the bridge writes **its own** IDL-compatible interface definitions from the published specification
     (interfaces are identified by IIDs and vtable layouts: this is the clean-room route) and its own type library and
     proxy through `windows-rs` or `midl`, and the installer needs nothing from the Foundation. Clients marshal through
     the standard OLE automation marshaller if the interfaces are dual/automation-compatible; DA's custom interfaces need
     a proxy/stub, so this route needs a test with a real DA client before it is trusted.
2. **Existing open-source code is excluded:** OpenOPC and several DA wrappers are GPL (ADR-0007 excludes them), and the
   OPC Foundation's sample servers carry their own terms. Nothing is copied.
3. **Name and trademark:** ProgID `OpenCap.OPCDA.1`; the product says "OPC DA compatible server", never "OPC certified"
   (certification is [L3](../architecture/scada-compatibility.md#test-levels), a paid lab test).
4. **Third-party SCADA names** are used only to describe compatibility.

## 6. Phases

| Phase | Scope | Exit evidence |
|---|---|---|
| D0 | Licence decision (§5) and the choice in §4 recorded as a decision | a decision-log entry |
| D1 | COM skeleton: class factory, `IOPCServer`, one group, `IOPCItemMgt`, `IOPCSyncIO` read, `IOPCBrowse`/`IOPCBrowseServerAddressSpace`, Windows CI job | a Rust client (windows-rs) and the Foundation's sample client, if licensed, browse and read the simulator tags on `windows-latest` |
| D2 | Subscriptions: `IConnectionPoint` + `IOPCDataCallback`, update rate, deadband, quality mapping, shutdown callbacks, `IOPCAsyncIO2/3` | a callback test with 10,000 items at 100 ms; the quality conformance vectors |
| D3 | Service, MSI feature, DCOM setup script, 32-bit client test | install/upgrade/remove on `windows-latest`; a 32-bit client reads through the proxy |
| D4 | L2 with real DA clients | the [L2 checklist](../scada/l2-checklist.md) passed with FactoryTalk View, an iFIX or WinCC DA client, and OI Gateway (owner's lab) |

## 7. Risks

- DCOM configuration is the main support burden, not the code: wrong authentication level or an unconfigured firewall
  gives `RPC_E_ACCESS_DENIED` or timeouts that look like opencap bugs. Mitigation: a `opencap-opcda-bridge diagnose` command
  and a troubleshooting page.
- Windows DCOM hardening changes (the KB5004442 authentication-level change) *(check the current state)* break old DA clients that use
  a low authentication level. The recipe must say which level the bridge needs.
- Clients differ in what they call (`IOPCBrowseServerAddressSpace` flat vs hierarchical, item properties, `OPC_E_*` handling).
  Mitigation: test against at least three different clients before D4.
- No Windows test hardware in the project; CI is `windows-latest` only. Real DA clients are licensed products.

## 8. Test plan

1. Unit tests: quality, type conversion (`VARIANT` round trips), item-id parsing, deadband, group revisions, run on Linux
   for the pure parts (the COM part is `cfg(windows)`).
2. Windows CI: a `windows-rs` test client exercises every interface in §3 against the bridge and a simulator engine.
3. A 32-bit client on `windows-latest` (the 32-bit toolchain builds the test client).
4. A callback soak: 10,000 items, 100 ms, 10 minutes; no leaked COM references (reference counts checked at shutdown).
5. L2 by the owner with real products.

## 9. Questions for the owner

1. **Licence route (§5.1):** may we ship the OPC Foundation proxy/stub, or must the bridge be clean-room? Is OPC
   Foundation membership acceptable if it is needed?
2. **Values source (§4):** option A (the values API) or B (the OPC UA server)?
3. **Priority:** is the first target FactoryTalk View, iFIX, WinCC or OI Gateway? It decides which client the D1
   test uses and which DA 3.0 and 2.05a features come first.
4. **A Windows test machine and a licensed DA client** for D4: who provides them?
5. Is a **separate, optional MSI feature** acceptable, so the core install stays free of COM registration?
