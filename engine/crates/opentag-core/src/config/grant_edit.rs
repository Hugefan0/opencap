//! The write grants of a project, changed by an admin through the API (D-757): the `write` block of one tag, and the `writes` block of
//! one device. Every other change refuses to touch them ([`change`](super::change)), so a grant never comes along with an edit of
//! something else. A request names one tag: there is no form for several (RFC 0002 section 14.2).
//!
//! Giving one, or changing one, takes a node that has writes on (`writes.enabled`, which takes `writes.switch`) and leaves its
//! grants to the API (`writes.manage_grants`). Taking one away is always possible.

use serde_json::{json, Value as Json};

use super::audit::{Actor, AuditLog};
use super::change::{through_the_model, About, Applied, Asked};
use super::grants::{ManageGrants, WritesCfg};
use super::project_doc::{device_mut, list_mut};
use super::writes::{ConfigWriter, Outcome, WriteFailure};

impl ConfigWriter {
    /// `PUT /devices/{id}/write-grants/{tag}`: `grant` is the whole `write` block of the tag. `None`: the tag is read-only again.
    pub fn set_tag_grant(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        tag: &str,
        grant: Option<&Json>,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let target = format!("{id}#{tag}");
        let action = if grant.is_some() { "write_grant.set" } else { "write_grant.remove" };
        self.set_block(&Asked { audit, actor, action, target: &target, if_match }, id, "write", grant, |doc| {
            let tags = list_mut(device_mut(doc, id)?, "tags");
            tags.iter_mut()
                .find(|t| t["name"].as_str() == Some(tag))
                .ok_or_else(|| WriteFailure::new(404, format!("device {id:?} has no tag {tag:?}")))
        })
    }

    /// `PUT /devices/{id}/writes`: the switch of the device and its pinned identity. `None`: off. The grants of its tags stay, and do
    /// nothing while it is off.
    pub fn set_device_writes(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        id: &str,
        writes: Option<&Json>,
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let action = if writes.is_some() { "device_writes.set" } else { "device_writes.remove" };
        self.set_block(&Asked { audit, actor, action, target: id, if_match }, id, "writes", writes, |doc| {
            device_mut(doc, id)
        })
    }

    /// Put `block` at `key` of the thing `find` finds, or take away what is there.
    fn set_block(
        &self,
        asked: &Asked<'_>,
        id: &str,
        key: &str,
        block: Option<&Json>,
        find: impl Fn(&mut Json) -> Result<&mut Json, WriteFailure>,
    ) -> Result<Outcome, WriteFailure> {
        if block.is_some_and(|b| !b.is_object()) {
            return Err(WriteFailure::invalid(format!("{key} must be a JSON object"), &["body"]));
        }
        self.change(
            asked,
            About::Device(id),
            String::new(),
            |doc| {
                let thing = find(doc)?;
                let fields = thing.as_object_mut().ok_or_else(|| WriteFailure::new(500, "not an object"))?;
                let before = match block {
                    Some(block) => fields.insert(key.into(), block.clone()),
                    None => fields.remove(key),
                };
                through_the_model(doc)?;
                Ok(Applied::changed(before.unwrap_or(Json::Null), json!(block)))
            },
            |doc| {
                let loaded = self.load_with(doc, "channels", "")?;
                if block.is_some() {
                    may_be_given(&loaded.poller.writes)?;
                }
                Ok(loaded)
            },
        )
    }
}

/// 409 while this node does not take grants from the API.
fn may_be_given(node: &WritesCfg) -> Result<(), WriteFailure> {
    let refuse = |why: &str| Err(WriteFailure::new(409, why));
    if !node.enabled {
        return refuse("writes are off on this node: set writes.enabled in node.yaml first");
    }
    match node.manage_grants {
        ManageGrants::Api => Ok(()),
        ManageGrants::File => refuse(
            "this node keeps its write grants out of the API (writes.manage_grants: file); set them on its computer with opentag-engine config import",
        ),
    }
}
