# Channels that share a medium

Channels work side by side. When several of them go over one Ethernet radio or one slow line, their requests get in each
other's way there. Give these channels the same `serialization_group` (KEPServerEX: virtual network): then only one request is
under way over all of them, and they take turns.

```json
{"name": "Pump 1", "serialization_group": "Radio 1", "devices": []},
{"name": "Pump 2", "serialization_group": "Radio 1", "transactions_per_turn": 5, "devices": []}
```

| Setting | Range, default | What it does |
|---|---|---|
| channel `serialization_group` | 1 to 64 characters, not set | channels with exactly the same name are one group |
| channel `transactions_per_turn` | 1 to 99, 1 | requests the channel may send before the next one has its turn |
| node `serialization_mode` | `load_balanced` (default) or `priority` | who has the next turn |

**A turn.** The channels have their turn one after the other. A channel that has nothing more to send gives the rest of its turn
away, and so does one that waits out [a delay](timing.md): the others can use that time. A connect and a [PLC write](writes.md)
are requests like a read. A write waits for the turn and is checked once more after it, directly before it is sent.

**`load_balanced`** goes strictly round. With **`priority`** a channel has the next turn when somebody waits for it: for a
**Read once**, or for a PLC write. The turn that is going on is finished first, and between two turns of such a channel another
channel can have one, so nobody is shut out. The setting is in `node.yaml`; a reload is enough.

**Use demotion.** A device that does not answer keeps the medium for `timeout_ms` with each attempt, and all channels of the
group wait. That ends when the device is demoted, so leave `demote_after` on, and keep `timeout_ms` and `retries` low. Browsing a
device also keeps the medium until the list is there.

**The cycle.** `opentag-engine check` adds up the cycles of the channels in a group, and says when that is more than the medium
can carry.

**Where to see it.** `GET /channels` has `serialization` for each such channel: its group, whether it has the turn, its turns and
the seconds they took. The same is in the [system tags](../spec/system-tags.md) `<Channel>._CommunicationSerialization.*` and the
metrics `serialization_turns_total{channel}` and `serialization_owned_seconds_total{channel}`.

**What it does not cover.** The group is one of this node: a command line tool (`read`, `field-check`), **Test connection** and
the search for devices do not wait for a turn, and neither does what a device sends on its own (a subscription, a trap). Closing a
connection waits for a turn no longer than one request may take.
