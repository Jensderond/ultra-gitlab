//! The action queue: real commands, SQLite and sync engine against a stub GitLab.
//!
//! No reference model. Once nothing is left to send, GitLab must agree with
//! what the app shows. An action that failed may only be retried as long as
//! nothing newer replaced it, and a comment that was just posted can be edited
//! and deleted like any other.
//!
//! Out of reach here: commands issued while a request is in flight, and
//! fetching comments back. Those have unit tests in `commands/comments.rs` and
//! `sync_engine.rs`.
//!
//! macOS only, like the app: `tear test src-tauri/tear/Cargo.toml --runs 50`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::Manager;
use tear_host::{serve_tests, Choice, Failure, Host, HostCtx, Hosts, Test, TestInfo, World};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use ultra_gitlab_lib::commands::{approval, comments};
use ultra_gitlab_lib::db::{self, pool::DbPool};
use ultra_gitlab_lib::services::sync_engine::{SyncConfig, SyncEngine, SyncHandle};
use ultra_gitlab_lib::services::sync_events::EventEmitter;

const NOTE: i64 = 100;

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Action {
    /// GitLab answers every call with a 500 while down.
    Down(bool),
    /// Only the next call fails (a timeout, a 502).
    Blip,
    Resolve(bool),
    Approve(bool),
    /// Edit a comment that is already on GitLab.
    Edit(String),
    /// Add a comment; it stays "local" until the next full sync fetches it back.
    Add,
    /// Edit / delete the newest local comment.
    EditLocal(String),
    DeleteLocal,
    /// The next sync's push.
    Push,
}

#[derive(Debug, Default, Serialize)]
struct GitLab {
    down: bool,
    blip: bool,
    resolved: bool,
    approved: bool,
    /// `(id, body)`
    notes: Vec<(i64, String)>,
    last_note: i64,
    calls: Vec<String>,
}

fn serve_gitlab(server: Arc<tiny_http::Server>, state: Arc<Mutex<GitLab>>) {
    while let Ok(mut req) = server.recv() {
        let mut body = String::new();
        let _ = req.as_reader().read_to_string(&mut body);
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let url = req.url().to_owned();
        let mut g = state.lock().unwrap();
        let tail = url.rsplit('/').next().unwrap_or("").to_owned();
        let mut reply = json!({});
        let status = if std::mem::take(&mut g.blip) || g.down {
            500
        } else {
            match (req.method().as_str(), tail.as_str()) {
                // Like GitLab: approving or unapproving twice is an error.
                ("POST", "approve") if g.approved => 401,
                ("POST", "unapprove") if !g.approved => 404,
                ("POST", "approve" | "unapprove") => {
                    g.approved = tail == "approve";
                    200
                }
                ("GET", "approvals") => {
                    reply = json!({
                        "approved": g.approved, "approvals_required": 0, "approvals_left": 0,
                        "approved_by": [], "user_has_approved": g.approved,
                    });
                    200
                }
                ("PUT", "thread") => {
                    g.resolved = body["resolved"] == true;
                    200
                }
                ("POST", "notes") => {
                    g.last_note += 1;
                    let id = g.last_note;
                    g.notes.push((id, body["body"].as_str().unwrap().to_owned()));
                    reply = json!({
                        "id": id, "body": body["body"],
                        "author": { "id": 1, "username": "me", "name": "me" },
                        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                        "system": false, "resolvable": false,
                    });
                    200
                }
                (method @ ("PUT" | "DELETE"), id) => {
                    let id: i64 = id.parse().unwrap();
                    match g.notes.iter().position(|n| n.0 == id) {
                        Some(i) if method == "PUT" => {
                            g.notes[i].1 = body["body"].as_str().unwrap().to_owned();
                            200
                        }
                        Some(i) => {
                            g.notes.remove(i);
                            204
                        }
                        None => 404,
                    }
                }
                (m, _) => panic!("unexpected {m} {url}"),
            }
        };
        let call = format!("{} {tail} {status}", req.method());
        g.calls.push(call);
        drop(g);
        let _ = req.respond(tiny_http::Response::from_string(reply.to_string()).with_status_code(status));
    }
}

struct Events(UnboundedSender<(String, Value)>);
impl EventEmitter for Events {
    fn emit_json(&self, event: &str, payload: Value) {
        let _ = self.0.send((event.to_owned(), payload));
    }
}

struct App {
    rt: tokio::runtime::Runtime,
    tauri: tauri::App<MockRuntime>,
    pool: DbPool,
    gitlab: Arc<Mutex<GitLab>>,
    server: Arc<tiny_http::Server>,
    events: UnboundedReceiver<(String, Value)>,
    added: usize,
    _dir: tempfile::TempDir,
}

/// Wait for a `sync-progress: complete`.
async fn sync_done(events: &mut UnboundedReceiver<(String, Value)>) {
    while let Some((name, p)) = events.recv().await {
        if name == "sync-progress" && p["phase"] == "complete" {
            return;
        }
    }
}

impl App {
    fn open() -> Self {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr());
        let gitlab = Arc::new(Mutex::new(GitLab {
            notes: vec![(NOTE, "first".into())],
            last_note: NOTE,
            ..Default::default()
        }));
        std::thread::spawn({
            let (server, gitlab) = (server.clone(), gitlab.clone());
            move || serve_gitlab(server, gitlab)
        });
        let (tx, mut events) = unbounded_channel();
        let (pool, handle) = rt.block_on(async {
            let pool = db::initialize(&dir.path().join("t.db")).await.unwrap();
            // Skip the engine's 3s start-up delay. No instance yet, so the
            // initial sync is clean and makes no calls.
            tokio::time::pause();
            let handle = SyncEngine::start_background(pool.clone(), SyncConfig::default(), Arc::new(Events(tx)));
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_millis(3100)).await;
            tokio::time::resume();
            sync_done(&mut events).await;
            for sql in [
                format!("INSERT INTO gitlab_instances (id, url, name, token, created_at, authenticated_username) VALUES (1, '{url}', 'g', 't', 0, 'me')"),
                "INSERT INTO merge_requests (id, instance_id, iid, project_id, title, author_username, source_branch, target_branch, state, web_url, created_at, updated_at, cached_at, user_has_approved)
                 VALUES (1, 1, 1, 1, 't', 'x', 'f', 'm', 'opened', 'u', 0, 0, 0, 0)".to_owned(),
                format!("INSERT INTO comments (id, mr_id, discussion_id, author_username, body, resolved, resolvable, system, created_at, updated_at, cached_at, is_local)
                 VALUES ({NOTE}, 1, 'thread', 'me', 'first', 0, 1, 0, 0, 0, 0, 0)"),
            ] {
                sqlx::query(&sql).execute(&pool).await.unwrap();
            }
            (pool, handle)
        });
        let tauri = mock_builder().build(mock_context(noop_assets())).unwrap();
        tauri.manage(pool.clone());
        tauri.manage(handle);
        App { rt, tauri, pool, gitlab, server, events, added: 0, _dir: dir }
    }

    fn run(&mut self, action: Action) {
        let App { rt, tauri, pool, gitlab, events, added, .. } = self;
        let state = || (tauri.state::<DbPool>(), tauri.state::<SyncHandle>());
        rt.block_on(async {
            let (p, h) = state();
            let local: Option<i64> = sqlx::query_scalar("SELECT min(id) FROM comments WHERE id < 0")
                .fetch_one(&*pool).await.unwrap();
            let local = local.unwrap_or(0);
            match action {
                Action::Down(on) => gitlab.lock().unwrap().down = on,
                Action::Blip => gitlab.lock().unwrap().blip = true,
                Action::Resolve(on) => {
                    let i = json!({ "mrId": 1, "discussionId": "thread", "resolved": on });
                    comments::resolve_discussion(p, h, serde_json::from_value(i).unwrap()).await.unwrap()
                }
                Action::Approve(true) => approval::approve_mr(p, h, 1).await.unwrap(),
                Action::Approve(false) => approval::unapprove_mr(p, h, 1).await.unwrap(),
                Action::Edit(body) => {
                    let i = json!({ "mrId": 1, "commentId": NOTE, "body": body });
                    comments::edit_comment(p, h, serde_json::from_value(i).unwrap()).await.unwrap()
                }
                Action::Add => {
                    *added += 1;
                    let i = json!({ "mrId": 1, "body": format!("new{added}") });
                    comments::add_comment(p, h, serde_json::from_value(i).unwrap()).await.unwrap();
                }
                Action::EditLocal(body) => {
                    let i = json!({ "mrId": 1, "commentId": local, "body": body });
                    comments::edit_comment(p, h, serde_json::from_value(i).unwrap()).await.unwrap()
                }
                Action::DeleteLocal => {
                    let i = json!({ "mrId": 1, "commentId": local });
                    comments::delete_comment(p, h, serde_json::from_value(i).unwrap()).await.unwrap()
                }
                Action::Push => {
                    h.flush_comments().await.unwrap();
                    h.flush_approvals().await.unwrap();
                }
            }
            // Barrier: commands run in order, and a sync inside the cooldown is
            // answered without any network, so this returns once flushes are done.
            while events.try_recv().is_ok() {}
            tauri.state::<SyncHandle>().trigger_sync().await.unwrap();
            sync_done(events).await;
        });
    }

    fn snap(&self) -> Snap {
        self.rt.block_on(async {
            let queue: Vec<(String, String)> =
                sqlx::query_as("SELECT action_type, status FROM sync_queue WHERE status NOT IN ('synced', 'discarded') ORDER BY id")
                    .fetch_all(&self.pool).await.unwrap();
            let shown: Vec<(String, bool)> =
                sqlx::query_as("SELECT body, resolved FROM comments ORDER BY body").fetch_all(&self.pool).await.unwrap();
            let approved: bool =
                sqlx::query_scalar("SELECT user_has_approved FROM merge_requests").fetch_one(&self.pool).await.unwrap();
            let locals: i64 =
                sqlx::query_scalar("SELECT count(*) FROM comments WHERE id < 0").fetch_one(&self.pool).await.unwrap();
            let resolved: bool = sqlx::query_scalar("SELECT resolved FROM comments WHERE id = ?")
                .bind(NOTE).fetch_one(&self.pool).await.unwrap();
            let g = self.gitlab.lock().unwrap();
            let mut notes: Vec<String> = g.notes.iter().map(|n| n.1.clone()).collect();
            notes.sort();
            Snap {
                queue,
                locals,
                app: json!({ "comments": shown.into_iter().map(|c| c.0).collect::<Vec<_>>(), "resolved": resolved, "approved": approved }),
                gitlab: json!({ "comments": notes, "resolved": g.resolved, "approved": g.approved }),
                calls: g.calls.clone(),
            }
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Snap {
    /// What may still be sent.
    queue: Vec<(String, String)>,
    locals: i64,
    app: Value,
    gitlab: Value,
    calls: Vec<String>,
}

/// `spaced`: at least 2 seconds pass between actions (queue timestamps are in seconds).
struct Backend {
    spaced: bool,
}
impl Host for Backend {
    type App = App;
    type Action = Action;
    type Reply = Value;
    type Snap = Snap;
    fn open(&self, _: &HostCtx) -> Result<App, Failure> {
        Ok(App::open())
    }
    fn act(&self, app: &mut App, action: Action, _: &HostCtx) -> Result<Value, Failure> {
        let before = app.gitlab.lock().unwrap().calls.len();
        if self.spaced {
            let age = "UPDATE sync_queue SET created_at = created_at - 2";
            app.rt.block_on(sqlx::query(age).execute(&app.pool)).unwrap();
        }
        app.run(action);
        // What reached GitLab, for the failure report.
        Ok(json!(app.gitlab.lock().unwrap().calls[before..]))
    }
    fn observe(&self, app: &App, _: &HostCtx) -> Option<Snap> {
        Some(app.snap())
    }
    fn close(&self, app: App, _: &HostCtx) {
        app.server.unblock();
    }
}

/// `locals`: also edit and delete comments that haven't been fetched back yet.
struct Queue {
    id: &'static str,
    locals: bool,
    spaced: bool,
}
impl Test for Queue {
    type State = ();
    type Action = Action;
    fn info(&self) -> TestInfo {
        TestInfo {
            id: self.id.into(),
            description: None,
            max_steps: Some(10),
            bug: None,
            services: None,
            hosts: vec!["app".into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
            cover: None,
        }
    }
    fn hosts(&self) -> Hosts {
        Hosts::new().host("app", Backend { spaced: self.spaced })
    }
    fn state(&self) {}
    fn choices(&self, w: &World<'_, ()>) -> Vec<Choice<Action>> {
        let snap: Snap = serde_json::from_value(w.snapshot("app").unwrap().clone()).unwrap();
        let x = Choice::exact;
        let mut out = vec![x(Action::Blip).weight(3), x(Action::Push).weight(2)];
        if !self.spaced {
            out.extend([x(Action::Down(true)), x(Action::Down(false)).weight(2)]);
        }
        if self.locals {
            out.push(x(Action::Add).weight(2));
            if snap.locals > 0 {
                out.extend(["x", "y"].map(|body| x(Action::EditLocal(body.into()))));
                out.push(x(Action::DeleteLocal));
            }
        } else {
            out.extend([true, false].map(|on| x(Action::Resolve(on)).weight(2)));
            out.extend([true, false].map(|on| x(Action::Approve(on))));
            out.extend(["a", "b"].map(|body| x(Action::Edit(body.into()))));
        }
        out
    }
    fn act(&self, w: &mut World<'_, ()>, action: Action) -> Result<(), Failure> {
        w.send("app", action);
        Ok(())
    }
    fn check(&self, w: &World<'_, ()>) -> Result<(), Failure> {
        let snap: Snap = serde_json::from_value(w.snapshot("app").unwrap().clone()).unwrap();
        if !snap.queue.is_empty() {
            return Ok(());
        }
        for field in ["comments", "resolved", "approved"] {
            if snap.app[field] != snap.gitlab[field] {
                return Err(Failure::mismatch(
                    format!("gitlab-agrees-on-{field}"),
                    &snap.app[field],
                    &snap.gitlab[field],
                ));
            }
        }
        Ok(())
    }
}

fn main() {
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = vec![
        // Everything within a second or so: queue timestamps are whole seconds.
        Box::new(Queue { id: "queue-same-second", locals: false, spaced: false }),
        Box::new(Queue { id: "queue-spaced", locals: false, spaced: true }),
        Box::new(Queue { id: "local-comments", locals: true, spaced: true }),
    ];
    if let Err(err) = serve_tests(tests) {
        eprintln!("tear host: {err}");
        std::process::exit(1);
    }
}
