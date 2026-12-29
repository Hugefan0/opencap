//! The engines the person saved: a name, an address and a user name each (`profiles.json`), and the password of that user in the
//! keychain, if the person wants it to be there.
//!
//! **A password belongs to the address it was saved for** (`password_origin`). It is not sent to another one: not after the
//! address was edited here or in the file, and not when the keychain could not delete it.
//!
//! Up to version 1.1 there was an API token in the place of the password, and no user name. Such an entry signs in as [`ADMIN`]
//! with its token, because that is the account an engine makes of it when it is updated (RFC 0005 section 7).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use opentag_shared::sync::lock;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::secrets::Secrets;
use crate::sessions::Entry;
use crate::store::Store;
use crate::BUNDLED;

/// Where an engine on this computer listens unless it was told otherwise.
const LOCAL: &str = "http://127.0.0.1:8080";
/// The account that an engine makes of the API token it had.
const ADMIN: &str = "admin";

/// An entry of `profiles.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    /// `http(s)://host[:port]`
    pub base_url: String,
    /// Who signs in there; none when the person says so in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    /// The address its password was saved for; none has no password.
    #[serde(default, alias = "token_origin", skip_serializing_if = "Option::is_none")]
    password_origin: Option<String>,
}

impl Node {
    /// Who signs in there. It is empty when the person says so in the window.
    pub fn user(&self) -> &str {
        // a password without a user is a token from before the accounts
        self.user.as_deref().unwrap_or(if self.password_origin.is_some() { ADMIN } else { "" })
    }

    pub fn has_password(&self) -> bool {
        self.password_origin.as_ref() == Some(&self.base_url)
    }

    /// `http://` to another computer: whoever is on the way can read the password, the one that is typed in the window too.
    pub fn cleartext(&self) -> bool {
        Url::parse(&self.base_url).is_ok_and(|url| url.scheme() == "http" && !is_here(&url))
    }
}

fn is_here(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// What the person fills in.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeInput {
    /// The entry to change; none adds one.
    pub id: Option<String>,
    pub name: String,
    pub base_url: String,
    /// Empty: the person signs in in the window.
    pub user: String,
    /// A new password; empty keeps the one there is.
    pub password: String,
    /// Remove the password there is.
    pub clear_password: bool,
}

pub struct Nodes {
    list: Store<Vec<Node>>,
    secrets: Box<dyn Secrets>,
    /// The passwords the keychain gave, so that it is asked once. Locked while it is asked: it may show the person a question,
    /// and one at a time is enough. The list never waits for this.
    passwords: Mutex<HashMap<String, String>>,
}

impl Nodes {
    /// The saved engines, and what the person should know about their file. With `lonely` a new installation begins with an
    /// engine on this computer in the list, so that it is not empty.
    pub fn open(file: PathBuf, secrets: Box<dyn Secrets>, lonely: bool) -> (Self, Option<String>) {
        let local = Node {
            id: "local".into(),
            name: "This computer".into(),
            base_url: LOCAL.into(),
            user: None,
            password_origin: None,
        };
        let first = if lonely { vec![local] } else { Vec::new() };
        let (list, notice) = Store::open(file, first, Vec::new());
        (Self { list, secrets, passwords: Mutex::default() }, notice)
    }

    pub fn all(&self) -> Vec<Node> {
        let mut list = self.list.get();
        list.retain(|n| n.id != BUNDLED);
        list
    }

    pub fn get(&self, id: &str) -> Result<Node, String> {
        self.all().into_iter().find(|n| n.id == id).ok_or_else(gone)
    }

    /// Release 1.0.1 kept the bundled engine in the list and its token in the keychain. Neither is used any more.
    pub fn forget_bundled(&self) {
        let mut list = self.list.edit();
        if list.iter().any(|n| n.id == BUNDLED) {
            list.retain(|n| n.id != BUNDLED);
            let _ = list.save().and_then(|()| self.forget(BUNDLED)); // tried again at the next start
        }
    }

    /// What it takes to sign in at the engine of `node`. It may wait for the keychain.
    pub fn entry(&self, node: &Node) -> Entry {
        let password = self.password(node);
        Entry { id: node.id.clone(), address: node.base_url.clone(), user: node.user().to_owned(), password }
    }

    /// The password to send to the address of `node`.
    fn password(&self, node: &Node) -> Result<Option<String>, String> {
        if !node.has_password() {
            return Ok(None);
        }
        let mut passwords = lock(&self.passwords);
        if let Some(password) = passwords.get(&node.id) {
            return Ok(Some(password.clone()));
        }
        let password =
            self.secrets.get(&node.id).map_err(|e| format!("the keychain did not give the password ({e})"))?;
        if let Some(password) = &password {
            passwords.insert(node.id.clone(), password.clone());
        }
        Ok(password)
    }

    fn remember(&self, id: &str, password: &str) -> Result<(), String> {
        let mut passwords = lock(&self.passwords);
        self.secrets.set(id, password).map_err(|e| {
            format!("The keychain could not keep the password ({e}). Without a password here, the web UI asks for it.")
        })?;
        passwords.insert(id.to_owned(), password.to_owned());
        Ok(())
    }

    fn forget(&self, id: &str) -> Result<(), String> {
        let mut passwords = lock(&self.passwords);
        passwords.remove(id);
        self.secrets.delete(id).map_err(|e| format!("The keychain could not delete the password ({e})."))
    }

    /// Add or change an engine. The answer is something the person should know. It may wait for the keychain.
    pub fn save(&self, input: &NodeInput) -> Result<Option<String>, String> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err("Give the engine a name.".into());
        }
        let base_url = address(&input.base_url)?;
        let mut list = self.list.edit();
        let at = match &input.id {
            Some(id) => list.iter().position(|n| n.id == *id).ok_or_else(gone)?,
            None => list.len(),
        };
        if list.iter().enumerate().any(|(i, n)| i != at && n.name.to_lowercase() == name.to_lowercase()) {
            return Err(format!("There is an engine named {name:?} already."));
        }
        let is_new = at == list.len();
        if is_new {
            let id = new_id(&list);
            let (name, base_url) = (String::new(), String::new());
            list.push(Node { id, name, base_url, user: None, password_origin: None });
        }
        let id = list[at].id.clone();
        list[at].name = name.to_owned();
        let moved = std::mem::replace(&mut list[at].base_url, base_url.clone()) != base_url;
        let had_password = list[at].password_origin.is_some();

        // as it was typed: a blank at its end is a part of it
        let password = &input.password;
        let drop_password = had_password && (moved || input.clear_password);
        let user = input.user.trim();
        if user.is_empty() && (!password.is_empty() || had_password && !drop_password) {
            return Err("Give the user name that the password belongs to.".into());
        }
        list[at].user = Some(user.to_owned()).filter(|user| !user.is_empty());
        if drop_password {
            // written before the keychain is touched: at no time does the file bind a new password to the old address
            list[at].password_origin = None;
            list.save()?;
        }
        if !password.is_empty() {
            self.remember(&id, password)?;
            list[at].password_origin = Some(base_url);
        }
        if let Err(e) = list.save() {
            if is_new {
                let _ = self.forget(&id);
            }
            return Err(e);
        }
        if !drop_password || !password.is_empty() {
            return Ok(None);
        }
        let deleted = self.forget(&id).err();
        if input.clear_password {
            return Ok(deleted);
        }
        Ok(Some("The password was removed because the address changed. Enter the one for the new engine.".into()))
    }

    /// The answer is something the person should know.
    pub fn delete(&self, id: &str) -> Result<Option<String>, String> {
        let mut list = self.list.edit();
        let at = list.iter().position(|n| n.id == id).ok_or_else(gone)?;
        let node = list.remove(at);
        list.save()?;
        let left = node.password_origin.and_then(|_| self.forget(id).err());
        Ok(left.map(|e| format!("{} is deleted. {e}", node.name)))
    }
}

fn gone() -> String {
    "This engine is not in the list any more.".into()
}

fn new_id(list: &[Node]) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    (now..).map(|n| format!("p{n:x}")).find(|id| list.iter().all(|n| n.id != *id)).expect("some number is free")
}

/// Whether Tauri may take the page for one of the app's own, which may ask for its commands: on Windows it gives its
/// protocols names such as `ipc.localhost` and does not look at the port (D-786).
pub fn is_inside_app(url: &Url) -> bool {
    matches!(url.host(), Some(Host::Domain(name)) if name.trim_end_matches('.').ends_with(".localhost"))
}

/// The address of an engine out of what was typed or copied, such as `http://192.0.2.10:8080/ui/#/tree` or `192.0.2.10:8080`.
fn address(typed: &str) -> Result<String, String> {
    let typed = typed.trim();
    // a parser takes the name in `localhost:8080` for a scheme
    let whole = if typed.contains("://") { typed.to_owned() } else { format!("http://{typed}") };
    let url = Url::parse(&whole).map_err(|e| format!("This is not an address ({e}). One looks like {LOCAL}."))?;
    if !["http", "https"].contains(&url.scheme()) {
        return Err(format!("The address begins with http:// or https://, not with {}:", url.scheme()));
    }
    if is_inside_app(&url) {
        return Err("An address that ends in .localhost is one of the app itself. Use localhost or 127.0.0.1.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("The user name and the password go into their own fields, not into the address.".into());
    }
    if !["", "/ui"].contains(&url.path().trim_end_matches('/')) {
        return Err(format!("Give the address of the engine without the path {}.", url.path()));
    }
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_that_the_app_has_for_itself_is_refused() {
        for typed in ["http://ipc.localhost:8080", "https://Tauri.LOCALHOST", "tauri.localhost.:8080/ui/"] {
            assert!(address(typed).is_err_and(|e| e.contains(".localhost")), "{typed}");
        }
        for typed in ["localhost:8080", "http://127.0.0.1:8080", "https://localhost.example.com"] {
            assert!(address(typed).is_ok(), "{typed}");
        }
    }

    use crate::secrets::Memory;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::json;

    /// A keychain that can be locked, and that counts how often it is asked.
    #[derive(Default, Clone)]
    struct Chain(Arc<(Memory, Mutex<(bool, u32)>)>);

    impl Chain {
        fn locked(&self, locked: bool) {
            lock(&self.0 .1).0 = locked;
        }
        fn asked(&self) -> u32 {
            lock(&self.0 .1).1
        }
        fn open(&self) -> Result<&Memory, String> {
            let mut state = lock(&self.0 .1);
            state.1 += 1;
            if state.0 {
                return Err("it is locked".into());
            }
            Ok(&self.0 .0)
        }
    }

    impl Secrets for Chain {
        fn get(&self, id: &str) -> Result<Option<String>, String> {
            self.open()?.get(id)
        }
        fn set(&self, id: &str, secret: &str) -> Result<(), String> {
            self.open()?.set(id, secret)
        }
        fn delete(&self, id: &str) -> Result<(), String> {
            self.open()?.delete(id)
        }
    }

    fn open(dir: &Path, chain: &Chain) -> Nodes {
        let (nodes, notice) = Nodes::open(dir.join("profiles.json"), Box::new(chain.clone()), false);
        assert_eq!(notice, None);
        nodes
    }

    /// What somebody fills in who signs in as `anna`.
    fn input(id: Option<&str>, name: &str, base_url: &str, password: &str) -> NodeInput {
        let (name, base_url, user, password) = (name.into(), base_url.into(), "anna".into(), password.into());
        NodeInput { id: id.map(str::to_owned), name, base_url, user, password, clear_password: false }
    }

    const A: &str = "http://192.0.2.1:8080";
    const B: &str = "http://192.0.2.2:8080";

    fn password(nodes: &Nodes, id: &str) -> Option<String> {
        nodes.entry(&nodes.get(id).unwrap()).password.unwrap()
    }

    #[test]
    fn an_address_is_taken_out_of_what_was_copied() {
        for (typed, expected) in [
            (" http://127.0.0.1:8080/ ", "http://127.0.0.1:8080"),
            ("http://127.0.0.1:8080/ui/#/dashboard", "http://127.0.0.1:8080"),
            ("https://OpenTag.example:443", "https://opentag.example"),
            ("http://[::1]:8080", "http://[::1]:8080"),
            ("192.0.2.10:8080", "http://192.0.2.10:8080"),
            ("localhost:8080/ui/", "http://localhost:8080"),
            ("opentag.example", "http://opentag.example"),
        ] {
            assert_eq!(address(typed).unwrap(), expected);
        }
        for refused in [
            "ftp://x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://u:p@host",
            "u:p@host",
            "http://h/other",
            "a b",
            "",
        ] {
            assert!(address(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_password_that_travels_open_is_told() {
        let node =
            |url: &str| serde_json::from_value::<Node>(json!({"id": "a", "name": "A", "base_url": url})).unwrap();
        for open in ["http://192.0.2.10:8080", "http://opentag.example"] {
            assert!(node(open).cleartext(), "{open}");
        }
        for fine in ["https://192.0.2.10", "http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:8080"] {
            assert!(!node(fine).cleartext(), "{fine}");
        }
    }

    #[test]
    fn a_password_is_in_the_keychain_and_not_in_the_file() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        assert_eq!(nodes.save(&input(None, " Plant A ", A, " my s3cret ")), Ok(None));
        let file = fs::read_to_string(dir.path().join("profiles.json")).unwrap();
        assert!(file.contains("Plant A") && file.contains("anna") && !file.contains("s3cret"), "{file}");

        let nodes = open(dir.path(), &chain); // the app is started again
        let node = nodes.all().remove(0);
        assert_eq!((node.name.as_str(), node.user(), node.has_password()), ("Plant A", "anna", true));
        let before = chain.asked();
        for _ in 0..3 {
            assert_eq!(password(&nodes, &node.id).as_deref(), Some(" my s3cret "), "as it was typed");
        }
        assert_eq!(chain.asked(), before + 1, "it is asked once");
        assert_eq!(nodes.delete(&node.id), Ok(None));
        assert_eq!(chain.get(&node.id), Ok(None));
        assert!(nodes.get(&node.id).is_err() && nodes.delete(&node.id).is_err());
    }

    #[test]
    fn a_password_never_follows_the_engine_to_another_address() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        nodes.save(&input(None, "A", A, "password of A")).unwrap();
        let id = nodes.all()[0].id.clone();
        let save = |name: &str, url: &str, password: &str| nodes.save(&input(Some(&id), name, url, password)).unwrap();
        // another name, or the same address in another spelling, changes nothing
        assert_eq!(save("A renamed", "http://192.0.2.1:8080/ui/", ""), None);
        assert_eq!(password(&nodes, &id).as_deref(), Some("password of A"));
        // another address does, and the person is told
        assert!(save("A", B, "").unwrap().contains("address changed"));
        assert_eq!((password(&nodes, &id), chain.get(&id)), (None, Ok(None)));
        // a password that comes with the new address is the one that is sent there
        assert_eq!(save("A", A, "another"), None);
        assert_eq!(password(&nodes, &id).as_deref(), Some("another"));
        // and one that is removed is gone
        let clear = NodeInput { clear_password: true, ..input(Some(&id), "A", A, "") };
        assert_eq!(nodes.save(&clear), Ok(None));
        assert_eq!((password(&nodes, &id), chain.get(&id)), (None, Ok(None)));
    }

    #[test]
    fn a_password_that_cannot_be_deleted_is_still_not_sent_elsewhere() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        nodes.save(&input(None, "A", A, "password of A")).unwrap();
        let id = nodes.all()[0].id.clone();
        chain.locked(true);
        assert!(nodes.save(&input(Some(&id), "A", B, "")).unwrap().is_some());
        chain.locked(false);
        assert_eq!(chain.get(&id).unwrap().as_deref(), Some("password of A"), "the keychain still has it");
        assert_eq!(password(&nodes, &id), None);
        // the file, edited by hand, does not send it there either
        for origin in ["password_origin", "token_origin"] {
            let edited = json!([{"id": id, "name": "A", "base_url": B, "user": "anna", origin: A}]);
            fs::write(dir.path().join("profiles.json"), edited.to_string()).unwrap();
            assert_eq!(password(&open(dir.path(), &chain), &id), None);
        }
    }

    #[test]
    fn a_locked_keychain_loses_no_password_and_stops_nobody() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        nodes.save(&input(None, "A", A, "t")).unwrap();
        let nodes = open(dir.path(), &chain);
        chain.locked(true);
        let node = nodes.all().remove(0);
        assert!(node.has_password() && nodes.entry(&node).password.unwrap_err().contains("locked"));
        // a password that cannot be kept is refused, not dropped without a word
        assert!(nodes.save(&input(None, "B", B, "t")).unwrap_err().contains("could not keep"));
        assert_eq!(nodes.all().len(), 1);
        assert_eq!(nodes.save(&input(None, "B", B, "")), Ok(None));
        // deleting works, and says what is left
        assert!(nodes.delete(&node.id).unwrap().unwrap().contains("could not delete the password"));
        assert_eq!(nodes.all().len(), 1);
    }

    #[test]
    fn what_was_filled_in_is_checked() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        nodes.save(&input(None, "Plant Ä", A, "")).unwrap();
        for (wrong, why) in [
            (input(None, "plant ä", B, ""), "already"),
            (input(None, " ", B, ""), "name"),
            (input(Some("nope"), "X", B, ""), "not in the list"),
            (input(None, "X", "no address", ""), "not an address"),
            (NodeInput { user: " ".into(), ..input(None, "X", B, "p") }, "user name"),
        ] {
            assert!(nodes.save(&wrong).unwrap_err().contains(why), "{wrong:?}");
        }
        assert_eq!(nodes.all().len(), 1);
    }

    #[test]
    fn a_user_name_is_enough_and_a_password_needs_one() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let nodes = open(dir.path(), &chain);
        nodes.save(&input(None, "A", A, "")).unwrap();
        let id = nodes.all()[0].id.clone();
        assert_eq!((nodes.get(&id).unwrap().user(), chain.asked()), ("anna", 0));
        nodes.save(&input(Some(&id), "A", A, "p")).unwrap();
        let nobody = NodeInput { user: String::new(), ..input(Some(&id), "A", A, "") };
        assert!(nodes.save(&nobody).unwrap_err().contains("user name"));
        assert_eq!(nodes.get(&id).unwrap().user(), "anna", "nothing was changed");
        assert_eq!(nodes.save(&NodeInput { clear_password: true, ..nobody }), Ok(None));
        let node = nodes.get(&id).unwrap();
        assert_eq!((node.user(), node.has_password()), ("", false));
        // the password of one user may be that of another: whoever had a token only gives the name of its account
        nodes.save(&input(Some(&id), "A", A, "p")).unwrap();
        nodes.save(&NodeInput { user: "olga".into(), ..input(Some(&id), "A", A, "") }).unwrap();
        assert_eq!(password(&nodes, &id).as_deref(), Some("p"));
    }

    #[test]
    fn a_token_of_release_1_1_is_the_password_of_admin() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let file = dir.path().join("profiles.json");
        let old = json!([
            {"id": "p1", "name": "Plant A", "base_url": A, "token_origin": A},
            {"id": "p2", "name": "Plant B", "base_url": B},
        ]);
        fs::write(&file, old.to_string()).unwrap();
        chain.set("p1", "the token").unwrap();
        let nodes = open(dir.path(), &chain);
        let read = |nodes: &Nodes| {
            let list = nodes.all().into_iter().map(|n| (n.name.clone(), n.user().to_owned(), password(nodes, &n.id)));
            list.collect::<Vec<_>>()
        };
        let expected = [
            ("Plant A".to_owned(), "admin".to_owned(), Some("the token".to_owned())),
            ("Plant B".to_owned(), String::new(), None),
        ];
        assert_eq!(read(&nodes), expected);
        // the same after the file was written by this version, and after the app was started again
        nodes.save(&input(None, "C", "http://192.0.2.3", "")).unwrap();
        assert_eq!(read(&nodes)[..2], expected);
        assert_eq!(read(&open(dir.path(), &chain))[..2], expected);
        // the page of the launcher sends back what it was given
        nodes.save(&NodeInput { user: "admin".into(), ..input(Some("p1"), "Plant A", A, "") }).unwrap();
        assert_eq!(read(&open(dir.path(), &chain))[..2], expected);
        assert!(fs::read_to_string(&file).unwrap().contains(r#""user": "admin""#));
    }

    #[test]
    fn the_list_begins_with_this_computer_unless_an_engine_is_bundled() {
        let dir = tempfile::tempdir().unwrap();
        let names = |lonely| {
            let nodes = Nodes::open(dir.path().join("profiles.json"), Box::<Memory>::default(), lonely).0;
            nodes.all().into_iter().map(|n| n.base_url).collect::<Vec<_>>()
        };
        assert_eq!(names(true), [LOCAL]);
        assert_eq!(names(false), [""; 0]);
    }

    #[test]
    fn the_bundled_engine_of_release_1_0_1_leaves_the_list_and_the_keychain() {
        let (dir, chain) = (tempfile::tempdir().unwrap(), Chain::default());
        let file = dir.path().join("profiles.json");
        let old = r#"[{"id": "local", "name": "This computer", "base_url": "http://127.0.0.1:8080"},
            {"id": "bundled", "name": "Engine on this computer", "base_url": "http://127.0.0.1:18765",
             "token_origin": "http://127.0.0.1:18765"}]"#;
        fs::write(&file, old).unwrap();
        chain.set(BUNDLED, "old").unwrap();
        let nodes = open(dir.path(), &chain);
        assert_eq!(nodes.all().len(), 1, "at once");
        nodes.forget_bundled();
        assert!(!fs::read_to_string(&file).unwrap().contains(BUNDLED));
        assert_eq!(chain.get(BUNDLED), Ok(None));
        let asked = chain.asked();
        nodes.forget_bundled();
        assert_eq!(chain.asked(), asked, "and nobody asks the keychain again");
    }
}
