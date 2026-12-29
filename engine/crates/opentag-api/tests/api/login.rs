//! Signing in and out: sessions, HTTP Basic, one's own password, and the waiting after wrong ones.

use std::future::IntoFuture;
use std::sync::Arc;

use futures_util::future::join_all;
use opentag_core::accounts::{By, Patch};
use opentag_core::config::Role;
use opentag_core::time::Timestamp;
use serde_json::{json, Value};

use crate::client::{
    accounts_in, add, auth_in, detail, empty_project, password, people_in, Api, Dir, Time, ADMIN, OPERATOR, VIEWER,
};
use crate::engine::{api, Engine};

const OWN: &str = "/api/v1/account/password";

/// The API for the people of a new directory, by a clock that stands still.
fn by_the_clock() -> (Api, Time, Dir) {
    let (d, time) = (Dir::with_project(&empty_project(), "instance: t\n"), Time::default());
    people_in(&d);
    let a = Api::with(Arc::new(Engine::default()), time.auth_in(&d), &d);
    (a, time, d)
}

async fn session(a: &Api, name: &str, password: &str) -> String {
    a.login(name, password).await.expect(200)["session"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_login_gives_a_session_that_goes_with_each_request_until_it_is_signed_out() {
    let (a, _) = api();
    let signed_in = a.login("Boss", &password(ADMIN)).await.expect(200);
    let session = signed_in["session"].as_str().unwrap();
    assert!(session.len() == 64 && session.chars().all(|c| c.is_ascii_hexdigit()), "256 random bits: {session}");
    let who = json!({"session": session, "name": "boss", "role": "admin", "change_password": false});
    assert_eq!(signed_in, who, "with the name as it is stored");
    assert_ne!(a.login(ADMIN, &password(ADMIN)).await.expect(200)["session"], session);

    a.get("/channels").in_session(session).await.expect(200);
    a.post("/api/v1/logout").in_session(session).await.expect(200);
    for (method, path) in [("GET", "/channels"), ("POST", "/api/v1/logout")] {
        assert_eq!(a.ask(method, path).in_session(session).await.expect(401)["reason"], "session_ended");
    }
    a.get("/channels").by(ADMIN).await.expect(200);
    // with Basic there is no session to end
    a.post("/api/v1/logout").basic(ADMIN, &password(ADMIN)).await.expect(200);
}

#[tokio::test]
async fn a_login_that_is_none_says_what_is_missing_and_shows_nothing_of_it() {
    let (a, _) = api();
    for (body, field) in [
        (json!({"name": "boss"}), "password"),
        (json!({"password": "hunter2-hunter2"}), "name"),
        (json!({"name": 7, "password": "hunter2-hunter2"}), "name"),
        (json!({"name": "boss", "password": ["hunter2-hunter2"]}), "password"),
        (json!({"name": "boss", "password": "hunter2-hunter2", "pasword": "hunter2-hunter2"}), "pasword"),
    ] {
        let refused = a.post("/api/v1/login").json(body).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], json!(["body", field]), "{refused}");
        assert!(!refused.to_string().contains("hunter2"), "{refused}");
    }
    for text in ["", "{", "[]", "\"hunter2-hunter2\""] {
        let refused = a.post("/api/v1/login").body(text).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], json!(["body"]), "{text}");
    }
    // nobody forgets the one way there is
    a.get("/api/v1/login").await.expect(405);
}

#[tokio::test]
async fn a_session_ends_after_12_hours_without_a_request_and_after_30_days_with_them() {
    const HOUR: u64 = 3600;
    let (a, time, _d) = by_the_clock();
    let (idle, busy) = (session(&a, ADMIN, &password(ADMIN)).await, session(&a, ADMIN, &password(ADMIN)).await);
    time.pass(11 * HOUR);
    a.get("/channels").in_session(&busy).await.expect(200);
    time.pass(HOUR);
    assert_eq!(a.get("/channels").in_session(&idle).await.expect(401)["reason"], "session_ended");
    for _ in 0..(30 * 24 - 12) / 6 - 1 {
        a.get("/channels").in_session(&busy).await.expect(200);
        time.pass(6 * HOUR);
    }
    a.get("/channels").in_session(&busy).await.expect(200);
    time.pass(6 * HOUR);
    a.get("/channels").in_session(&busy).await.expect(401);
}

/// They are in memory only: another start of the engine has none of them.
#[tokio::test]
async fn a_session_ends_with_the_engine() {
    let d = Dir::new();
    people_in(&d);
    let session = session(&Api::bare(Arc::new(Engine::default()), auth_in(&d)), ADMIN, &password(ADMIN)).await;
    let again = Api::bare(Arc::new(Engine::default()), auth_in(&d));
    assert_eq!(again.get("/channels").in_session(&session).await.expect(401)["reason"], "session_ended");
}

#[tokio::test]
async fn the_51st_session_of_an_account_ends_its_oldest() {
    let (a, _) = api();
    let first = session(&a, ADMIN, &password(ADMIN)).await;
    let second = session(&a, ADMIN, &password(ADMIN)).await;
    let other = session(&a, VIEWER, &password(VIEWER)).await;
    for _ in 0..49 {
        session(&a, ADMIN, &password(ADMIN)).await;
    }
    a.get("/channels").in_session(&first).await.expect(401);
    a.get("/channels").in_session(&second).await.expect(200);
    a.get("/channels").in_session(&other).await.expect(200);
}

/// Everything somebody is let in with ends, by a change over the API as by one of the command line.
#[tokio::test]
async fn what_an_account_is_let_in_with_ends_when_it_is_changed() {
    for change in [
        json!({"role": "operator"}),
        json!({"enabled": false}),
        json!({"password": "another long one"}),
        json!({"change_password": true}),
        json!(null),
    ] {
        for on_the_command_line in [false, true] {
            let d = Dir::with_project(&empty_project(), "instance: t\n");
            let auth = people_in(&d);
            let a = Api::with(Arc::new(Engine::default()), auth.clone(), &d);
            let of_the_viewer =
                [session(&a, VIEWER, &password(VIEWER)).await, session(&a, VIEWER, &password(VIEWER)).await];
            let basic = || a.get("/channels").basic(VIEWER, &password(VIEWER));
            basic().await.expect(200);
            a.session(OPERATOR).await;

            match (&change, on_the_command_line) {
                (Value::Null, false) => drop(a.delete("/api/v1/users/WALL").by(ADMIN).await.expect(200)),
                (change, false) => drop(a.patch("/api/v1/users/WALL").by(ADMIN).json(change.clone()).await.expect(200)),
                (change, true) => {
                    let by = By::CommandLine { user: "root", now: Timestamp::now() };
                    let other = accounts_in(&d);
                    let patch = Patch {
                        role: change["role"].as_str().map(|_| Role::Operator),
                        enabled: change["enabled"].as_bool(),
                        password: change["password"].as_str().map(str::to_string),
                        change_password: change["change_password"].as_bool(),
                    };
                    match change {
                        Value::Null => other.delete(&by, VIEWER, &|_, _| Ok(())).map(drop).unwrap(),
                        _ => other.change(&by, VIEWER, &patch, &|_, _| Ok(())).map(drop).unwrap(),
                    }
                    // once a second in the engine
                    auth.refresh(&opentag_core::config::audit::AuditLog::new(None));
                }
            }
            for session in &of_the_viewer {
                let refused = a.get("/channels").in_session(session).await.expect(401);
                assert_eq!(refused["reason"], "session_ended", "{change}");
            }
            let again = basic().await;
            match &change {
                Value::Object(change) if change.contains_key("role") => drop(again.expect(200)),
                Value::Object(change) if change.contains_key("change_password") => drop(again.expect(403)),
                _ => assert_eq!(again.expect(401)["reason"], "wrong_password", "{change}"),
            }
            for other in [ADMIN, OPERATOR] {
                a.get("/channels").by(other).await.expect(200);
            }
        }
    }
}

/// An admin does that at the command line to end what somebody has open. The two commands are done before the engine looks again.
#[tokio::test]
async fn a_session_ends_also_when_its_account_was_disabled_and_enabled_between_two_looks() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let auth = people_in(&d);
    let a = Api::with(Arc::new(Engine::default()), auth.clone(), &d);
    let of_the_viewer = session(&a, VIEWER, &password(VIEWER)).await;
    let other = session(&a, OPERATOR, &password(OPERATOR)).await;
    let (by, shell) = (By::CommandLine { user: "root", now: Timestamp::now() }, accounts_in(&d));
    for enabled in [Some(false), Some(true)] {
        shell.change(&by, VIEWER, &Patch { enabled, ..Patch::default() }, &|_, _| Ok(())).unwrap();
    }
    auth.refresh(&opentag_core::config::audit::AuditLog::new(None));
    let refused = a.get("/channels").in_session(&of_the_viewer).await.expect(401);
    assert_eq!(refused["reason"], "session_ended");
    a.get("/channels").in_session(&other).await.expect(200);
    a.login(VIEWER, &password(VIEWER)).await.expect(200);
}

#[tokio::test]
async fn somebody_who_changes_their_password_stays_signed_in_there_and_nowhere_else() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let (here, there) = (session(&a, VIEWER, &password(VIEWER)).await, session(&a, VIEWER, &password(VIEWER)).await);
    a.get("/channels").basic(VIEWER, &password(VIEWER)).await.expect(200);
    let change = |current: &str, new: &str| a.put(OWN).in_session(&here).json(json!({"current": current, "new": new}));

    // a typing error signs nobody out
    assert_eq!(change("not this one", "my own long one").await.expect(422)["reason"], "wrong_current");
    for new in ["short", "x", &password(VIEWER), &"x".repeat(257)] {
        let refused = change(&password(VIEWER), new).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], json!(["body", "new"]), "{refused}");
        assert!(!refused.to_string().contains(&password(VIEWER)), "{refused}");
    }
    assert!(d.audited().is_empty());
    a.get("/channels").in_session(&there).await.expect(200);

    change(&password(VIEWER), "my own long one").await.expect(200);
    a.get("/channels").in_session(&here).await.expect(200);
    a.get("/channels").in_session(&there).await.expect(401);
    a.get("/channels").basic(VIEWER, &password(VIEWER)).await.expect(401);
    a.get("/channels").basic(VIEWER, "my own long one").await.expect(200);
    let entry = d.audited().pop().unwrap();
    assert_eq!(
        (&entry["action"], &entry["who"], &entry["target"]),
        (&json!("user.password"), &json!("wall"), &json!("wall"))
    );
    assert!(!d.text("audit.jsonl").contains("long one"), "never with a password");
    // and again in the same session, with the new one
    change("my own long one", "one more long one").await.expect(200);
    a.get("/channels").in_session(&here).await.expect(200);

    // with Basic as well, where nothing is left to go on
    let change = json!({"current": "one more long one", "new": "the last long one"});
    a.put(OWN).basic(VIEWER, "one more long one").json(change).await.expect(200);
    a.get("/channels").in_session(&here).await.expect(401);
    a.get("/channels").basic(VIEWER, "the last long one").await.expect(200);
}

/// The page asks for its values all the time. While the password is changed the session is one of an account that is gone for a moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_requests_beside_a_change_of_the_password_are_not_signed_out() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let mine = session(&a, VIEWER, &password(VIEWER)).await;
    let mut current = password(VIEWER);
    for n in 0..20 {
        let new = format!("password number {n}");
        let change = a.put(OWN).in_session(&mine).json(json!({"current": current, "new": new}));
        let change = tokio::spawn(change.into_future());
        while !change.is_finished() {
            for answer in join_all((0..4).map(|_| a.get("/channels").in_session(&mine).into_future())).await {
                answer.expect(200);
            }
        }
        change.await.unwrap().expect(200);
        current = new;
    }
}

/// Whoever got hold of a session is no nearer to the password.
#[tokio::test]
async fn a_wrong_current_password_is_a_wrong_try() {
    let (a, time, _d) = by_the_clock();
    let mine = session(&a, VIEWER, &password(VIEWER)).await;
    let guess =
        |current: &str| a.put(OWN).in_session(&mine).json(json!({"current": current, "new": "my own long one"}));
    for _ in 0..5 {
        guess("wrong").await.expect(422);
    }
    let refused = guess(&password(VIEWER)).await;
    assert_eq!(refused.header("Retry-After"), "1");
    assert_eq!(refused.expect(429)["reason"], "try_later");
    a.get("/channels").in_session(&mine).await.expect(200);
    time.pass(1);
    guess(&password(VIEWER)).await.expect(200);
}

#[tokio::test]
async fn after_5_wrong_passwords_a_name_waits_at_that_address_and_nowhere_else() {
    let (a, time, _d) = by_the_clock();
    let wrong = || a.login(ADMIN, "wrong").from("192.0.2.7");
    let right = |from: &str| a.login(ADMIN, &password(ADMIN)).from(from);
    for _ in 0..5 {
        assert_eq!(wrong().await.expect(401)["reason"], "wrong_password");
    }
    for wait in ["1", "2", "4", "8", "16", "32", "60", "60"] {
        // also the right one, and by Basic, and however often it is asked for
        for ask in [wrong(), right("192.0.2.7"), a.get("/channels").basic("BOSS", &password(ADMIN)).from("192.0.2.7")] {
            let refused = ask.await;
            assert_eq!(refused.header("Retry-After"), wait);
            let refused = refused.expect(429);
            assert_eq!(refused["reason"], "try_later");
            assert!(detail(&refused).contains(&format!("{wait} s")), "{refused}");
        }
        time.pass(wait.parse().unwrap());
        wrong().await.expect(401);
    }
    // nobody can lock an operator out from another computer, and the other people of this one can sign in
    right("192.0.2.8").await.expect(200);
    a.login(VIEWER, &password(VIEWER)).from("192.0.2.7").await.expect(200);
    // it is one address, however it is written
    right("::ffff:192.0.2.7").await.expect(429);
    time.pass(60);
    right("192.0.2.7").await.expect(200);
}

/// They all begin before the first of them has failed.
#[tokio::test]
async fn many_tries_at_once_do_not_get_past_the_limit() {
    let (a, _time, _d) = by_the_clock();
    let tries = join_all((0..100).map(|n| a.login(ADMIN, &format!("guess number {n}")).into_future())).await;
    let looked_at = tries.iter().filter(|answer| answer.status == 401).count();
    let waiting = tries.iter().filter(|answer| answer.status == 429).count();
    assert_eq!((looked_at, waiting), (5, 95));
}

/// Several pages that somebody opens again, or a script that starts many copies of itself.
#[tokio::test]
async fn many_right_logins_of_one_name_at_once_all_get_a_session() {
    let (a, _time, _d) = by_the_clock();
    let logins = (0..24).map(|_| a.login(ADMIN, &password(ADMIN)).into_future());
    for answer in join_all(logins).await {
        answer.expect(200);
    }
    // and none of them counts: there are five wrong ones left
    for _ in 0..5 {
        a.login(ADMIN, "wrong").await.expect(401);
    }
    a.login(ADMIN, "wrong").await.expect(429);
}

#[tokio::test]
async fn after_30_wrong_passwords_in_a_minute_an_address_waits_for_everybody_it_does_not_know() {
    let (a, time, _d) = by_the_clock();
    a.login(OPERATOR, &password(OPERATOR)).await.expect(200);
    a.get("/channels").basic(VIEWER, &password(VIEWER)).await.expect(200);
    for n in 0..30 {
        a.login(&format!("name{n}"), "wrong").await.expect(401);
    }
    let refused = a.login(ADMIN, &password(ADMIN)).await;
    assert_eq!(refused.header("Retry-After"), "60");
    refused.expect(429);
    // whoever has signed in from there is not held up by a script that goes on with an old password
    for known in [OPERATOR, VIEWER] {
        a.login(known, &password(known)).await.expect(200);
    }
    a.login(ADMIN, &password(ADMIN)).from("192.0.2.8").await.expect(200);
    time.pass(60);
    a.login(ADMIN, &password(ADMIN)).await.expect(200);
}

#[tokio::test]
async fn what_is_no_guess_costs_nothing() {
    let (a, time, _d) = by_the_clock();
    let mine = session(&a, ADMIN, &password(ADMIN)).await;
    a.get("/channels").basic(VIEWER, &password(VIEWER)).await.expect(200);
    for _ in 0..40 {
        a.get("/channels").in_session(&mine).await.expect(200);
        a.get("/channels").in_session("ended").await.expect(401);
        a.get("/channels").header("Authorization", "Bearer x").await.expect(401);
        a.get("/channels").basic(VIEWER, &password(VIEWER)).await.expect(200);
        a.login(ADMIN, &password(ADMIN)).await.expect(200);
    }
    // 5 wrong ones, and to be told to wait is none
    for _ in 0..5 {
        a.login(ADMIN, "wrong").await.expect(401);
    }
    for _ in 0..40 {
        a.login(ADMIN, "wrong").await.expect(429);
    }
    time.pass(1);
    a.login(ADMIN, &password(ADMIN)).await.expect(200);
    a.login(OPERATOR, &password(OPERATOR)).await.expect(200);
}

/// A page or a script that asks for many things at once sends its password with each of them.
#[tokio::test]
async fn many_requests_with_basic_at_once_are_one_try() {
    let (a, _time, _d) = by_the_clock();
    let asks = (0..50).map(|_| a.get("/channels").basic(OPERATOR, &password(OPERATOR)).into_future());
    for answer in join_all(asks).await {
        answer.expect(200);
    }
}

/// The pair is checked again after 5 minutes, and at once when the account is another one.
#[tokio::test]
async fn a_right_pair_of_basic_is_remembered_while_the_account_is_the_same() {
    let (a, time, d) = by_the_clock();
    let ask = |password: &str| a.get("/channels").basic(VIEWER, password);
    ask(&password(VIEWER)).await.expect(200);
    for _ in 0..5 {
        ask("wrong").await.expect(401);
    }
    // no other password gets in with it, and it is not asked to wait
    ask("wrong").await.expect(429);
    ask(&password(VIEWER)).await.expect(200);
    time.pass(4);
    assert_eq!(d.all_audited().len(), 1, "one sign-in");
    a.delete("/api/v1/users/wall").by(ADMIN).await.expect(200);
    ask(&password(VIEWER)).await.expect(401);
}

/// Who signs in is in the audit log, but a script that does so for each request does not fill the disk.
#[tokio::test]
async fn a_sign_in_is_audited_once_an_hour_for_an_account_and_an_address() {
    let (a, time, d) = by_the_clock();
    let sign_in = |from: &str| a.login(VIEWER, &password(VIEWER)).header("X-OpenTag-Client", "ui").from(from);
    for _ in 0..3 {
        sign_in("192.0.2.7").await.expect(200);
        a.get("/channels").basic(VIEWER, &password(VIEWER)).from("192.0.2.7").await.expect(200);
    }
    let entries = d.all_audited();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(
        (&entry["action"], &entry["who"], &entry["role"]),
        (&json!("session.login"), &json!("wall"), &json!("viewer"))
    );
    assert_eq!((&entry["via"], &entry["target"]), (&json!("ui"), &json!("wall")));
    assert_eq!(entry["detail"], json!({"how": "login", "client": "192.0.2.7"}));
    sign_in("192.0.2.8").await.expect(200);
    a.login(VIEWER, "wrong").await.expect(401);
    assert_eq!(d.all_audited().len(), 2, "a wrong one is for the log of the engine");
    time.pass(3600);
    a.get("/channels").basic(VIEWER, &password(VIEWER)).from("192.0.2.7").await.expect(200);
    assert_eq!(d.all_audited()[2]["detail"], json!({"how": "basic", "client": "192.0.2.7"}));
}

/// The person may be needed to repair the disk.
#[tokio::test]
async fn a_sign_in_works_without_an_audit_log() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    // a folder is where the file should be
    std::fs::create_dir(d.join("audit.jsonl")).unwrap();
    let a = Api::of(Arc::new(Engine::default()), &d);
    a.login(ADMIN, &password(ADMIN)).await.expect(200);
    a.get("/channels").basic(ADMIN, &password(ADMIN)).await.expect(200);
    // but a change of the accounts that cannot be recorded is not made
    let own = json!({"current": password(ADMIN), "new": "my own long one"});
    assert_eq!(a.put(OWN).by(ADMIN).json(own).await.expect(503)["reason"], "not_recorded");
    a.login(ADMIN, &password(ADMIN)).await.expect(200);
}

/// Accounts of the command line only: everybody still has the password they choose.
#[tokio::test]
async fn an_account_that_signs_in_first_at_the_command_line_file_is_found_by_the_running_api() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let auth = people_in(&d);
    let a = Api::with(Arc::new(Engine::default()), auth.clone(), &d);
    add(&accounts_in(&d), "ben", Role::Viewer);
    a.login("ben", &password("ben")).await.expect(401);
    auth.refresh(&opentag_core::config::audit::AuditLog::new(None));
    a.login("ben", &password("ben")).await.expect(200);
}
