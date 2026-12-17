//! KEPServerEX Data Logger log groups in the import (D-572): a log group of the export becomes an opencap log group
//! (`docs/spec/data-logger.md`), **disabled**, and everything that did not map is in the report.
//!
//! # What is read
//!
//! `project._datalogger[*].log_groups[*]` with its `datalogger.LOG_GROUP_*` properties, its `log_item_groups` (the
//! tags, as KEPServerEX item ids `Channel.Device.Tag`), its `trigger_groups` (`datalogger.TRIGGER_*`) and its
//! `column_mapping_groups` (the table columns of each item). The shape of **one** disabled group with seven items, one
//! trigger and eight column mappings comes from a real KEPServerEX 6.x export (sanitised, `tests/fixtures/kep_real_shape.json`);
//! the meaning of the code numbers (units, table selection, table format, trigger type) is **not verified** against more
//! than the values that group has, and the importer says so where it relies on one.
//!
//! # What is made
//!
//! * `select.include`: the log items that resolve to a tag of an imported device (`Channel/Device/Tag`), in order. An item
//!   that does not (an excluded device, a tag that is not there, a system tag, an Advanced Tag) is listed, never guessed.
//!   A group with no resolvable item is not made.
//! * `trigger`: from the `LOG_ON_STATIC_INTERVAL` and `LOG_ON_DATA_CHANGE` flags of the first trigger (not from the
//!   trigger-type code, which is unverified): an interval, on change, or on change with a heartbeat.
//! * `table`: the table name; `layout` narrow (KEPServerEX's table format code and column mapping are **not** carried over).
//! * `destination`: `kep-dsn-N`, one per distinct data source name. **The data source name, the user name and the
//!   password of a log group are never copied**, not to the project and not to the report: the report says which
//!   destinations the node file needs and what to put there.
//! * `enabled: false`, always. An import never starts writing to a database, and the destination does not exist yet.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value as Json};

use super::logger::{is_ident, LogGroup, LogTrigger, STATE_TABLE};
use super::models::{Channel, ExcludedDevice};
use super::streams::SelectSpec;

type Obj = Map<String, Json>;

const K_NAME: &str = "common.ALLTYPES_NAME";
const K_DESC: &str = "common.ALLTYPES_DESCRIPTION";
const P: &str = "datalogger.";

/// A destination the node file will need: the groups that use it and the timeouts the export had (seconds).
#[derive(Default)]
struct DestinationNeed {
    groups: Vec<String>,
    login_timeout: Option<i64>,
    query_timeout: Option<i64>,
}

/// What the importer needs of the project to turn log groups into opencap's.
pub struct LogImport {
    /// The groups made, in the order of the export.
    pub groups: Vec<LogGroup>,
    /// The `log_groups` section of `import_summary.json`.
    pub report: Json,
    /// Lines for the `problems` list of the import (they name the group).
    pub problems: Vec<String>,
}

/// Every object under `key` (an array) anywhere below `v`.
fn collect<'a>(v: &'a Json, key: &str, out: &mut Vec<&'a Obj>) {
    match v {
        Json::Object(o) => collect_in(o, key, out),
        Json::Array(a) => a.iter().for_each(|x| collect(x, key, out)),
        _ => {}
    }
}

fn collect_in<'a>(o: &'a Obj, key: &str, out: &mut Vec<&'a Obj>) {
    for (k, x) in o {
        if k == key {
            if let Json::Array(a) = x {
                out.extend(a.iter().filter_map(Json::as_object));
            }
        } else {
            collect(x, key, out);
        }
    }
}

fn text(o: &Obj, key: &str) -> String {
    match o.get(key) {
        Some(Json::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn int(o: &Obj, key: &str) -> Option<i64> {
    match o.get(key) {
        Some(Json::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Json::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

fn flag(o: &Obj, key: &str) -> Option<bool> {
    match o.get(key) {
        Some(Json::Bool(b)) => Some(*b),
        Some(Json::Number(n)) => n.as_f64().map(|f| f != 0.0),
        _ => None,
    }
}

/// The milliseconds of one unit of KEPServerEX's time-unit code. Code 0 is read as milliseconds because the one group of
/// the one real export has 100, 500 and 1000 with code 0 (they look like defaults: an inference); 1 to 4 follow the order of the units in the
/// KEPServerEX dialog and are **unverified**.
fn unit_ms(code: i64) -> Option<(i64, bool)> {
    match code {
        0 => Some((1, true)),
        1 => Some((1000, false)),
        2 => Some((60_000, false)),
        3 => Some((3_600_000, false)),
        4 => Some((86_400_000, false)),
        _ => None,
    }
}

fn unit_name(code: i64) -> &'static str {
    match code {
        0 => "milliseconds",
        1 => "seconds",
        2 => "minutes",
        3 => "hours",
        _ => "days",
    }
}

/// `[a-z0-9-]`, 1 to 40 characters.
fn slug_id(name: &str) -> String {
    let mut out = String::new();
    let mut dash = true;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let mut out = out.trim_matches('-').to_string();
    out.truncate(40);
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "log-group".into()
    } else {
        out
    }
}

/// A table name opencap accepts, from what the export says (or the group's name when it says nothing usable).
fn table_name(raw: &str, group: &str) -> (String, Option<String>) {
    let ok = |t: &str| {
        let parts: Vec<&str> = t.split('.').collect();
        parts.len() <= 2
            && parts.iter().all(|p| is_ident(p))
            && !parts.last().is_some_and(|l| l.eq_ignore_ascii_case(STATE_TABLE))
    };
    let raw = raw.trim();
    if !raw.is_empty() && ok(raw) {
        return (raw.to_string(), None);
    }
    let mut out: String = group.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "t_");
    }
    out.truncate(63);
    let why = if raw.is_empty() {
        "the log group names no table".to_string()
    } else {
        format!("the table name {raw:?} is not a table name opencap accepts (letters, digits and '_', or schema.table)")
    };
    (out, Some(why))
}

/// Which tags of the import a log item can name.
struct Resolver {
    tags: HashMap<(String, String), HashSet<String>>,
    excluded: HashMap<(String, String), String>,
    /// alias name -> the item id it is mapped to
    aliases: HashMap<String, String>,
}

impl Resolver {
    fn new(project: &Obj, channels: &[Channel], excluded: &[ExcludedDevice]) -> Resolver {
        let mut tags = HashMap::new();
        for c in channels {
            for d in &c.devices {
                tags.insert((c.name.clone(), d.name.clone()), d.tags.iter().map(|t| t.name.clone()).collect());
            }
        }
        let excluded = excluded.iter().map(|e| ((e.channel.clone(), e.device.clone()), e.reason.clone())).collect();
        let aliases = project
            .get("aliases")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter_map(Json::as_object)
            .filter_map(|a| {
                let name = text(a, K_NAME);
                let to = text(a, "servermain.ALIAS_MAPPED_TO");
                (!name.is_empty() && !to.is_empty()).then_some((name, to))
            })
            .collect();
        Resolver { tags, excluded, aliases }
    }

    /// `Channel/Device/Tag` for a KEPServerEX item id, or why not.
    fn resolve(&self, item: &str) -> Result<(String, Option<String>), String> {
        let item = item.trim();
        if item.is_empty() {
            return Err("the log item names no tag".into());
        }
        if let Some(target) = self.aliases.get(item) {
            let path = self.resolve_plain(target).map_err(|e| format!("alias {item:?} -> {e}"))?;
            return Ok((path, Some(format!("through the alias {item:?}"))));
        }
        self.resolve_plain(item).map(|p| (p, None))
    }

    fn resolve_plain(&self, item: &str) -> Result<String, String> {
        if item.starts_with("_System") || item.starts_with("_Statistics") || item.contains("._System") {
            return Err("a system tag (set `select.system` on the group by hand if you want those)".into());
        }
        if item.starts_with("_AdvancedTags") {
            return Err(
                "an Advanced Tag, which is not imported (recreate it as a derived tag, then add its path)".into()
            );
        }
        // the longest `Channel.Device.` that the item starts with: a name may hold a dot in a corner case
        let mut best: Option<(&(String, String), usize)> = None;
        for key in self.tags.keys().chain(self.excluded.keys()) {
            let prefix = format!("{}.{}.", key.0, key.1);
            if item.starts_with(&prefix) && best.is_none_or(|(_, l)| prefix.len() > l) {
                best = Some((key, prefix.len()));
            }
        }
        let Some((key, len)) = best else {
            return Err("no channel and device of that name in the import".into());
        };
        if let Some(reason) = self.excluded.get(key) {
            return Err(format!("the device {}/{} was not imported ({reason})", key.0, key.1));
        }
        let tag = &item[len..];
        if self.tags.get(key).is_some_and(|t| t.contains(tag)) {
            Ok(format!("{}/{}/{}", key.0, key.1, tag))
        } else {
            Err(format!("the device {}/{} has no tag {tag:?} in the import", key.0, key.1))
        }
    }
}

/// What the first mappable trigger of a group says, and what of the others and of the rest of it was left.
struct Mapped {
    trigger: LogTrigger,
    notes: Vec<String>,
    unmapped: Vec<String>,
}

fn map_trigger(group: &Obj, triggers: &[&Obj], who: &str) -> Mapped {
    let mut notes = Vec::new();
    let mut unmapped = Vec::new();
    let rate = |o: &Obj, k_n: &str, k_u: &str, notes: &mut Vec<String>, what: &str| -> Option<i64> {
        let n = int(o, k_n)?;
        let code = int(o, k_u).unwrap_or(0);
        let (ms, verified) = unit_ms(code).or_else(|| {
            notes.push(format!("{who}: {what} has the time-unit code {code}, which is not known; it is not used"));
            None
        })?;
        if !verified {
            notes.push(format!(
                "{who}: {what} is read as {n} {} (unit code {code}; only code 0 = milliseconds is verified against a real export): check it",
                unit_name(code)
            ));
        }
        n.checked_mul(ms)
    };
    let mut chosen: Option<LogTrigger> = None;
    for (i, t) in triggers.iter().enumerate() {
        let name = text(t, K_NAME);
        let name = if name.is_empty() { format!("trigger {}", i + 1) } else { name };
        let interval = flag(t, &format!("{P}TRIGGER_LOG_ON_STATIC_INTERVAL")).unwrap_or(false);
        let change = flag(t, &format!("{P}TRIGGER_LOG_ON_DATA_CHANGE")).unwrap_or(false);
        let every = rate(
            t,
            &format!("{P}TRIGGER_STATIC_INTERVAL"),
            &format!("{P}TRIGGER_STATIC_INTERVAL_UNITS"),
            &mut notes,
            &format!("the interval of {name}"),
        );
        if !text(t, &format!("{P}TRIGGER_MONITOR_ITEM_ID")).is_empty() {
            unmapped.push(format!("{name}: a monitor item (a trigger on a condition of another tag)"));
        }
        if !text(t, &format!("{P}TRIGGER_CONDITION_START_ITEM_ID")).is_empty()
            || !text(t, &format!("{P}TRIGGER_CONDITION_STOP_ITEM_ID")).is_empty()
        {
            unmapped.push(format!("{name}: start and stop conditions"));
        }
        if chosen.is_some() {
            if interval || change {
                unmapped.push(format!("{name}: a second trigger (opencap has one trigger per log group)"));
            }
            continue;
        }
        let mapped = match (interval, change, every) {
            (true, true, Some(ms)) if ms >= 1000 => {
                notes.push(format!(
                    "{who}: {name} logs on an interval and on data change: made `on_change` with a heartbeat of {ms} ms"
                ));
                Some(LogTrigger::OnChange { deadband: 0.0, heartbeat_ms: Some(ms.min(86_400_000)) })
            }
            (true, true, Some(ms)) => {
                notes.push(format!(
                    "{who}: {name} logs every {ms} ms and on data change; opencap's heartbeat is 1000 ms at the least, so it is an interval of {} ms (a change between two rows is logged at the next one)",
                    ms.max(100)
                ));
                Some(LogTrigger::Interval { every_ms: ms.clamp(100, 86_400_000) })
            }
            (true, false, Some(ms)) => {
                if !(100..=86_400_000).contains(&ms) {
                    notes.push(format!(
                        "{who}: {name} has an interval of {ms} ms; opencap takes 100 ms to a day, so it was limited"
                    ));
                }
                Some(LogTrigger::Interval { every_ms: ms.clamp(100, 86_400_000) })
            }
            (_, true, _) if !interval => Some(LogTrigger::OnChange { deadband: 0.0, heartbeat_ms: None }),
            _ => None,
        };
        match mapped {
            Some(m) => chosen = Some(m),
            None => unmapped.push(format!(
                "{name}: no interval and no data-change logging (a condition or time-of-day trigger, which opencap does not have)"
            )),
        }
    }
    let trigger = chosen.unwrap_or_else(|| {
        // no trigger could be mapped: the group still needs one; the update rate is the nearest thing the export says
        let ms = rate(group, &format!("{P}LOG_GROUP_UPDATE_RATE_MSEC"), &format!("{P}LOG_GROUP_UPDATE_RATE_UNITS"), &mut notes, "the update rate")
            .filter(|ms| (100..=86_400_000).contains(ms))
            .unwrap_or(1000);
        notes.push(format!(
            "{who}: no trigger of the export could be mapped; an interval of {ms} ms is a placeholder (the group is disabled): set the trigger you want"
        ));
        LogTrigger::Interval { every_ms: ms }
    });
    Mapped { trigger, notes, unmapped }
}

/// The log groups of `project` (`None` when it has no Data Logger or no log group), made against the devices that the
/// import kept (`channels`) and dropped (`excluded`).
pub fn convert(project: &Obj, channels: &[Channel], excluded: &[ExcludedDevice]) -> Option<LogImport> {
    let mut groups_raw: Vec<&Obj> = Vec::new();
    for dl in project.get("_datalogger").and_then(Json::as_array).into_iter().flatten() {
        collect(dl, "log_groups", &mut groups_raw);
    }
    if groups_raw.is_empty() {
        return None;
    }
    let resolver = Resolver::new(project, channels, excluded);
    let mut ids: HashSet<String> = HashSet::new();
    let mut dsn_numbers: HashMap<String, usize> = HashMap::new();
    let mut destinations: BTreeMap<String, DestinationNeed> = BTreeMap::new();
    let mut groups: Vec<LogGroup> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut reports: Vec<Json> = Vec::new();
    let mut skipped: Vec<Json> = Vec::new();
    let (mut items_total, mut items_mapped) = (0usize, 0usize);

    for raw in groups_raw {
        let name = text(raw, K_NAME);
        let who = format!("log group {name:?}");
        let mut notes: Vec<String> = Vec::new();
        let mut unmapped: Vec<String> = Vec::new();

        // the tags
        let mut items: Vec<&Obj> = Vec::new();
        collect_in(raw, "log_items", &mut items);
        let mut include: Vec<String> = Vec::new();
        let mut unresolved: Vec<Json> = Vec::new();
        let mut value_column: BTreeMap<String, String> = BTreeMap::new();
        let mut deadbands = 0usize;
        let mut via_alias = 0usize;
        // the column mapping of each item (the value column), by item id, for the hint in the report
        let mut mappings: Vec<&Obj> = Vec::new();
        collect_in(raw, "column_mappings", &mut mappings);
        let column_of: HashMap<String, String> = mappings
            .iter()
            .map(|m| {
                (
                    text(m, &format!("{P}TABLE_ALIAS_LOG_ITEM_ID")),
                    text(m, &format!("{P}TABLE_ALIAS_DATABASE_FIELD_NAME_VALUE")),
                )
            })
            .filter(|(_, c)| !c.is_empty())
            .collect();
        for it in &items {
            items_total += 1;
            let id = text(it, &format!("{P}LOG_ITEM_ID"));
            if int(it, &format!("{P}LOG_ITEM_DEADBAND_TYPE")).unwrap_or(0) != 0 {
                deadbands += 1;
            }
            match resolver.resolve(&id) {
                Ok((path, alias)) => {
                    items_mapped += 1;
                    if alias.is_some() {
                        via_alias += 1;
                    }
                    if !include.contains(&path) {
                        if let Some(col) = column_of.get(&id) {
                            value_column.insert(path.clone(), col.clone());
                        }
                        include.push(path);
                    }
                }
                Err(why) => unresolved.push(json!({"item": id, "reason": why})),
            }
        }
        if deadbands > 0 {
            unmapped.push(format!(
                "a deadband on {deadbands} log item(s): opencap has one deadband for a whole on_change group; set `trigger.deadband` by hand"
            ));
        }
        if via_alias > 0 {
            notes.push(format!("{who}: {via_alias} item(s) named an alias; the tag the alias points to is logged"));
        }

        // the id and the group's own settings
        let mut id = slug_id(&name);
        if ids.contains(&id) {
            let base = id.clone();
            let mut n = 2;
            while ids.contains(&format!("{}-{n}", &base[..base.len().min(36)])) {
                n += 1;
            }
            id = format!("{}-{n}", &base[..base.len().min(36)]);
            notes.push(format!("{who}: another log group has the same id; this one is {id:?}"));
        }
        if include.is_empty() {
            let why = if items.is_empty() {
                "it has no log items".to_string()
            } else {
                "no log item names a tag that the import kept".to_string()
            };
            problems.push(format!("{who} was not imported: {why}"));
            skipped.push(json!({"name": name, "reason": why, "items": items.len(), "unresolved": unresolved}));
            continue;
        }
        ids.insert(id.clone());

        let triggers: Vec<&Obj> = {
            let mut v = Vec::new();
            collect_in(raw, "triggers", &mut v);
            v
        };
        let mapped = map_trigger(raw, &triggers, &who);
        notes.extend(mapped.notes);
        unmapped.extend(mapped.unmapped);

        let (table, table_note) = table_name(&text(raw, &format!("{P}LOG_GROUP_TABLE_NAME")), &name);
        if let Some(why) = table_note {
            notes.push(format!("{who}: {why}; the table is {table:?}"));
        }
        // the destination: one per data source name, never the name itself
        let dsn = text(raw, &format!("{P}LOG_GROUP_DSN"));
        let next = dsn_numbers.len() + 1;
        let number = *dsn_numbers.entry(dsn.clone()).or_insert(next);
        let destination = if dsn.is_empty() { "kep-no-dsn".to_string() } else { format!("kep-dsn-{number}") };
        let entry = destinations.entry(destination.clone()).or_default();
        entry.groups.push(id.clone());
        entry.login_timeout = entry.login_timeout.or(int(raw, &format!("{P}LOG_GROUP_DSN_LOGIN_TIMEOUT")));
        entry.query_timeout = entry.query_timeout.or(int(raw, &format!("{P}LOG_GROUP_DSN_QUERY_TIMEOUT")));

        // what the export has that opencap does not carry
        if let Some(fmt) = int(raw, &format!("{P}LOG_GROUP_TABLE_FORMAT")) {
            unmapped.push(if mappings.is_empty() {
                format!(
                    "the table format (code {fmt}): opencap writes its own layout (narrow: time, tag, value, text, quality)"
                )
            } else {
                format!(
                    "the table format (code {fmt}) and the column mapping of {} item(s): opencap writes its own layout (narrow: time, tag, value, text, quality); to log into an existing wide table set `layout: wide` and `columns` by hand (the value column of each tag is in `column_map`)",
                    mappings.len()
                )
            });
        }
        if !text(raw, &format!("{P}LOG_GROUP_BATCH_ID_ITEM")).is_empty() {
            unmapped.push("a batch id item".into());
        }
        if flag(raw, &format!("{P}LOG_GROUP_MAP_NUMERIC_ID_TO_VARCHAR")).unwrap_or(false) {
            unmapped.push(
                "mapping numeric ids to text: opencap has no numeric ids, the tag path is in the `tag` column".into(),
            );
        }
        if flag(raw, &format!("{P}LOG_GROUP_USE_LOCAL_TIME_FOR_TIMESTAMP_INSERTS")).unwrap_or(false) {
            unmapped.push("timestamps in local time: opencap's `time` column is UTC".into());
        }
        let mut keys_left: Vec<String> = raw
            .keys()
            .filter(|k| k.starts_with(P) && !consumed(k))
            .map(|k| k.trim_start_matches(P).to_string())
            .collect();
        keys_left.sort();

        let group = LogGroup {
            id: id.clone(),
            name: (!name.is_empty()).then(|| name.clone()),
            description: text(raw, K_DESC).chars().take(500).collect(),
            enabled: false,
            select: SelectSpec { include: include.clone(), ..Default::default() },
            trigger: mapped.trigger.clone(),
            destination: destination.clone(),
            table: table.clone(),
            layout: Default::default(),
            time_column: None,
            columns: BTreeMap::new(),
            create_table: true,
            retain_days: None,
            run: None,
        };
        let enabled_in_export = flag(raw, &format!("{P}LOG_GROUP_ENABLED")).unwrap_or(false);
        reports.push(json!({
            "id": id, "name": name, "enabled_in_export": enabled_in_export, "enabled": false,
            "destination": destination, "table": table,
            "trigger": serde_json::to_value(&mapped.trigger).unwrap_or(Json::Null),
            "items": items.len(), "mapped": include.len(), "unresolved": unresolved,
            "column_map": value_column,
            "notes": notes, "not_carried_over": unmapped,
            "other_properties_not_read": keys_left,
        }));
        for n in &notes {
            problems.push(n.clone());
        }
        groups.push(group);
    }

    let dest_report: Vec<Json> = destinations
        .iter()
        .map(|(name, need)| {
            let env = name.to_ascii_uppercase().replace('-', "_");
            let mut yaml = format!(
                "logger:\n  destinations:\n    {name}:\n      type: odbc\n      dsn: <the data source name KEPServerEX used>\n      user_env: OPENCAP_{env}_USER\n      password_env: OPENCAP_{env}_PASSWORD\n"
            );
            for (key, v) in [("login_timeout_s", need.login_timeout), ("query_timeout_s", need.query_timeout)] {
                if let Some(v) = v.filter(|v| (1..=3600).contains(v)) {
                    yaml.push_str(&format!("      {key}: {v}\n"));
                }
            }
            json!({"name": name, "type": "odbc", "log_groups": need.groups, "node_yaml": yaml,
                   "note": "the data source name, user name and password of the log group are not copied; put the data source name in `dsn`, and the login in the environment variables named here"})
        })
        .collect();
    let report = json!({
        "found": reports.len() + skipped.len(),
        "imported": reports.len(),
        "imported_disabled": true,
        "skipped": skipped,
        "items": {"total": items_total, "mapped": items_mapped, "unresolved": items_total - items_mapped},
        "destinations_needed": dest_report,
        "groups": reports,
        "shape": "log-group keys read from one real KEPServerEX 6.x export (one disabled group); the meaning of the code numbers is unverified (docs/import/index.md)",
    });
    Some(LogImport { groups, report, problems })
}

/// The `datalogger.LOG_GROUP_*` keys that are read above (the rest are listed as not read).
fn consumed(key: &str) -> bool {
    let name = key.trim_start_matches(P);
    matches!(
        name,
        "LOG_GROUP_ENABLED"
            | "LOG_GROUP_UPDATE_RATE_MSEC"
            | "LOG_GROUP_UPDATE_RATE_UNITS"
            | "LOG_GROUP_DSN"
            | "LOG_GROUP_DSN_USERNAME"
            | "LOG_GROUP_DSN_PASSWORD"
            | "LOG_GROUP_DSN_LOGIN_TIMEOUT"
            | "LOG_GROUP_DSN_QUERY_TIMEOUT"
            | "LOG_GROUP_TABLE_NAME"
            | "LOG_GROUP_TABLE_FORMAT"
            | "LOG_GROUP_BATCH_ID_ITEM"
            | "LOG_GROUP_MAP_NUMERIC_ID_TO_VARCHAR"
            | "LOG_GROUP_USE_LOCAL_TIME_FOR_TIMESTAMP_INSERTS"
    )
}

// --- importing again into a project -------------------------------------------------------------------------------

/// What a re-import does with the log groups of a project (D-572). An import **adds** log groups and never takes one
/// away: a group the project does not have is added (disabled) unless you removed it after the last import; a group that
/// both have is updated only when you never changed it; both changed is a conflict and yours stays.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogMerge {
    pub merged: Vec<LogGroup>,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    /// Groups that exist on both sides and differ, where yours stayed.
    pub kept_yours: Vec<String>,
    pub conflicts: Vec<super::import_merge::Conflict>,
    pub notes: Vec<String>,
}

fn group_json(g: &LogGroup) -> Json {
    serde_json::to_value(g).unwrap_or(Json::Null)
}

/// Three-way merge of the log groups by id: `base` the last import (`None`: no record of one), `ours` the project,
/// `theirs` this import.
pub fn merge_log_groups(
    base: Option<&[LogGroup]>,
    ours: &[LogGroup],
    theirs: &[LogGroup],
    prefer: super::import_merge::Prefer,
) -> LogMerge {
    use super::import_merge::{Conflict, Prefer};
    let mut out = LogMerge { merged: ours.to_vec(), ..Default::default() };
    let find = |list: &[LogGroup], id: &str| list.iter().position(|g| g.id == id);
    for t in theirs {
        let base_g = base.and_then(|b| find(b, &t.id).map(|i| &b[i]));
        match find(ours, &t.id) {
            None => {
                if base_g.is_some() {
                    out.notes.push(format!(
                        "log group {:?} was removed by you after the last import: not added again",
                        t.id
                    ));
                } else {
                    out.added.push(t.id.clone());
                    out.merged.push(t.clone());
                }
            }
            Some(i) => {
                let o = &ours[i];
                if o == t {
                    continue;
                }
                match base_g {
                    Some(b) if b == t => {} // the export did not change it: yours stays
                    Some(b) if b == o => {
                        out.updated.push(t.id.clone());
                        out.merged[i] = t.clone();
                    }
                    Some(b) => {
                        let take_theirs = prefer == Prefer::Import;
                        out.conflicts.push(Conflict {
                            kind: "field",
                            path: format!("log_groups/{}", t.id),
                            base: group_json(b),
                            ours: group_json(o),
                            theirs: group_json(t),
                            kept: if take_theirs { "import" } else { "yours" },
                            note: Some("a log group both you and the export changed".into()),
                        });
                        if take_theirs {
                            out.updated.push(t.id.clone());
                            out.merged[i] = t.clone();
                        } else {
                            out.kept_yours.push(t.id.clone());
                        }
                    }
                    None => {
                        out.kept_yours.push(t.id.clone());
                        out.notes.push(format!(
                            "log group {:?} is in the project and differs from the export (no earlier import to compare with): kept as it is",
                            t.id
                        ));
                    }
                }
            }
        }
    }
    if let Some(b) = base {
        for g in b {
            if find(theirs, &g.id).is_none() && find(ours, &g.id).is_some() {
                out.notes.push(format!(
                    "log group {:?} is no longer in the export; an import never removes a log group, it stays",
                    g.id
                ));
            }
        }
    }
    // the groups of one project must agree on a table they share; a result that does not is not made
    if let Err(e) = super::logger::validate_log_groups(&out.merged) {
        out.notes.push(format!("the log groups of the export were not merged: {e}"));
        out = LogMerge { merged: ours.to_vec(), notes: out.notes, ..Default::default() };
    }
    out
}
