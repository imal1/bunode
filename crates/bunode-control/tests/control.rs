use bunode_control::Server;
use bunode_core::{Listener, Supervisor, SupervisorOptions};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::Arc};
use tempfile::TempDir;

struct Quiet;
impl Listener for Quiet {
    fn state_changed(&self) {}
}

fn supervisor(dir: &Path) -> Arc<Supervisor> {
    let mut options = SupervisorOptions::new(dir, "/unused");
    options.login_shell = None;
    Arc::new(Supervisor::new(options, Arc::new(Quiet)))
}

fn cli(dir: &Path, cwd: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_bunode"))
        .env("BUNODE_CONTROL_DIR", dir)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"))
}

#[test]
fn projects_queries_the_running_supervisor() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let core = supervisor(dir.path());
    let socket = dir.path().join("control");
    let _server = Server::bind(&socket, core.clone()).unwrap();
    assert_eq!(
        cli(&socket, dir.path(), &["projects"]),
        json!({"projects":[]})
    );
    core.add_project(dir.path()).unwrap();
    let listed = cli(&socket, dir.path(), &["projects"]);
    assert_eq!(
        listed["projects"][0]["path"],
        dir.path().canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn scopes_service_queries_to_the_registered_project() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let core = supervisor(dir.path());
    let socket = dir.path().join("control");
    let _server = Server::bind(&socket, core.clone()).unwrap();
    let repo = dir.path().join("repo");
    let sub = repo.join("packages/ui");
    std::fs::create_dir_all(&sub).unwrap();
    core.add_project(&repo).unwrap();
    let id = core.snapshot().projects[0].id;
    core.add_service(
        id,
        bunode_core::NewService {
            name: "web".into(),
            command: "node server.js".into(),
            folder: None,
        },
    )
    .unwrap();
    assert_eq!(
        cli(&socket, &sub, &["status", "web"])["service"]["status"],
        "stopped"
    );
    assert_eq!(
        cli(&socket, dir.path(), &["services"])["error"]["code"],
        "project_required"
    );
    assert_eq!(
        cli(&socket, dir.path(), &["services", "--project", "repo"])["services"][0]["ports"],
        json!([])
    );
}

#[test]
fn logs_select_the_latest_run_even_after_the_app_reopens() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    {
        let core = supervisor(dir.path());
        core.add_project(dir.path()).unwrap();
        let project = core.snapshot().projects.remove(0);
        core.add_service(
            project.id,
            bunode_core::NewService {
                name: "broken".into(),
                command: "/no-such-bunode-program".into(),
                folder: None,
            },
        )
        .unwrap();
        let _server = Server::bind(&socket, core.clone()).unwrap();
        assert_eq!(
            cli(&socket, dir.path(), &["logs", "broken"])["lines"],
            json!([])
        );
        cli(&socket, dir.path(), &["start", "broken"]);
        cli(&socket, dir.path(), &["start", "broken"]);
        let lines = cli(&socket, dir.path(), &["logs", "broken"]);
        assert_eq!(lines["run"], 2);
        assert!(lines["lines"][0].as_str().unwrap().contains("Run #2"));
    }
    let _server = Server::bind(&socket, supervisor(dir.path())).unwrap();
    assert_eq!(
        cli(&socket, dir.path(), &["logs", "broken", "--lines", "1"])["lines"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn actions_report_a_failed_run_and_leave_a_conflicting_listener_alone() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    let core = supervisor(dir.path());
    core.add_project(dir.path()).unwrap();
    let project = core.snapshot().projects.remove(0);
    let command = "/no-such-bunode-program".to_owned();
    let s = core
        .add_service(
            project.id,
            bunode_core::NewService {
                name: "broken".into(),
                command: command.clone(),
                folder: None,
            },
        )
        .unwrap();
    let _server = Server::bind(&socket, core.clone()).unwrap();
    let started = cli(&socket, dir.path(), &["start", "broken"]);
    assert_eq!(started["service"]["status"], "failed");
    assert_eq!(started["service"]["run"], 1);
    assert!(!started["lines"].as_array().unwrap().is_empty());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    core.update_service(
        s.id,
        bunode_core::ServiceEdit {
            command,
            port: Some(port),
            folder: None,
            run_through_shell: false,
        },
    )
    .unwrap();
    for action in ["start", "restart"] {
        let reply = cli(&socket, dir.path(), &[action, "broken"]);
        assert_eq!(reply["error"]["code"], "port_conflict");
        assert_eq!(reply["error"]["port"], port);
        assert_eq!(core.snapshot().projects[0].services[0].run_number, Some(1));
    }
}

#[test]
fn mcp_client_discovers_tools_and_selects_an_explicit_project() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    let core = supervisor(dir.path());
    core.add_project(dir.path()).unwrap();
    let _server = Server::bind(&socket, core).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bunode"))
        .arg("mcp")
        .env("BUNODE_CONTROL_DIR", &socket)
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for (id, method, params) in [
        (
            Some(1),
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        ),
        (None, "notifications/initialized", json!({})),
        (Some(2), "tools/list", json!({})),
        (
            Some(3),
            "tools/call",
            json!({"name":"projects","arguments":{}}),
        ),
        (
            Some(4),
            "tools/call",
            json!({"name":"services","arguments":{}}),
        ),
        (
            Some(5),
            "tools/call",
            json!({"name":"services","arguments":{"project":dir.path().canonicalize().unwrap()}}),
        ),
    ] {
        let mut rpc = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(id) = id {
            rpc["id"] = id.into();
        }
        writeln!(input, "{rpc}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 7);
    assert_eq!(
        replies[2]["result"]["structuredContent"]["projects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(replies[3]["error"].is_object() || replies[3]["result"]["isError"] == true);
    assert_eq!(
        replies[4]["result"]["structuredContent"]["services"],
        json!([])
    );
}

#[test]
fn cold_connection_launches_once_and_waits_until_ready() {
    use bunode_control::{Action, Request, connect_or_launch, send};
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    let core = supervisor(dir.path());
    let mut start = None;
    let stream = connect_or_launch(&socket, || {
        let socket = socket.clone();
        start = Some(std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            Server::bind(&socket, core).unwrap()
        }));
        Ok(())
    })
    .unwrap();
    let _server = start.unwrap().join().unwrap();
    let projects = Request {
        cwd: None,
        action: Action::Projects,
    };
    assert_eq!(send(stream, &projects).unwrap(), json!({"projects":[]}));
    let reused = connect_or_launch(&socket, || panic!("already running")).unwrap();
    assert_eq!(send(reused, &projects).unwrap(), json!({"projects":[]}));
}
