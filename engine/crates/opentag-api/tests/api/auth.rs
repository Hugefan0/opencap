//! Who may ask for what: the ways to say who one is, the three roles, and an API that has no account yet.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use opentag_api::{ApiOptions, Auth, Reach};
use opentag_core::accounts::{Accounts, Cost, Place, USERS_FILE};
use opentag_core::config::{ApiCfg, ManageUsers, Role};
use serde_json::json;

use crate::client::{
    accounts_in, add, auth_in, detail, empty_project, password, people, people_in, Api, Dir, ADMIN, OPERATOR, VIEWER,
};
use crate::engine::{api, Engine};

const READ_ONCE: &str = "/devices/Site 001/8 PUMP/read-once";

#[tokio::test]
async fn somebody_has_to_sign_in_for_everything_that_is_not_open() {
    let (a, _) = api();
    for (method, path) in [
        ("GET", "/channels"),
        ("GET", "/devices/Site 001/8 PUMP"),
        ("GET", "/devices/Site 001/8 PUMP/values"),
        ("POST", READ_ONCE),
        ("POST", "/reload"),
        ("GET", "/api/v1/users"),
        ("POST", "/api/v1/logout"),
    ] {
        let refused = a.ask(method, path).await.expect(401);
        assert_eq!(refused["reason"], "sign_in", "{path}");
        let refused = a.ask(method, path).in_session("0123").await.expect(401);
        assert_eq!(refused["reason"], "session_ended", "{path}");
        a.ask(method, path).by(ADMIN).await.expect(200);
        if path == "/api/v1/logout" {
            continue;
        }
        a.ask(method, path).basic(ADMIN, &password(ADMIN)).await.expect(200);
    }
    // that a path does not exist is for those who are signed in to know
    let (a, _) = api();
    a.get("/nothing").await.expect(401);
    a.get("/api/v1/nothing").await.expect(401);
    a.get("/nothing").by(ADMIN).await.expect(404);
    let info = a.get("/api/v1/auth-info").await.expect(200);
    let said =
        json!({"open": false, "accounts": true, "first_login": "no", "problem": null, "tokens_are_passwords": false});
    assert_eq!(info, said, "and nothing else is said");
}

/// A script of before gets an answer that says what to do.
#[tokio::test]
async fn a_token_of_before_is_told_that_the_tokens_are_gone() {
    let (a, _) = api();
    for token in ["Bearer secret", "bearer x", "Bearer"] {
        let refused = a.get("/channels").header("Authorization", token).await.expect(401);
        assert_eq!(refused["reason"], "tokens_are_gone", "{token}");
        assert!(detail(&refused).contains("/api/v1/login"), "{refused}");
    }
}

/// A proxy with a login of its own passes on what it was sent.
#[tokio::test]
async fn with_a_session_the_authorization_is_not_looked_at() {
    let (a, _) = api();
    for other in ["Basic cHJveHk6cHJveHk=", "Bearer proxy", "Negotiate proxy"] {
        a.get("/channels").by(VIEWER).header("Authorization", other).await.expect(200);
        let refused = a.get("/channels").in_session("gone").header("Authorization", other).await.expect(401);
        assert_eq!(refused["reason"], "session_ended", "{other}");
    }
    // an open route looks at neither, so what is wrong there costs nobody a try
    for _ in 0..40 {
        a.get("/health").basic(ADMIN, "wrong").await.expect(200);
        a.get("/api/v1/auth-info").in_session("gone").await.expect(200);
        a.get("/api/v1/setup").basic(ADMIN, "wrong").await.expect(200);
    }
    a.login(ADMIN, &password(ADMIN)).await.expect(200);
}

/// A browser that is asked for Basic shows a dialog of its own and sends the password with every request from then on, also those
/// that a page of another site makes.
#[tokio::test]
async fn a_browser_is_never_asked_for_basic() {
    let (a, _) = api();
    for ask in [
        a.get("/channels"),
        a.get("/channels").in_session("gone"),
        a.get("/channels").basic(ADMIN, "wrong"),
        a.get("/channels").header("Authorization", "Bearer x"),
        a.login(ADMIN, "wrong"),
    ] {
        let refused = ask.await;
        assert_eq!(refused.header("WWW-Authenticate"), "OpenTag");
        refused.expect(401);
    }
}

/// A proxy that asks for Basic itself, and a browser that has kept it: a page of another site could change things with it.
#[tokio::test]
async fn with_basic_a_page_of_another_site_changes_nothing() {
    let engine = Arc::new(Engine::default());
    let options = ApiOptions { cors_origins: vec!["https://app.example".into()], ..Default::default() };
    let a = Api::new(opentag_api::router(engine.clone(), people(), options));
    let reload = || a.post("/reload").host("node.example:8080").basic(ADMIN, &password(ADMIN));
    for other in ["https://evil.example", "http://node.example", "null", ""] {
        let refused = reload().header("Origin", other).await.expect(403);
        assert_eq!(refused["reason"], "origin", "{other}");
    }
    // a wrong password is not even looked at, so such a page cannot make this computer wait
    for _ in 0..40 {
        let guess = a.post("/reload").basic(ADMIN, "wrong").header("Origin", "https://evil.example");
        assert_eq!(guess.await.expect(403)["reason"], "origin");
    }
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 0);
    reload().await.expect(200);
    for own in ["http://node.example:8080", "https://app.example"] {
        reload().header("Origin", own).await.expect(200);
    }
    // it can send a read, but not see the answer; and the header of a session it cannot send
    a.get("/channels").basic(ADMIN, &password(ADMIN)).header("Origin", "https://evil.example").await.expect(200);
    a.post("/reload").by(ADMIN).header("Origin", "https://proxied.example").await.expect(200);
}

#[tokio::test]
async fn without_any_account_it_only_reads_and_only_for_this_computer() {
    let engine = Arc::new(Engine::default());
    let d = Dir::new();
    let a = Api::with(engine.clone(), auth_in(&d), &d);
    for host in ["127.0.0.1:8080", "localhost:8080", "[::1]:8080", "LOCALHOST"] {
        a.get("/channels").host(host).await.expect(200);
    }
    // the rest of 127.0.0.0/8, what only looks like it, and what a page of another site sends (DNS rebinding)
    for host in ["127.0.0.2:8080", "localhost.evil.example", "0.0.0.0:8080", "evil.example:8080"] {
        let refused = a.get("/channels").host(host).await.expect(403);
        assert_eq!(detail(&refused), "there is no account yet: only requests to localhost are answered", "{host}");
        assert_eq!(refused["reason"], "no_accounts");
    }
    for (method, path) in
        [("POST", "/reload"), ("POST", READ_ONCE), ("GET", "/api/v1/users"), ("POST", "/api/v1/users")]
    {
        let refused = a.ask(method, path).await.expect(403);
        assert!(detail(&refused).starts_with("there is no account yet, so the API is read-only"), "{path}: {refused}");
        assert_eq!(refused["reason"], "no_accounts");
    }
    // nobody can sign in, and what is sent all the same changes nothing
    assert_eq!(a.login(ADMIN, "a long password").await.expect(403)["reason"], "no_accounts");
    a.get("/channels").basic(ADMIN, "wrong").await.expect(200);
    a.get("/channels").in_session("gone").await.expect(200);
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 0);
    a.get("/health").host("evil.example").await.expect(200);
}

/// It refused to start before. A node whose accounts are missing goes on reading its PLCs, and tells nobody what it reads.
#[tokio::test]
async fn without_any_account_the_network_gets_the_open_routes_and_nothing_else() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let auth = Arc::new(Auth::new(Arc::new(accounts_in(&d)), Reach::Network));
    let a = Api::with(Arc::new(Engine::default()), auth, &d);
    for from in ["192.0.2.7", "127.0.0.1"] {
        for open in ["/health", "/health/live", "/metrics", "/api/v1/auth-info", "/api/v1/about", "/ui/"] {
            a.get(open).from(from).await.expect(200);
        }
        for path in ["/channels", "/api/v1/status", "/api/v1/whoami", "/api/v1/audit", "/api/v1/ws", "/nothing"] {
            let refused = a.get(path).from(from).await.expect(403);
            assert_eq!(refused["reason"], "no_accounts", "{path}");
            assert!(!refused.to_string().contains(d.to_str().unwrap()), "it is for people nobody knows: {refused}");
        }
        a.post("/reload").from(from).await.expect(403);
        a.login(ADMIN, "a long password").from(from).await.expect(403);
    }
    let info = |from: &str| a.get("/api/v1/auth-info").from(from);
    let said = info("192.0.2.7").await.expect(200);
    assert_eq!(
        (&said["open"], &said["accounts"], &said["first_login"]),
        (&json!(false), &json!(false), &json!("elsewhere"))
    );
    assert_eq!(info("127.0.0.1").await.expect(200)["first_login"], "here");
}

#[tokio::test]
async fn without_any_account_nobody_is_sent_to_the_web_ui_where_that_cannot_make_one() {
    let ask = |manage: ManageUsers, can_write: bool, reach: Reach| async move {
        let d = Dir::with_project(&empty_project(), "instance: t\n");
        if !can_write {
            std::fs::create_dir(d.join(format!("{USERS_FILE}.lock"))).unwrap();
        }
        let accounts = Accounts::open(Place::new(&d, None), manage, Cost::FOR_TESTS);
        let api: ApiCfg = serde_json::from_value(json!({})).unwrap();
        accounts.start(&api, &|_| None, &|_, _| Ok(()));
        let a = Api::with(Arc::new(Engine::default()), Arc::new(Auth::new(Arc::new(accounts), reach)), &d);
        let mut said = vec![detail(&a.get("/api/v1/users").await.expect(403)).to_string()];
        if reach == Reach::ThisComputer {
            let me = a.get("/api/v1/whoami").await.expect(200);
            said.push(me["config_writable_reason"].as_str().unwrap().to_string());
        }
        said
    };
    for reach in [Reach::ThisComputer, Reach::Network] {
        for (manage, can_write, web_ui) in
            [(ManageUsers::Api, true, true), (ManageUsers::CommandLine, true, false), (ManageUsers::Api, false, false)]
        {
            for said in ask(manage, can_write, reach).await {
                assert!(said.contains("`opentag-engine user add <name> --role admin`"), "{said}");
                assert_eq!(said.contains("web UI"), web_ui, "{manage:?}, {can_write}: {said}");
            }
        }
    }
}

/// "No accounts" and "nobody knows" are not the same: an unreadable file opens nothing, and nobody makes a first account.
#[tokio::test]
async fn while_the_accounts_cannot_be_read_nobody_is_let_in_and_nobody_is_first() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    std::fs::write(d.join(USERS_FILE), "{broken").unwrap();
    let a = Api::with(Arc::new(Engine::default()), auth_in(&d), &d);
    let first = a.post("/api/v1/setup").header("X-OpenTag-Client", "ui").header("Content-Type", "application/json");
    for ask in [
        a.get("/channels"),
        a.get("/channels").in_session("gone"),
        a.get("/channels").basic(ADMIN, &password(ADMIN)),
        a.post("/reload"),
        a.login(ADMIN, &password(ADMIN)),
        first.json(json!({"name": "anna", "password": "a long password"})),
    ] {
        let refused = ask.await.expect(503);
        assert_eq!(refused["reason"], "accounts_unreadable");
        assert!(detail(&refused).contains(USERS_FILE), "{refused}");
    }
    let info = a.get("/api/v1/auth-info").await.expect(200);
    assert_eq!((&info["open"], &info["accounts"], &info["first_login"]), (&json!(false), &json!(true), &json!("no")));
    assert!(info["problem"].as_str().unwrap().contains(USERS_FILE), "{info}");
    assert_eq!(a.get("/api/v1/setup").await.expect(200)["needed"], false);
    a.get("/health").await.expect(200);
}

#[tokio::test]
async fn an_account_has_a_name_and_a_role() {
    let engine = Arc::new(Engine::default());
    let a = Api::bare(engine.clone(), people());
    for (who, role) in [(ADMIN, "admin"), (OPERATOR, "operator"), (VIEWER, "viewer")] {
        a.get("/channels").by(who).await.expect(200);
        let me = a.get("/api/v1/whoami").by(who).await.expect(200);
        assert_eq!((&me["name"], &me["role"], &me["change_password"]), (&json!(who), &json!(role), &json!(false)));
    }
    let refused = a.post("/reload").by(VIEWER).await.expect(403);
    assert_eq!(detail(&refused), "'wall' has the role viewer: this needs the permission node.operate");
    assert_eq!(refused["reason"], "role");
    a.post(READ_ONCE).by(VIEWER).await.expect(403);
    let refused = a.post("/api/v1/alarms/ack-all").by(VIEWER).await.expect(403);
    assert_eq!(detail(&refused), "'wall' has the role viewer: this needs the permission alarms.ack");
    a.post("/reload").by(ADMIN).await.expect(200);
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 1);
    // as it is stored, however it is typed: the audit log and the two-person rule mean the account
    let me = a.get("/api/v1/whoami").basic("BOSS", &password(ADMIN)).await.expect(200);
    assert_eq!(me["name"], "boss");

    // somebody who is signed in is answered at any host: the session is the protection
    a.get("/channels").by(VIEWER).host("192.0.2.30:8080").await.expect(200);
    a.get("/channels").by(VIEWER).without_host().await.expect(200);
}

/// RFC 0002: an operator asks for writes and acknowledges alarms; besides that the role reads.
#[tokio::test]
async fn an_operator_reads_and_changes_no_configuration() {
    let (a, _) = api();
    let me = a.get("/api/v1/whoami").by(OPERATOR).await.expect(200);
    assert_eq!((&me["role"], &me["config_writable"]), (&json!("operator"), &json!(false)));
    a.get("/api/v1/status").by(OPERATOR).await.expect(200);
    let refused = a.post("/api/v1/reload").by(OPERATOR).await.expect(403);
    assert_eq!(detail(&refused), "'shift' has the role operator: this needs the permission node.operate");
    a.post("/api/v1/reload").by(ADMIN).await.expect(200);
}

#[tokio::test]
async fn whoami_says_whether_the_caller_can_change_the_configuration_or_why_not() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let me = a.get("/api/v1/whoami").by(ADMIN).await.expect(200);
    assert_eq!((&me["name"], &me["role"], &me["open"]), (&json!("boss"), &json!("admin"), &json!(false)));
    for what in ["config_writable", "streams_writable", "import_writable"] {
        assert_eq!(me[what], true, "{what}");
    }
    assert!(me.get("config_writable_reason").is_none(), "{me}");
    for (who, role) in [(VIEWER, "viewer"), (OPERATOR, "operator")] {
        let me = a.get("/api/v1/whoami").by(who).await.expect(200);
        for what in ["config_writable", "streams_writable", "import_writable"] {
            assert_eq!(me[what], false, "{role}: {what}");
        }
        assert!(me["config_writable_reason"].as_str().unwrap().contains(role), "{me}");
    }
    // without a configuration there is nothing to change
    let bare = Api::bare(Arc::new(Engine::default()), people());
    let me = bare.get("/api/v1/whoami").by(ADMIN).await.expect(200);
    assert_eq!(me["config_writable"], false);
    // without an account everybody is a viewer, and the reason says how to get further
    let empty = Dir::with_project(&empty_project(), "instance: t\n");
    let open = Api::with(Arc::new(Engine::default()), auth_in(&empty), &empty);
    let me = open.get("/api/v1/whoami").await.expect(200);
    assert_eq!((&me["name"], &me["config_writable"], &me["open"]), (&json!("anonymous"), &json!(false), &json!(true)));
    assert!(me["config_writable_reason"].as_str().unwrap().contains("opentag-engine user add"), "{me}");
    // a file that says nothing is as writable as any other
    std::fs::write(d.join("project.json"), "{}").unwrap();
    let me = a.get("/api/v1/whoami").by(ADMIN).await.expect(200);
    assert_eq!((&me["config_writable"], me.get("config_writable_reason")), (&json!(true), None), "{me}");
}

/// RFC 0005 section 9: the engine that the desktop app brings along. Another user of the computer must not get in either.
#[tokio::test]
async fn the_desktop_app_is_an_admin_with_a_session_that_does_not_end() {
    let secret = "0".repeat(64);
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let auth = Arc::new(Auth::new(Arc::new(accounts_in(&d)), Reach::ThisComputer).with_desktop(&secret));
    let a = Api::with(Arc::new(Engine::default()), auth, &d);
    let me = a.get("/api/v1/whoami").in_session(&secret).await.expect(200);
    assert_eq!((&me["name"], &me["role"], &me["change_password"]), (&json!("desktop"), &json!("admin"), &json!(false)));

    // it counts as a node with accounts: no open reads and no first login
    assert_eq!(a.get("/channels").await.expect(401)["reason"], "sign_in");
    a.get("/channels").in_session("gone").await.expect(401);
    let info = a.get("/api/v1/auth-info").await.expect(200);
    assert_eq!((&info["open"], &info["accounts"], &info["first_login"]), (&json!(false), &json!(true), &json!("no")));
    assert_eq!(a.get("/api/v1/setup").await.expect(200)["needed"], false);
    a.post("/api/v1/setup").header("X-OpenTag-Client", "ui").json(json!({})).await.expect(409);
    // nobody can sign in with that name, and a wrong secret is no wrong try
    a.login("desktop", &secret).await.expect(401);

    // it cannot sign out, and has no password
    let refused = a.post("/api/v1/logout").in_session(&secret).await.expect(409);
    assert_eq!(refused["reason"], "own_account");
    let change = json!({"current": secret, "new": "another long one"});
    let refused = a.put("/api/v1/account/password").in_session(&secret).json(change).await.expect(409);
    assert_eq!(refused["reason"], "own_account");
    a.get("/channels").in_session(&secret).await.expect(200);

    // it makes accounts like any other admin, and has none itself
    let ben = json!({"name": "ben", "role": "admin", "password": password("ben")});
    a.post("/api/v1/users").in_session(&secret).json(ben).await.expect(201);
    let users = a.get("/api/v1/users").in_session(&secret).await.expect(200);
    assert_eq!(users["users"].as_array().unwrap().len(), 1);
    assert_eq!(d.audited().last().unwrap()["who"], "desktop");
    // also when the file of the others cannot be read, since it is not in it
    let auth = |d: &Dir| Arc::new(Auth::new(Arc::new(accounts_in(d)), Reach::ThisComputer).with_desktop(&secret));
    std::fs::write(d.join(USERS_FILE), "{broken").unwrap();
    let a = Api::with(Arc::new(Engine::default()), auth(&d), &d);
    a.get("/channels").in_session(&secret).await.expect(200);
    a.get("/channels").await.expect(503);
}

/// Only an admin knows who has an account and when they sign in.
#[tokio::test]
async fn the_entries_about_the_accounts_are_for_an_admin() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::with(Arc::new(Engine::default()), people_in(&d), &d);
    a.edit("POST", "/api/v1/channels", json!({"name": "First"})).await.expect(201);
    let ben = json!({"name": "ben", "role": "viewer", "password": password("ben")});
    a.post("/api/v1/users").by(ADMIN).json(ben).await.expect(201);
    a.edit("POST", "/api/v1/channels", json!({"name": "Second"})).await.expect(201);
    let actions = |entries: serde_json::Value| -> Vec<String> {
        entries["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap().to_string()).collect()
    };
    for who in [OPERATOR, VIEWER] {
        for query in ["", "?limit=2", "?action=channel"] {
            let seen = actions(a.get(&format!("/api/v1/audit{query}")).by(who).await.expect(200));
            assert_eq!(seen, ["channel.create", "channel.create"], "{who}: a page is as long as it says");
        }
        for query in ["?action=user", "?action=user.create", "?action=session", "?who=shift", "?target=ben"] {
            let seen = actions(a.get(&format!("/api/v1/audit{query}")).by(who).await.expect(200));
            assert!(seen.is_empty(), "{who} {query}: {seen:?}");
        }
    }
    let seen = actions(a.get("/api/v1/audit").by(ADMIN).await.expect(200));
    assert_eq!(seen.iter().filter(|action| *action == "session.login").count(), 3, "{seen:?}");
    assert!(seen.contains(&"user.create".to_string()));
}

/// An account that somebody else gave a password.
#[tokio::test]
async fn before_it_has_a_password_of_its_own_an_account_can_do_nothing_but_choose_one() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let new = json!({"name": "ben", "role": "admin", "password": password("ben")});
    a.post("/api/v1/users").by(ADMIN).json(new).await.expect(201);
    let signed_in = a.login("ben", &password("ben")).await.expect(200);
    assert_eq!(signed_in["change_password"], true);
    let session = signed_in["session"].as_str().unwrap();
    let me = a.get("/api/v1/whoami").in_session(session).await.expect(200);
    assert_eq!((&me["name"], &me["change_password"]), (&json!("ben"), &json!(true)));
    for (method, path) in [
        ("GET", "/channels"),
        ("GET", "/api/v1/status"),
        ("GET", "/api/v1/users"),
        ("PATCH", "/api/v1/users/ben"),
        ("POST", "/api/v1/users"),
        ("POST", "/reload"),
        ("GET", "/api/v1/ws"),
        ("GET", "/nothing"),
    ] {
        for ask in [a.ask(method, path).in_session(session), a.ask(method, path).basic("ben", &password("ben"))] {
            assert_eq!(ask.await.expect(403)["reason"], "change_password", "{method} {path}");
        }
    }
    let own = json!({"current": password("ben"), "new": "my own long one"});
    a.put("/api/v1/account/password").in_session(session).json(own).await.expect(200);
    a.get("/api/v1/status").in_session(session).await.expect(200);
    let me = a.get("/api/v1/whoami").in_session(session).await.expect(200);
    assert_eq!(me["change_password"], false);
}

/// The names of the accounts are not told to somebody who guesses: every refusal looks the same.
#[tokio::test]
async fn a_wrong_password_an_unknown_name_and_a_disabled_account_have_the_same_answer() {
    let d = Dir::new();
    let accounts = accounts_in(&d);
    add(&accounts, ADMIN, Role::Admin);
    add(&accounts, "gone", Role::Viewer);
    let a = Api::with(Arc::new(Engine::default()), auth_in(&d), &d);
    a.patch("/api/v1/users/gone").by(ADMIN).json(json!({"enabled": false})).await.expect(200);
    let mut answers = Vec::new();
    for (name, with) in [(ADMIN, "wrong password"), ("nobody", "wrong password"), ("gone", &password("gone"))] {
        let (login, basic) = (a.login(name, with).await, a.get("/channels").basic(name, with).await);
        answers.push((login.header("Retry-After").to_string(), login.expect(401)));
        answers.push((basic.header("Retry-After").to_string(), basic.expect(401)));
    }
    assert!(answers.windows(2).all(|two| two[0] == two[1]), "{answers:?}");
    assert_eq!(answers[0].1["reason"], "wrong_password");
}
