# PLC writes: threat model and hardening pass (RFC 0002)

For the owner. It lists every way a write could reach a PLC that nobody meant, what closes each one, **which test holds it
closed**, and what is still open. First written after phase 1 (D-190, D-194, D-193; the pass itself is D-195), extended with
the drivers of phase 3 (D-590 to D-592) and with the user accounts of RFC 0005 (rows 28 to 31). The write path is compiled into
every shipped build since D-420 and **off by default**. Nothing here was validated on a real PLC: every test runs against a simulator.

**The one rule behind all of it.** A write leaves the engine only through `WriteService` (`opentag-core::writes::service`), and
only after *all* of these hold at that moment: the build has the cargo feature `writes`, the node says `writes.enabled`, the kill
switch is off, this node is the active one of its pair (if it has one), the device and the tag have a grant that an admin set or an engineer wrote in
`project.json`, the role of the caller is in the grant, the value is valid and the current value is good and fresh, the interlocks
hold, all these values were read since the channel was started (D-754), the rate limits are not used up, the request is not a replay,
the identity of the device matches its pin, the confirmation (token, or a second principal) is complete, the accounts of the requester
and the approver are still what they were, and the audit line was written first. What needs no answer of the device, all but the rate
limits, the replay check and the identity, is asked again when the frame has the wire, directly before it goes out (the last look,
D-753). A driver cannot be asked to write anything else: `Driver` has no write method, and a `WriteFrame` can only be built by the
pipeline.

## 1. Vectors and what closes them

| # | How a write could arrive | What closes it |
|---|---|---|
| 1 | **A node writes although nobody chose it.** The write path is compiled into every shipped build (D-420). | Compiled in is not on: with the default configuration the node answers `enabled: false` and every write route refuses until the node switch, the device switch, a grant on the tag and a role are all there. A build with `--no-default-features` and without `writes` has no `Writer`, no pipeline and no write route; CI builds and tests the crates that way too. |
| 2 | **Config: a grant appears without an engineer.** A device or a tag edited through the API. | A grant is set by whoever has the permission `writes.grant` through a route of its own (D-757), which only takes one tag at a time, only while writes are on for the node, and only when the audit log can take the entry; `writes.manage_grants: file` closes that way, and changing that setting takes `writes.switch`, as any change of the block `writes`. Going back to an older version that allows other writes than now is refused until the caller says which are to hold, and bringing the old ones back takes `writes.grant` (D-763). Every other edit of a channel, a device or a tag over the API compares the grants before and after and refuses (422) an edit that adds, changes or drops one; a `PUT` that leaves the grant out keeps it. A tag with a grant cannot be renamed; deleting a device or a tag takes its grant along. No production code builds a `TagWrite` or a `DeviceWrites`. A device or a channel with a grant below it gets no other name and no other channel (D-765): a rename would carry the grant to another path. |
| 3 | **Config: a wildcard or broad grant.** | There is no wildcard form in the schema; numbers need `min`/`max`, strings `max_length` or `allowed`, arrays and structs are not writable, a grant on an unsupported driver or a disabled tag is refused at load. |
| 4 | **Config: writes switched on by accident, or by the wrong person.** | `writes.enabled` defaults to false; turning it on over the API takes the permission `writes.switch`, which an admin has and can give to others, and the password once more; the settings and an older version do not turn it on (D-761); a device needs `writes.enabled` and a pinned identity, and one that is disabled in the project is not written (D-754); the interfaces of a grant must be listed by the node. A reload that flips the node switch writes an audit line (`write.node_state`), and turning writes off cancels what is waiting. |
| 5 | **API: wrong role.** A viewer, an operator on an admin route, an anonymous caller. | Every route asks for a permission of the role of the caller, the one its entry in the contract names (`x-permission`), and a test sends every role to every route. Nobody can make, change or hand out a role with a permission that they lack. An account with access by station (D-764) is refused every route that is not marked for it (`x-station`), and the pipeline checks the station of the device, for the approver too, and again just before the frame. The pipeline checks the role again against the `roles` of the tag. An account whose password was given to it by somebody else can do nothing but choose its own. While there is no account the API answers this computer only and changes nothing but the first login (`POST /api/v1/setup`), which makes an admin once: whoever can send requests on the computer before that can become admin, so make the first account before writes are configured. On the network an engine without accounts answers the open routes only. |
| 6 | **API: a layer is off but the request goes through.** | The first layer that is off refuses, with a reason code and an audit line. The pipeline tests try every combination of six layers against a fake host; the end-to-end tests repeat it with a real engine and count the frames in a proxy: 5 layers for Modbus TCP (32 combinations), 6 with the identity pin for Logix, Modbus RTU, MELSEC and S7 (64 each). In a batch (D-759) every value passes the same checks, twice. |
| 7 | **API: a bad value.** Wrong type, out of range, NaN, a step too large, a stale current value, an interlock false or unknown. | Validation in the core before any driver code; values are refused, never clamped; the current value must be good and at most 2 x its scan old for every write. The store keeps the last values when a reload starts a channel again, and they can be from another address or another PLC: for a write they count only when the worker that runs now has read them (D-754). |
| 8 | **API: the value does not fit the PLC.** A float tag that is really an INT, a bit in a word, an array, a string, a read-only area. | The driver refuses by shape (`Writer::refusal`, asked first) and again before the socket; Logix also compares the type the controller reports with the config. |
| 9 | **UI.** A button, a script in the browser. | The UI is only a client of the same routes; it cannot confirm for someone else, skip the token, or the second person. A browser sends the request time in `X-Request-Date` (D-192), nothing else is relaxed. Every server-side row of this table holds for the UI. |
| 10 | **MQTT north (SubDevice JSON, IoT Gateway, streams).** A message that writes. | The publishers only publish. Two source files may subscribe: the Sparkplug node (row 11) and the witness of a redundant pair, which reads lease messages only. |
| 11 | **Sparkplug B.** An NCMD/DCMD that writes a metric. | The only subscribed commands are NCMD/DCMD/STATE; the only command executed is `Node Control/Rebirth`, every other metric is refused and counted. |
| 12 | **OPC UA server.** A client writes a variable, calls a method. | Every variable is `CurrentRead` and every write is refused, unless the node lists `opcua_server` in `writes.interfaces` and the grant of the tag has it too (D-820). Then a write passes the same pipeline, checks and last look as one over the API. The user needs a `write_role`, which only the file of the node gives; the session must have been activated over `SignAndEncrypt`, which its token says, and the client certificate must be in the trust list. The server looks at the session, the certificate and the role again directly before the frame. Anonymous users, the single `username_env` user, tags with `two_person`, dynamic tags and system tags are always refused. A client that gave up, or that asked more than 10 s ago, has nothing sent for it. A resent message is refused by the secure channel, which numbers them. The server knows the pipeline only as a trait that the engine implements: its crate can still not name a driver or the pipeline (row 26). `Call`, history update and the methods that would change a condition are refused. |
| 13 | **KEP import, CSV import, merge of an import into a project.** An importer creates tags with grants. | An importer produces no `write` and no `writes` block (`Read/Write` in a KEPServerEX tag CSV is imported as read-only, with a warning), and a merge into an existing project neither creates, changes nor drops a grant. A new importer needs its own test of the same kind. |
| 14 | **Another driver.** PCCC and DF1, FINS, OPC UA client, DNP3, BACnet, SNMP, ADS, IEC 104, EtherNet/IP (`enip`): read-only. Modbus TCP, Logix, Modbus RTU, MELSEC MC (D-590 to D-592) and S7 (D-758) have a writer, and a read path next to it. | A driver can write only when its crate has a `Writer` **and** its name is in `WRITE_DRIVERS` (a grant on any other driver is refused at load). The others have no `Writer`, and each keeps its read-only guard: no source names a write service, and the send function refuses every request that is not a read. The read path of a driver with a writer has the same guard. The libplctag binding declares no write function. |
| 15 | **A frame nobody approved.** A driver (or a test helper in production code) builds a write. | `WriteFrame::new` is `pub(crate)`; the only other constructor is named `unchecked_for_tests` and the build fails if a `src/` file outside the pipeline names it. The Modbus TCP and Modbus RTU writers build FC05/06/15/16/22 only, the Logix writer 0x4D only, the MELSEC writer 1401 only (one or two words, or one bit), the S7 writer 0x05 only (one item: one bit, or one to four bytes in `DB` or `M`), from the address of the approved frame; the RTU writer also refuses the broadcast unit id 0. |
| 16 | **Replay.** The same request sent again, an old one resent, a duplicate at the same instant. | `Idempotency-Key` (24 h, rebuilt from the audit file after a restart) and a request time within 60 s of the clock of the node. The key is reserved when it is checked, so two simultaneous requests with one key cannot both pass. |
| 17 | **Clock skew.** | The request time is checked against the clock of the node (60 s); tokens and pending requests expire by that clock. A client with a wrong clock is refused as a replay. A *node* clock stepped back extends the life of a token by the step (see G2). |
| 18 | **Two-person bypass.** The requester approves, one person holds two accounts, an approver without a write role, approval of a single-confirmation request. | The approver must be a different principal (the name of the account, compared without regard to case), with a role in the `roles` of the tag; the checks run again at approval; two accounts cannot have the same name in another case; the principal is the name as it is stored, however it was typed at the sign-in; the modes do not mix, also when a reload changes `confirm` while a write of a grant with `none` waits (D-754). What an admin can do about it is row 28. |
| 19 | **Token reuse.** A confirmation token used twice, by another user, after a config change, guessed. | 256-bit random token, constant-time compare, single use, bound to the principal, the value (typed again), the config revision and the identity pin, 60 s life; it is never written to the audit log or returned by a list. The revision is the one of the devices that run, in one answer with the device, so a preview that is made while a reload comes is void after it. It is made of the bytes that were loaded, so a project that is saved while the engine starts or reads it does not lend its revision to other devices (D-754). |
| 20 | **Kill switch fails.** It is thrown and writes continue; it is undone by a restart or reload; a write races it. | `writes.disabled` is checked with a `stat` on every request, survives restarts and reloads, and no route turns writes on. If the file cannot be created the switch still holds in memory and the answer says it is not persistent, and a file that cannot be looked at counts as there. A write that waits for the wire, behind a slow request or a browse, or for a serial line that it shares, is refused by the last look (D-753), which asks for the switch once more at its very end. A frame already on the wire finishes and is audited; the next is refused. What waits for a confirmation or an approval is cancelled for good, and so is a request that is in its checks at that moment, also when the switch is off again at their end (D-754). A `writes.disabled` made by hand refuses, but cancels nothing: what waited can be confirmed when the file is gone within 60 s, or 5 min for `two_person`. |
| 21 | **Audit tampering or loss.** A line edited or removed, the audit file unwritable, rotation drops lines, retention too short. | Hash chain (`opentag-engine audit-verify`); a write whose `write.request` or `write.sending` line cannot be written is refused (fail closed); what a full disk or a loss of power left of a line is cut off, so that it spoils neither the next entry nor the chain; rotation never overwrites; retention follows `writes.audit_retention_days` (at least 365). The status gives the audit head so a removed last line can be detected from outside. |
| 22 | **An outcome that is not what the client thinks.** A timeout reported as failed and retried, a read-back that disagrees. | A timeout after sending is `unknown`, never `failed`, and one before it, because a serial line stays busy, is `write.not_sent`; the Modbus exceptions 05 and 0B do not say that the device did not write, and are `unknown` too (D-754); the read-back decides, and only one that took place after the write and where the write went; nothing is ever retried (one frame per request, counted on the wire); a mismatch is its own state. |
| 23 | **Concurrency.** Two writes to one device interleave, or race a poll or a reload. | One at a time per device (a lock around check, audit, send, read-back), on the wire lock of the channel. The last look (D-753) comes when the write has that lock: the current value has to be good and fresh, the interlocks have to hold, the device and its grant have to be those that were checked, and the worker that sends has to be the one that runs. A write that comes right after a reload is refused until the tags have been read again (row 7). |
| 24 | **Secrets.** A password, a session or the confirmation token in a log or the audit. | The API logs refusals with the *name* of the account, never the secret, and the name of a wrong try only when there is such an account; the detail of an audit line is built from a fixed list of fields and the confirmation token is not one of them (no test looks for it). |
| 25 | **Cross-site requests from a browser.** | The session goes in a header of its own, no cookies, no CORS headers: a page on another origin cannot send that header (the preflight fails) and has no session anyway. The engine never asks a browser for HTTP Basic; should a proxy have done so, a request with Basic that changes something is refused when its `Origin` is another site. `api.cors_origins` lets another origin open the live feed, which cannot write, and use Basic. That there are no cookies and no CORS headers is by design, without a test. |
| 26 | **The other servers and the consumers of values.** A Modbus TCP, IEC 104 or DNP3 master sends a write or a command to this node; a stream, an alarm, a derived tag or the data logger writes back. | Each server refuses every function that would change something, in the way its protocol does, and counts it. No north crate has a driver, a serial port or the libplctag binding in its build, none can switch the write path on, and all a server can ask of the engine is one value by name. |
| 27 | **A redundant pair (RFC 0003).** The standby writes, or takes over the write switch of the other node. | The active role is one of the layers of row 6: a standby refuses with `write.standby`. What waits for a confirmation or an approval, or is in its checks, when the node becomes the standby is cancelled, so nobody confirms it when the node is active again and the other one has written meanwhile (D-754). The last look (D-753) asks for the role again directly before the frame, and for the fence too: a node whose lease ran out while the write waited, because it was frozen for example, sends nothing if its clock went on meanwhile; a computer that was suspended, or a virtual machine that was paused, can still send it before it hears the other node. The project the standby copies carries the grants of the active node, because they are part of `project.json`; `node.yaml` is never copied, so each node has its own `writes.enabled`, and its own kill switch: a stop has to be made on both. Only a node with the secret of the pair can hand a project over. What is still open is G1. |
| 28 | **An admin makes the second person.** Accounts can be made over the API: an admin makes two operators and is both, or an operator for a grant that leaves admins out. With tokens that took access to the environment of the service. | It cannot be prevented while admins make accounts, so it is made visible and can be switched off. A change over the API that cannot be recorded in the audit log is not made. One on the command line is in force at once: it stands in `users.json` until the engine can put it into the log, with the time it was done. While the log cannot be written, no write to a PLC is made either. Only an admin sees those entries. An account with a password from somebody else can neither ask for a write nor approve one until it has chosen its own, unless it was made without that, which the entry says. With `api.manage_users: command_line` in `node.yaml` the API changes no account but the password of the caller, and accounts are made by whoever can log on to the node; no route changes that setting. What is left is G4. |
| 29 | **A write of somebody who is gone.** Its author or its approver is removed, disabled, or gets another role or another password while the request waits, waits for the device, or is being recorded. | A change of an account cancels its waiting requests and previews, and that is audited; a request that begins to wait at the same moment is cancelled too. The requester and the approver are looked up again right before the frame is sent, under the lock of the device, before the `write.sending` line and once more when the frame has the wire: both must be there, enabled, with the role they had and a password of their own, and nobody else may have changed the account or made it anew since. If not, nothing is sent and the reason is `write.account`. Whoever changes their own password stays the same person. A change on the command line is seen within about a second, also one that was undone again by then. Every wait is before this last look, and so it is for the kill switch and all the other layers (D-753): the one for the wire, which a browse can make five minutes long, and with Modbus RTU the one for the serial line and for the gap between two frames. What is left: a frame that has begun to go out finishes. |
| 30 | **A request that was held back.** Its headers are sent while the account is in order, and its body long after the account was removed. | Who asks is known from the headers and looked up again when the body has arrived: a session that ended, an account that changed or another role is a 401 and nothing is done. A body has to arrive within 60 s (an import: 10 min). |
| 31 | **A guessed password.** An account is only as good as its password. | After 5 wrong tries for a name from one address each next one waits, 1 s doubling to 60 s, and after 30 in a minute an address waits for every name it has not signed in as; many tries at once do not get past that. The answer does not tell whether there is such an account. A password has at least 10 characters, and a wrong try is in the log with its address. |

### The tests of each row

Written as `file::test`, the file from `engine/`. A test that is renamed or moved is renamed here in the same change. The tests of
the pipeline and of the writers need the cargo feature `writes`, which `cargo test` in `engine/` has on; `writes_gate.rs` of row 1
is compiled only without it and runs in the CI step "Without the write path" (`.github/workflows/rust-engine.yml`).

**Row 1**

- `crates/opentag-engine/tests/writes_in_release.rs::every_shipped_build_has_the_write_path_compiled_in`
- `crates/opentag-engine/tests/writes_in_release.rs::a_default_configuration_is_off_and_each_layer_is_needed_before_a_write_is_allowed`
- `crates/opentag-core/tests/no_write_in_driver_trait.rs::the_driver_trait_has_no_write_method`
- `crates/opentag-core/tests/no_write_in_driver_trait.rs::the_writer_capability_exists_only_in_the_writes_module`
- `crates/opentag-core/tests/no_write_in_driver_trait.rs::a_build_without_the_feature_has_no_writes_module`
- `crates/opentag-api/tests/api/writes_gate.rs::without_the_feature_there_is_no_write_route`

**Row 2**

- `crates/opentag-core/tests/project_edit.rs::an_edit_of_a_device_or_a_tag_cannot_add_change_or_drop_a_grant`
- `crates/opentag-core/tests/project_edit.rs::a_grant_has_its_own_change`
- `crates/opentag-core/tests/move_edit.rs::a_write_grant_never_moves`
- `crates/opentag-core/tests/project_edit.rs::a_node_can_keep_its_grants_out_of_the_api`
- `crates/opentag-engine/tests/writes_e2e.rs::an_admin_makes_a_tag_writable_over_the_api_and_an_operator_writes_it`
- `crates/opentag-engine/tests/writes_e2e.rs::editing_a_device_over_the_api_keeps_its_grants_and_cannot_change_them`
- `crates/opentag-core/tests/tag_references.rs::a_write_grant_stops_a_rename_and_an_interlock_that_reads_the_tag_does_too`
- `crates/opentag-core/tests/group_edit.rs::a_write_grant_refuses_the_rename_and_goes_with_a_deleted_tag`
- `crates/opentag-core/tests/no_grants_from_code.rs::no_production_code_creates_a_write_grant`

**Row 3**

- `crates/opentag-core/src/config/grants.rs::what_the_rfc_requires_is_enforced`
- `crates/opentag-core/src/config/grants.rs::driver_scale_and_enabled_rules`
- `crates/opentag-core/src/config/grants.rs::strings_bools_and_allowed_sets`
- `crates/opentag-core/src/config/grants.rs::the_dtypes_of_d470_take_no_write_grant`
- `crates/opentag-core/src/config/grants.rs::an_array_tag_takes_no_write_grant`
- `crates/opentag-core/src/config/grants.rs::two_person_cannot_be_offered_to_an_interface_that_cannot_confirm`
- `crates/opentag-core/tests/config_conformance.rs::invalid_fixtures_are_refused_with_the_expected_error`,
  with the vectors `project_write_*.json`, `project_group_disabled_has_write_grant.json` and `node_writes_*.json` of `tests/conformance/config/invalid/`

**Row 4**

- `crates/opentag-core/src/config/grants.rs::the_node_section_has_safe_defaults_and_hard_limits`
- `crates/opentag-core/src/config/grants.rs::a_device_needs_a_pinned_identity_to_enable_writes`
- `crates/opentag-core/src/config/grants.rs::grants_that_the_node_does_not_list_warn_or_fail`
- `crates/opentag-engine/tests/writes_e2e.rs::writes_are_off_by_default_even_with_grants_in_the_project`
- `crates/opentag-core/tests/writes_pipeline.rs::a_changed_node_switch_is_audited_and_the_status_gives_the_audit_head`
- `crates/opentag-core/tests/writes_pipeline.rs::turning_writes_off_in_the_config_cancels_what_is_waiting`

**Row 5**

- `crates/opentag-engine/tests/writes_e2e.rs::single_and_two_person_writes_against_a_real_engine`
- `crates/opentag-api/tests/api/auth.rs::without_any_account_it_only_reads_and_only_for_this_computer`
- `crates/opentag-api/tests/api/auth.rs::without_any_account_the_network_gets_the_open_routes_and_nothing_else`
- `crates/opentag-api/tests/api/auth.rs::while_the_accounts_cannot_be_read_nobody_is_let_in_and_nobody_is_first`
- `crates/opentag-api/tests/api/auth.rs::an_account_has_a_name_and_a_role`
- `crates/opentag-api/tests/api/auth.rs::an_operator_reads_and_changes_no_configuration`
- `crates/opentag-api/tests/api/auth.rs::somebody_has_to_sign_in_for_everything_that_is_not_open`
- `crates/opentag-api/tests/api/auth.rs::before_it_has_a_password_of_its_own_an_account_can_do_nothing_but_choose_one`
- `crates/opentag-api/tests/api/setup.rs::the_first_login_is_made_on_the_computer_of_the_engine`
- `crates/opentag-api/tests/api/setup.rs::with_accounts_the_first_login_is_over_whoever_asks`
- `crates/opentag-engine/tests/accounts_e2e.rs::an_engine_on_the_network_without_an_account_runs_and_is_locked`
- `crates/opentag-api/src/paths.rs::the_guard_takes_what_the_contract_says`
- `crates/opentag-api/tests/api/roles.rs::every_route_takes_the_permissions_of_the_contract_and_no_others`
- `crates/opentag-api/tests/api/roles.rs::a_grant_that_is_spelled_otherwise_takes_the_same_permission`
- `crates/opentag-core/src/accounts/edit.rs::nobody_gives_or_takes_what_they_may_not_do_themselves`
- `crates/opentag-api/tests/api/stations.rs::an_operation_is_open_at_a_station_when_the_contract_says_so`
- `crates/opentag-api/tests/api/stations.rs::rights_hold_at_their_station_and_not_at_the_next`
- `crates/opentag-core/tests/writes_pipeline.rs::access_to_a_station_writes_there_as_an_operator_and_nowhere_else`
- `crates/opentag-core/tests/writes_pipeline.rs::the_second_person_needs_the_station_too`

**Row 6**

- `crates/opentag-core/tests/writes_pipeline.rs::every_layer_alone_stops_the_write_with_zero_frames`
- `crates/opentag-core/tests/writes_pipeline.rs::a_frame_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-core/tests/writes_pipeline.rs::a_device_without_a_writer_is_refused_on_the_record_and_counts_against_nobody`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::every_layer_alone_keeps_write_frames_off_the_wire`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::on_the_wire_a_frame_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::every_layer_alone_keeps_write_frames_off_the_wire`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::on_the_wire_a_frame_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::every_layer_alone_keeps_write_frames_off_the_wire`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::on_the_wire_a_frame_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::every_layer_alone_keeps_write_commands_off_the_wire`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::on_the_wire_a_command_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::every_layer_alone_keeps_writes_off_the_wire`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::on_the_wire_a_command_appears_if_and_only_if_every_layer_is_on`
- `crates/opentag-core/tests/writes_pipeline.rs::one_value_that_is_refused_refuses_the_batch_and_every_reason_is_given`
- `crates/opentag-core/tests/writes_pipeline.rs::a_layer_that_is_off_refuses_a_batch_once`
- `crates/opentag-core/tests/writes_pipeline.rs::a_batch_that_would_run_into_a_limit_does_not_begin`

**Row 7**

- `crates/opentag-core/src/writes/validate.rs::type_is_exact`
- `crates/opentag-core/src/writes/validate.rs::range_is_refused_never_clamped`
- `crates/opentag-core/src/writes/validate.rs::non_finite_numbers_are_refused`
- `crates/opentag-core/src/writes/validate.rs::allowed_set_and_strings`
- `crates/opentag-core/src/writes/validate.rs::raw_outside_its_range_is_refused`
- `crates/opentag-core/src/writes/validate.rs::the_dtypes_of_d470_are_never_written`
- `crates/opentag-core/src/writes/interlock.rs::true_false_unknown_and_stale`
- `crates/opentag-core/src/writes/interlock.rs::not_equal_numbers_and_unknown_tags`
- `crates/opentag-core/src/store.rs::a_value_from_before_a_reload_is_not_current_until_the_new_writer_has_read_the_tag`
- `crates/opentag-core/src/store.rs::a_reader_with_the_slot_from_before_a_reload_finds_nothing_current_in_it`
- `crates/opentag-engine/src/runtime/write_tests.rs::after_a_reload_no_write_goes_out_on_an_interlock_that_was_read_at_its_old_place`
- `crates/opentag-engine/src/runtime/write_tests.rs::after_a_reload_that_starts_its_channel_again_a_write_is_refused_at_once_until_its_tags_have_been_read`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_reload_that_leaves_its_channel_alone_does_not_hold_a_write_up`
- `crates/opentag-core/tests/writes_pipeline.rs::validation_rules_refuse_with_their_reasons_and_no_frame`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::an_interlock_that_is_false_keeps_the_frame_off_the_wire`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::an_interlock_that_is_false_keeps_the_frame_off_the_wire`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::an_interlock_that_is_false_keeps_the_frame_off_the_wire`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::an_interlock_that_is_false_keeps_the_command_off_the_wire`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::an_interlock_that_is_false_keeps_the_command_off_the_wire`

**Row 8**

- `drivers/modbus_tcp/tests/modbus_write.rs::what_cannot_be_written_is_refused_before_the_socket`
- `drivers/modbus_tcp/tests/modbus_write.rs::a_refused_tag_puts_nothing_on_the_wire`
- `drivers/modbus_rtu/tests/rtu_write.rs::a_refused_tag_puts_nothing_on_the_wire`
- `drivers/melsec_mc/tests/mc_write.rs::what_cannot_be_written_is_refused_before_the_socket`
- `drivers/melsec_mc/tests/mc_write.rs::a_refused_tag_puts_nothing_on_the_wire`
- `drivers/s7/tests/s7_write.rs::what_cannot_be_written_is_refused_before_the_socket`
- `drivers/s7/tests/s7_write.rs::a_refused_tag_puts_nothing_on_the_wire`
- `drivers/ab_logix/tests/logix_write.rs::what_cannot_be_written_is_refused_by_shape`
- `drivers/ab_logix/tests/logix_write.rs::a_tag_that_is_not_what_the_config_says_puts_nothing_on_the_wire`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::with_every_layer_on_exactly_the_granted_frames_appear`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::with_every_layer_on_exactly_the_granted_frames_appear`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::with_every_layer_on_exactly_the_granted_frames_appear`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::with_every_layer_on_exactly_the_granted_commands_appear`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::with_every_layer_on_exactly_the_granted_commands_appear`

**Row 9**

- `crates/opentag-engine/tests/writes_e2e.rs::the_request_time_may_come_in_x_request_date`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::whoami_tells_a_client_whether_to_show_write_controls`

**Row 10**

- `crates/opentag-north/tests/no_mqtt_subscription.rs::only_sparkplug_and_the_witness_of_a_pair_subscribe`

**Row 11**

- `north/sparkplug/tests/vectors.rs::command_vectors`

**Row 12**

- `north/opcua/tests/server.rs::variables_are_current_read_only_and_every_write_service_is_refused`
- `north/opcua/tests/writes.rs::a_server_without_a_writer_has_nothing_that_can_be_written`
- `north/opcua/tests/writes.rs::the_levels_say_what_can_be_written_and_who_can`
- `north/opcua/tests/writes.rs::values_are_written_in_order_and_each_has_the_answer_of_the_pipeline`
- `north/opcua/tests/writes.rs::a_client_stands_behind_its_write_until_it_is_sent`
- `north/opcua/tests/open62541_client.rs::open62541_writes_a_granted_tag_and_is_refused_elsewhere`
- `north/opcua/tests/milo_client.rs::milo_writes_a_granted_tag_and_is_refused_elsewhere`
- `crates/opentag-core/tests/writes_pipeline.rs::every_layer_alone_stops_a_write_of_scada_with_zero_frames`
- `crates/opentag-core/tests/writes_pipeline.rs::a_client_that_leaves_before_the_frame_goes_out_has_written_nothing`
- `crates/opentag-core/tests/writes_pipeline.rs::a_client_whose_writes_are_late_is_not_suspended`
- `crates/opentag-core/tests/writes_pipeline.rs::a_grant_for_scada_alone_does_not_let_the_api_write`
- `crates/opentag-core/tests/writes_pipeline.rs::a_scada_client_that_is_refused_again_and_again_is_suspended_and_does_not_fill_the_log`
- `crates/opentag-core/tests/config_versions.rs::a_user_of_the_opc_ua_server_is_not_given_a_write_role_over_the_api`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::a_client_writes_a_granted_tag_and_is_refused_everywhere_else`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::only_a_user_with_a_role_over_an_encrypted_connection_writes`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::each_switch_alone_keeps_every_write_from_the_wire`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::turning_the_writes_of_the_server_off_takes_a_reload_and_no_restart`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::a_write_whose_client_gave_up_before_it_was_sent_is_never_sent`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::a_write_of_a_client_that_is_gone_is_not_sent_later`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::a_user_who_has_lost_the_role_writes_nothing_while_a_reload_goes_on`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::a_node_that_stops_waits_for_the_outcome_of_a_write`
- `crates/opentag-engine/src/runtime/client_write_tests.rs::the_outcome_of_a_write_is_recorded_when_its_client_gave_up_meanwhile`
- `north/opcua/tests/server.rs::call_and_history_update_are_refused`
- `north/opcua/tests/conditions.rs::the_methods_that_would_change_a_condition_are_refused_and_change_nothing`

**Row 13**

- `crates/opentag-core/tests/kep_import.rs::an_import_never_creates_a_write_grant`
- `crates/opentag-core/tests/kep_csv.rs::an_import_creates_no_write_grant`
- `crates/opentag-core/tests/import_merge.rs::a_write_grant_is_never_created_changed_or_dropped_by_a_merge`
- `crates/opentag-core/tests/no_grants_from_code.rs::no_production_code_creates_a_write_grant`

**Row 14**

- `crates/opentag-drivers/tests/writers.rs::a_driver_has_a_writer_if_and_only_if_it_is_enabled_for_writes`
- `crates/opentag-core/src/config/grants.rs::only_the_listed_drivers_take_a_grant_or_a_device_switch`
- `drivers/s7/tests/read_only.rs::the_read_path_never_names_a_write`
- `drivers/s7/tests/read_only.rs::every_buildable_request_is_a_read`
- `drivers/s7/tests/read_only.rs::write_var_plc_control_and_block_services_are_refused`
- `drivers/opcua_client/tests/read_only.rs::the_driver_sources_name_no_write_service`
- `drivers/snmp/tests/read_only.rs::no_source_names_a_write`
- `drivers/snmp/tests/read_only.rs::the_session_is_only_asked_to_read`
- `drivers/ads/tests/read_only.rs::no_source_names_a_write`
- `drivers/ads/tests/read_only.rs::the_commands_that_can_change_a_plc_cannot_be_built`
- `drivers/ads/tests/read_only.rs::every_frame_the_encoder_makes_is_command_1_2_4_6_or_7`
- `drivers/enip/tests/read_only.rs::no_source_names_a_write_a_connection_or_another_service`
- `drivers/enip/tests/read_only.rs::the_services_that_write_or_connect_never_appear_as_the_service_byte`
- `drivers/iec104/tests/read_only.rs::no_source_names_a_command`
- `crates/opentag-iec104/tests/read_only.rs::every_request_is_an_interrogation_or_a_read`
- `crates/opentag-iec104/tests/read_only.rs::only_request_rs_builds_a_sendable_asdu`
- `drivers/ab_df1/tests/driver.rs::only_read_commands_can_be_sent`
- `crates/opentag-dnp3/tests/frames.rs::no_request_this_codec_builds_can_change_the_process`
- `crates/opentag-bacnet/src/guard.rs::every_other_service_is_refused`
- `crates/opentag-bacnet/src/guard.rs::what_a_read_only_client_sends_passes`
- `drivers/omron_fins/src/wire.rs::only_the_three_read_commands_pass_the_guard`
- `crates/opentag-plctag-sys/tests/read_only.rs::the_ffi_crate_declares_only_allow_listed_read_functions`
- `crates/opentag-plctag-sys/tests/read_only.rs::no_engine_source_binds_or_calls_a_write_function`
- `drivers/ab_logix/tests/read_only.rs::the_read_path_never_names_a_write_service`
- `drivers/ab_logix/tests/read_only.rs::a_write_service_is_refused_even_inside_a_multiple_service_packet`
- `drivers/melsec_mc/tests/read_only.rs::the_read_path_never_names_a_write_command`
- `drivers/melsec_mc/tests/read_only.rs::a_write_or_control_frame_is_refused_for_every_subcommand`
- `drivers/modbus_tcp/tests/modbus_read_only.rs::the_read_path_never_names_a_write_api`
- `drivers/modbus_tcp/tests/modbus_read_only.rs::a_planned_block_only_uses_read_function_codes`
- `drivers/modbus_rtu/tests/rtu_plan_and_read_only.rs::the_read_path_never_names_a_write_api`
- `drivers/modbus_rtu/tests/rtu_plan_and_read_only.rs::a_block_with_another_function_code_is_never_sent`

**Row 15**

- `crates/opentag-core/tests/no_write_in_driver_trait.rs::no_source_file_builds_an_unapproved_frame`
- `drivers/modbus_tcp/tests/modbus_read_only.rs::the_write_module_is_feature_gated_and_uses_only_the_listed_requests`
- `drivers/modbus_rtu/tests/rtu_plan_and_read_only.rs::the_write_module_is_feature_gated_and_uses_only_the_listed_requests`
- `drivers/modbus_rtu/tests/rtu_write.rs::the_broadcast_address_and_reserved_units_are_never_written`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::a_device_configured_with_the_broadcast_unit_id_is_never_written`
- `drivers/melsec_mc/tests/read_only.rs::the_write_module_is_feature_gated_and_sends_only_the_batch_write`
- `drivers/melsec_mc/tests/mc_write.rs::the_write_door_lets_through_one_command_and_nothing_else`
- `drivers/s7/tests/read_only.rs::the_write_module_is_feature_gated_and_sends_only_write_var`
- `drivers/s7/tests/s7_write.rs::the_write_door_lets_through_one_job_and_nothing_else`
- `drivers/ab_logix/tests/read_only.rs::the_write_module_is_feature_gated_and_carries_one_service`

**Row 16**

- `crates/opentag-core/tests/writes_pipeline.rs::replays_are_refused_and_survive_a_restart`
- `crates/opentag-core/tests/writes_pipeline.rs::one_key_used_by_many_requests_at_once_writes_once`
- `crates/opentag-core/tests/writes_pipeline.rs::a_key_is_not_burned_by_a_request_that_was_never_accepted`
- `crates/opentag-engine/tests/writes_e2e.rs::the_request_time_may_come_in_x_request_date`

**Row 17**

- `crates/opentag-core/tests/writes_pipeline.rs::previews_and_pending_requests_expire`
- `crates/opentag-core/tests/writes_pipeline.rs::replays_are_refused_and_survive_a_restart`

**Row 18**

- `crates/opentag-core/tests/writes_pipeline.rs::two_person_needs_a_second_principal`
- `crates/opentag-core/tests/writes_pipeline.rs::approval_runs_the_checks_again`
- `crates/opentag-core/tests/writes_pipeline.rs::the_two_person_rule_ignores_case_and_the_modes_do_not_mix`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_that_nobody_confirmed_is_not_sent_when_its_grant_wants_a_confirmation_by_then`
- `crates/opentag-engine/tests/accounts_e2e.rs::a_name_in_another_case_is_the_same_principal`
- `crates/opentag-engine/tests/writes_e2e.rs::single_and_two_person_writes_against_a_real_engine`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::the_full_v2_path_two_person_maintenance_kill_switch_and_audit`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::the_full_v2_path_two_person_maintenance_kill_switch_and_audit`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::two_person_the_kill_switch_across_a_restart_and_the_audit`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::two_person_the_kill_switch_across_a_restart_and_the_audit`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::two_person_the_kill_switch_across_a_restart_and_the_audit`

**Row 19**

- `crates/opentag-core/tests/writes_pipeline.rs::the_token_is_bound_and_single_use`
- `crates/opentag-core/tests/writes_pipeline.rs::a_batch_is_previewed_and_confirmed_as_one_and_written_in_its_order`
- `crates/opentag-core/tests/writes_pipeline.rs::a_batch_that_waits_is_cancelled_or_expires_as_a_whole`
- `crates/opentag-core/tests/writes_pipeline.rs::a_preview_of_the_configuration_before_a_reload_is_void_after_it`
- `crates/opentag-core/tests/writes_pipeline.rs::every_line_about_a_write_has_the_revision_whose_address_it_names`
- `crates/opentag-core/tests/writes_pipeline.rs::an_address_and_its_revision_belong_together_whenever_a_reload_comes`
- `crates/opentag-core/src/config/loader.rs::a_version_that_is_saved_while_another_is_loaded_never_goes_by_its_revision`
- `crates/opentag-engine/src/runtime/tests.rs::a_project_that_is_saved_while_the_engine_starts_is_a_pending_change`
- `crates/opentag-engine/src/runtime/write_tests.rs::what_somebody_was_shown_is_void_when_a_reload_came_while_the_request_waited_for_the_device`
- `crates/opentag-engine/src/runtime/write_tests.rs::what_somebody_was_shown_while_a_reload_had_not_put_its_devices_in_place_is_void_after_it`
- `crates/opentag-core/tests/writes_pipeline.rs::previews_and_pending_requests_expire`

**Row 20**

- `crates/opentag-core/tests/writes_pipeline.rs::the_kill_switch_cancels_pending_survives_a_restart_and_has_no_off_call`
- `crates/opentag-core/tests/writes_pipeline.rs::a_request_that_was_in_its_checks_when_everything_was_cancelled_does_not_begin_to_wait`
- `crates/opentag-core/tests/writes_pipeline.rs::a_request_that_is_cancelled_after_its_checks_takes_no_other_one_with_it`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_that_needs_no_confirmation_goes_when_the_stop_is_over_by_the_end_of_its_checks`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_in_flight_when_the_switch_is_thrown_finishes_and_the_next_is_refused`
- `crates/opentag-core/tests/writes_pipeline.rs::what_changes_while_a_batch_is_written_stops_the_rest_of_it`
- `crates/opentag-core/tests/writes_pipeline.rs::the_kill_switch_holds_even_when_its_file_cannot_be_created`
- `crates/opentag-core/tests/writes_pipeline.rs::a_kill_switch_file_that_cannot_be_looked_at_counts_as_there`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_that_waited_for_the_wire_goes_out_only_if_it_would_still_be_allowed`
- `crates/opentag-core/tests/writes_pipeline.rs::what_the_last_look_refuses_is_recorded_once_and_counts_against_nobody`
- `crates/opentag-core/tests/writes_pipeline.rs::what_is_switched_off_during_the_last_look_still_stops_the_write`
- `drivers/modbus_rtu/tests/rtu_write.rs::a_frame_is_ready_when_the_line_is_free_and_the_gap_is_over_and_goes_out_when_it_is_sent`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_kill_switch_is_thrown_while_it_waits`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_a_reload_turns_writes_off_while_it_waits`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_engine_stops_while_it_waits`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_that_waited_for_the_wire_goes_out_once_when_nothing_changed`
- `crates/opentag-engine/tests/writes_e2e.rs::the_kill_switch_stops_writes_and_survives_a_restart`

**Row 21**

- `crates/opentag-core/src/config/audit.rs::lines_are_chained_and_a_change_is_found`
- `crates/opentag-core/src/config/audit.rs::rotation_keeps_every_file_the_chain_runs_across_them_and_reads_cover_all`
- `crates/opentag-core/src/config/audit.rs::prune_deletes_only_rotated_files_older_than_the_retention`
- `crates/opentag-core/src/config/audit.rs::an_entry_that_could_not_be_written_leaves_nothing_behind_that_spoils_the_next`
- `crates/opentag-core/src/config/audit.rs::half_a_line_of_before_the_start_is_no_entry_and_the_chain_goes_on`
- `crates/opentag-core/tests/writes_pipeline.rs::a_node_that_cannot_write_its_audit_does_not_write`
- `crates/opentag-core/tests/writes_pipeline.rs::a_batch_whose_audit_lines_cannot_be_written_is_not_accepted`
- `crates/opentag-core/tests/writes_pipeline.rs::a_changed_node_switch_is_audited_and_the_status_gives_the_audit_head`
- `crates/opentag-engine/src/run.rs::the_configured_audit_retention_is_honoured_and_never_below_a_year`

**Row 22**

- `drivers/modbus_tcp/tests/modbus_write.rs::no_answer_or_a_lost_connection_after_sending_is_unknown_and_not_retried`
- `drivers/ab_logix/tests/logix_write.rs::no_answer_or_a_lost_connection_after_sending_is_unknown_and_not_retried`
- `drivers/modbus_rtu/tests/rtu_write.rs::no_answer_after_sending_is_unknown_not_retried_and_closes_the_line`
- `drivers/modbus_rtu/tests/rtu_write.rs::a_connection_lost_after_sending_is_unknown`
- `drivers/modbus_tcp/tests/modbus_write.rs::an_exception_that_does_not_say_that_nothing_was_written_is_unknown`
- `drivers/modbus_rtu/tests/rtu_write.rs::an_exception_that_does_not_say_that_nothing_was_written_is_unknown_and_the_line_stays_open`
- `drivers/melsec_mc/tests/mc_write.rs::no_answer_after_sending_is_unknown_not_retried_and_closes_the_socket`
- `drivers/melsec_mc/tests/mc_write.rs::a_connection_lost_after_sending_is_unknown`
- `drivers/s7/tests/s7_write.rs::no_usable_answer_after_sending_is_unknown_not_retried_and_closes_the_connection`
- `crates/opentag-engine/tests/writes_modbus_e2e.rs::a_rejection_and_a_lost_answer_are_one_frame_each_and_never_retried`
- `crates/opentag-engine/tests/writes_logix_e2e.rs::a_rejection_and_a_lost_answer_are_one_frame_each_and_never_retried`
- `crates/opentag-engine/tests/writes_rtu_e2e.rs::a_rejection_a_lost_answer_and_a_silent_device_are_one_frame_each_and_never_retried`
- `crates/opentag-engine/tests/writes_melsec_e2e.rs::a_rejection_a_lost_answer_and_a_silent_plc_are_one_command_each_and_never_retried`
- `crates/opentag-engine/tests/writes_s7_e2e.rs::a_rejection_a_lost_answer_and_a_silent_plc_are_one_command_each_and_never_retried`
- `crates/opentag-core/tests/writes_pipeline.rs::outcomes_unknown_rejected_not_sent_and_never_retried`
- `crates/opentag-core/tests/writes_pipeline.rs::a_batch_stops_at_the_first_value_that_is_not_written_for_certain`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_whose_serial_line_stays_busy_was_not_sent`
- `crates/opentag-core/tests/writes_pipeline.rs::an_unknown_outcome_is_settled_by_the_read_back`
- `crates/opentag-core/tests/writes_pipeline.rs::a_read_back_mismatch_is_reported_not_hidden`
- `crates/opentag-core/tests/writes_pipeline.rs::a_read_back_from_where_a_reload_moved_the_tag_does_not_count`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_read_back_that_a_reload_overtook_does_not_give_the_value_from_before_the_write`

**Row 23**

- `crates/opentag-core/tests/writes_pipeline.rs::writes_to_one_device_go_out_one_at_a_time`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_is_not_sent_by_a_worker_that_knows_another_device_than_the_one_that_was_checked`
- `crates/opentag-core/tests/writes_pipeline.rs::a_confirmed_write_that_waits_its_turn_is_void_when_the_configuration_changes_meanwhile`
- `crates/opentag-core/tests/writes_pipeline.rs::a_confirmed_write_is_void_when_a_reload_begins_during_its_checks`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_a_reload_changed_its_device_or_its_grant_while_it_waited`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_by_a_worker_that_a_reload_replaced`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_poll_it_waited_for_says_that_its_interlock_is_false`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_value_became_too_old_while_it_waited`

**Row 24**

- `crates/opentag-api/tests/api/refusals.rs::refusals_are_logged_once_each_with_who_and_no_secret`
- `crates/opentag-api/tests/api/refusals.rs::wrong_passwords_have_one_line_a_second_and_name_only_who_has_an_account`
- `crates/opentag-core/tests/writes_pipeline.rs::single_confirmation_end_to_end_and_the_audit_trail`

**Row 25**

- `crates/opentag-api/tests/api/live.rs::who_asks_and_the_origin_are_checked_before_the_upgrade`
- `crates/opentag-api/tests/api/auth.rs::with_basic_a_page_of_another_site_changes_nothing`
- `crates/opentag-api/tests/api/auth.rs::a_browser_is_never_asked_for_basic`

**Row 26**

- `north/modbus/tests/server.rs::every_write_function_is_refused_with_exception_01_and_changes_nothing`
- `north/iec104/tests/frames.rs::every_command_is_answered_with_a_negative_confirmation_and_changes_nothing`
- `north/iec104/src/station.rs::every_command_is_refused_with_a_negative_confirmation_and_the_store_is_not_touched`
- `north/dnp3/tests/server.rs::every_function_code_but_read_confirm_and_delay_measure_is_refused_on_the_wire_and_changes_nothing`
- `north/dnp3/tests/server.rs::controls_writes_and_restarts_are_refused_and_counted_as_commands_other_refusals_are_not`
- `crates/opentag-north/tests/no_write_path.rs::no_driver_serial_or_ffi_crate_is_in_the_build_of_a_north_crate`
- `crates/opentag-north/tests/no_write_path.rs::no_north_crate_can_switch_a_write_path_on`
- `crates/opentag-north/tests/no_write_path.rs::the_sources_name_nothing_with_which_a_tag_or_a_device_could_be_written`
- `crates/opentag-north/tests/no_write_path.rs::the_only_thing_a_server_can_ask_for_is_one_value_by_name`

**Row 27**

- `crates/opentag-core/tests/writes_pipeline.rs::every_layer_alone_stops_the_write_with_zero_frames`
- `crates/opentag-core/tests/worker.rs::a_write_that_waited_for_the_wire_is_not_sent_by_a_worker_that_stopped_or_lost_its_lease`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_node_became_the_standby_while_it_waited`
- `crates/opentag-engine/src/runtime/write_tests.rs::what_waits_for_somebody_is_cancelled_when_the_node_becomes_the_standby`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_request_that_is_in_its_checks_when_the_node_becomes_the_standby_does_not_begin_to_wait`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_node_changes_its_role_while_the_disk_of_the_log_hangs`
- `crates/opentag-engine/src/runtime/write_tests.rs::a_write_is_not_sent_when_the_lease_of_the_pair_ran_out_while_it_waited`
- `crates/opentag-engine/src/redundancy/copy.rs::only_the_files_of_a_project_inside_the_directory_are_copied`
- `crates/opentag-engine/src/redundancy/copy.rs::the_standby_pulls_the_project_only_from_an_active_node_and_only_with_the_pairs_secret`

**Row 28**

- `crates/opentag-api/tests/api/users.rs::an_admin_makes_changes_and_deletes_accounts_and_the_audit_log_has_it_all`
- `crates/opentag-api/tests/api/users.rs::a_change_that_cannot_be_recorded_is_not_made`
- `crates/opentag-api/tests/api/users.rs::with_manage_users_command_line_the_api_changes_only_the_password_of_the_caller`
- `crates/opentag-api/tests/api/users.rs::the_accounts_are_for_an_admin`
- `crates/opentag-api/tests/api/auth.rs::the_entries_about_the_accounts_are_for_an_admin`
- `crates/opentag-engine/tests/accounts_e2e.rs::an_account_that_has_to_choose_its_password_asks_for_no_write_and_approves_none`
- `crates/opentag-engine/tests/accounts_e2e.rs::what_the_command_line_does_ends_sessions_and_is_audited_by_the_engine`

**Row 29**

- `crates/opentag-core/tests/writes_pipeline.rs::a_write_is_not_sent_when_an_account_goes_before_the_sending`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_that_waits_for_the_device_is_not_sent_when_its_account_goes_meanwhile`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_is_not_sent_when_an_account_goes_while_the_audit_line_is_written`
- `crates/opentag-core/tests/writes_pipeline.rs::a_write_that_waited_for_the_wire_goes_out_only_if_it_would_still_be_allowed`
- `crates/opentag-core/tests/writes_pipeline.rs::what_somebody_asked_for_is_cancelled_with_their_account_and_nothing_else`
- `crates/opentag-core/tests/writes_pipeline.rs::a_request_that_begins_to_wait_after_its_account_went_is_cancelled_too`
- `crates/opentag-core/tests/writes_pipeline.rs::an_account_that_is_gone_counts_against_nobody`
- `crates/opentag-core/tests/accounts.rs::what_the_command_line_did_and_undid_is_a_change_by_somebody_else_whoever_takes_it_over`
- `crates/opentag-engine/src/accounts.rs::a_write_needs_an_account_that_is_enabled_and_has_its_role_and_a_password_of_its_own`
- `crates/opentag-engine/src/accounts.rs::an_account_that_looks_as_it_did_is_not_the_one_that_asked`
- `crates/opentag-engine/src/accounts.rs::a_request_in_its_checks_is_not_that_of_whoever_has_the_account_by_then`
- `crates/opentag-engine/src/accounts.rs::a_request_that_is_cancelled_late_takes_none_of_the_new_account_along`
- `crates/opentag-engine/src/accounts.rs::a_write_that_waits_for_the_device_is_not_sent_for_whoever_has_the_account_by_then`
- `crates/opentag-engine/tests/accounts_e2e.rs::the_writes_that_wait_go_with_the_account_that_asked_for_them`
- `crates/opentag-engine/tests/accounts_e2e.rs::a_write_waits_on_when_its_author_changes_their_own_password`
- `crates/opentag-core/tests/accounts.rs::a_look_at_the_file_during_a_change_does_not_take_it_for_one_of_somebody_else`

**Row 30**

- `crates/opentag-api/tests/api/bodies.rs::a_body_that_was_held_back_does_nothing_once_its_account_has_changed`
- `crates/opentag-api/tests/api/bodies.rs::a_body_has_to_arrive_in_time`

**Row 31**

- `crates/opentag-api/tests/api/login.rs::after_5_wrong_passwords_a_name_waits_at_that_address_and_nowhere_else`
- `crates/opentag-api/tests/api/login.rs::many_tries_at_once_do_not_get_past_the_limit`
- `crates/opentag-api/tests/api/login.rs::after_30_wrong_passwords_in_a_minute_an_address_waits_for_everybody_it_does_not_know`
- `crates/opentag-api/tests/api/auth.rs::a_wrong_password_an_unknown_name_and_a_disabled_account_have_the_same_answer`

## 2. Fixed in the hardening pass (D-195)

1. **Idempotency race.** The key was checked, then stored later: two simultaneous requests with one key (`confirm: none`) could both pass and write twice. The key is now reserved when checked and released only if the request is not accepted (the audit line failed). Held by `crates/opentag-core/tests/writes_pipeline.rs::one_key_used_by_many_requests_at_once_writes_once`.
2. **Kill switch could fail open.** If `writes.disabled` could not be created (read-only directory), `POST /api/v1/writes/off` answered an error and writes stayed on. The switch is now set in memory first; the answer says `persistent: false` and why. Held by `crates/opentag-core/tests/writes_pipeline.rs::the_kill_switch_holds_even_when_its_file_cannot_be_created`.
3. **`writes.audit_retention_days` was ignored.** The audit log pruned rotated files at the 365-day default whatever the node said. It now uses the setting (never below 365). Held by `crates/opentag-engine/src/run.rs::the_configured_audit_retention_is_honoured_and_never_below_a_year`.
4. **A reload that turns writes on or off was invisible.** The log now has `write.node_state` lines (start-up and every change of `writes.enabled`). Held by `crates/opentag-core/tests/writes_pipeline.rs::a_changed_node_switch_is_audited_and_the_status_gives_the_audit_head`.
5. **A removed last audit line was undetectable.** `GET /api/v1/writes/status` has `audit_head` (`seq`, `hash`); keep it off the node. Held by the same test as 4.
6. **Two-person: `Olga` and `olga` were two people.** The same-principal check ignores case. Held by `crates/opentag-core/tests/writes_pipeline.rs::the_two_person_rule_ignores_case_and_the_modes_do_not_mix`.
7. **Nothing proved that the API and the code cannot make a grant.** At the time of the pass the API could not change a project at all; today it can, and row 2 names the tests that keep it away from the grants. The scan `crates/opentag-core/tests/no_grants_from_code.rs::no_production_code_creates_a_write_grant` fails the build if production code ever builds one.

## 3. Open gaps

| # | Gap | Size | Recommendation |
|---|---|---|---|
| G1 | **Two nodes on one plant.** The pair of RFC 0003 is built, and a standby refuses every write (`write.standby`), at the request, at the confirmation or approval, and directly before the frame, where a node whose lease ran out refuses too (D-753). Open: two nodes that are *not* a pair do not know of each other, and with the same project and `writes.enabled` both write; a pair whose witness is not of kind `host` can have two actives: with kind `none` while the nodes are cut off from each other, with kind `mqtt` (best effort) when two claims meet; with any witness both nodes can be active for up to `takeover_ms` when two failures come together ([which ones](../configuration/redundancy.md#both-nodes-can-poll-for-some-seconds)), and then both accept writes; and no end-to-end test sends a write to a real standby (the pipeline test uses a fake host). | **big** | Enable writes on **one** node per plant, or on a pair with a witness of kind `host`, and say so in the commissioning checklist. Add the end-to-end test. |
| G2 | **Node clock steps.** Token and pending-request lifetimes use the wall clock; stepping it back extends them by the step, forward ends them early. The replay window is 60 s, so the exposure is bounded. | small | Needs root on the node. Use a monotonic clock for lifetimes if it ever matters. |
| G3 | **Anyone with file access to the node is the engineer.** They can use `opentag-engine config`, replace `opentag.db`, delete `writes.disabled`, edit or truncate the audit file. | by design | Changes with the command are in the audit log, and the engine refuses a database that something else changed, unless the hashes in it were made anew too. The chain and `audit_head` make edits and truncation *detectable*, not impossible. Keep the head and rotated files off the node (syslog forward is RFC 0002 §11, not built). |
| G4 | **A principal is the name of an account.** Two people sharing an account are one principal; one person with two accounts, or an admin who makes them, can satisfy the two-person rule alone. | by design | Procedure: one account per person. The audit log shows accounts being made and changed, and by whom: look at `user.*` beside the writes. Set `api.manage_users: command_line` where an admin of the project must not be able to do it (row 28); it does not keep out whoever has file access to the node (G3). |
| G5 | **Limits, pending requests and maintenance windows are in memory.** A restart resets rate limits and cancels pending requests and windows. | small | Restart needs root; cancelling is the safe direction. |
| G6 | **`read_back: false` on a grant** leaves an `unknown` outcome unresolved. | small | Leave `read_back` on (default); a commissioning checklist item. |
| G7 | **A tag with a grant can be pointed elsewhere.** Whoever has Edit at a station can do it there too, or give the device another host, also one of another station; with Write as well they can then write to it (D-764). An admin who edits a tag over the API, or merges an import, can change its address, type or scale; the grant stays and holds for the new address. Its name cannot change. Every edit over the API is in the audit log with the old and the new value. | open | An engineer's decision today. If it is not wanted, refuse a change of `address`, `dtype` or `scale` of a tag that has a grant, as a rename is refused. |
| G8 | **What the writers were tested on.** Logix: a ControlLogix simulator, no Micro800. Modbus RTU: an RTU-over-TCP simulator, never a serial port. MELSEC: a simulated MC PLC. S7: a simulated PLC. PCCC and the other drivers have no writer. | scope | Phase 3, one driver per change (D-590); the drivers built so far are in `WRITE_DRIVERS`. |
| G9 | **The UI is not a security boundary.** | by design | Every control is enforced by the server. |
| G11 | **An admin decides what can be written.** With writes on, whoever has `writes.grant` can make any tag of a writable driver writable, also for their own role (D-757). | open | Every such change is in the audit log. An admin can turn the writes of the node on as well (D-761). Where the person who administers the node must not decide it, set `writes.manage_grants: file`, which is not taken back over the API. |
| G10 | **Nothing is validated on a real PLC.** Frame bytes are checked against our own simulators and the protocol specs, not against a vendor's device. | **big** | The owner's on-site commissioning, with the interlocks, `max_step`, `min`/`max` and a maintenance-only grant first. |
| G12 | **An OPC UA client writes without anybody confirming.** Whoever has the password of a SCADA user with a `write_role` and the key of a trusted certificate can write what is granted to that role, and a script in the SCADA system does it on its own. | by design | Off by default, and each tag is granted to OPC UA clients on its own. Range, step, interlocks and rate limits hold. The audit log names the user, the application and the certificate, but not the network address, which the stack does not tell. |
| G13 | **The OPC UA stack hides two things.** When the connection of a client ends and its session does not, a value that waits can still be sent, up to 10 s after the client asked. And a client can renew its own secure channel with less security than it began with: its writes are then taken without encryption. | open | Both need a change of async-opcua. The second one takes the client itself, which has the secrets of the session; nobody on the network can do it to the client. |

## 4. Flakes (a record of the pass)

At the time of the pass `writes` was not a default feature yet. `cargo test --features opentag-engine/writes` was run **10 times
at once** on one machine (96 test binaries each, including the real-engine end-to-end tests; ports and temp directories are per
process), three times:

1. On `main` before the pass: 10 of 10 passed.
2. After the fixes of section 2: **9 of 10 passed.** One run failed in `writes_logix_e2e` with "the engine did not become ready". The
   test helper picked a free port, released it, and started the engine; under ten suites at once another process can take the
   port in between (the engine then exits at start-up, D-079), or a loaded machine needs longer than 30 s. It is a test
   fragility, not a product fault. Fixed in `engine/crates/opentag-engine/tests/common/mod.rs`: an engine that exits at start-up
   is started again on a new port, readiness also requires that `/health` names this node's own unique `instance` (so a test can
   never talk to another test's engine), and the wait is 90 s.
3. After that fix: **10 of 10 passed**, no test failed in any run.

The same check today, in `engine/`:

```bash
for i in $(seq 1 10); do (cargo test --locked --no-fail-fast > run$i.log 2>&1) & done; wait
```
