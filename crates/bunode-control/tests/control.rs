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
    assert_eq!(started["error"]["code"], "run_failed");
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
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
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
        (Some(6), "server/discover", json!({"_meta":meta})),
        (
            Some(7),
            "tools/call",
            json!({"_meta":meta,"name":"projects","arguments":{}}),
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
    assert_eq!(replies.len(), 7);
    assert_eq!(replies[5]["result"]["resultType"], "complete");
    assert_eq!(replies[5]["result"]["supportedVersions"][0], "2026-07-28");
    assert_eq!(
        replies[6]["result"]["structuredContent"],
        replies[2]["result"]["structuredContent"]
    );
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
        mcp: Some(false),
        cwd: None,
        action: Action::Projects,
    };
    assert_eq!(send(stream, &projects).unwrap(), json!({"projects":[]}));
    let reused = connect_or_launch(&socket, || panic!("already running")).unwrap();
    assert_eq!(send(reused, &projects).unwrap(), json!({"projects":[]}));
}

#[test]
fn cold_stop_cannot_be_overtaken_by_start_with_bunode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    {
        let core = supervisor(dir.path());
        core.add_project(dir.path()).unwrap();
        let id = core.snapshot().projects[0].id;
        let service = core
            .add_service(
                id,
                bunode_core::NewService {
                    name: "auto".into(),
                    command: "/no-such-bunode-program".into(),
                    folder: None,
                },
            )
            .unwrap();
        core.set_start_with_bunode(service.id, true).unwrap();
    }
    let shell = dir.path().join("slow-shell");
    std::fs::write(&shell, "#!/bin/sh\nsleep 0.3\neval \"$4\"\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut options = SupervisorOptions::new(dir.path(), "/unused");
    options.login_shell = Some(shell);
    let core = Arc::new(Supervisor::new(options, Arc::new(Quiet)));
    let _server = Server::bind(&socket, core).unwrap();
    assert_eq!(
        cli(&socket, dir.path(), &["stop", "auto"])["service"]["run"],
        1
    );
}

/// Exercise Launch Services without opening a development build of Bunode or
/// touching the user's data. The fixture app hosts the real control server.
#[cfg(target_os = "macos")]
#[test]
fn launch_services_connects_to_the_app_that_shipped_the_helper() {
    use bunode_control::{Action, Request, connect_or_launch, open_host, send};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    if let Some(dir) = std::env::var_os("BUNODE_TEST_LAUNCHED_HOST") {
        let dir = Path::new(&dir);
        let core = supervisor(&dir.join("data"));
        core.add_project(dir).unwrap();
        let _server = Server::bind(&dir.join("control"), core).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while dir.exists() && !dir.join("done").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        return;
    }

    let dir = TempDir::new_in("/tmp").unwrap();
    let contents = dir.path().join("ControlFixture.app/Contents");
    let macos = contents.join("MacOS");
    let helpers = contents.join("Helpers");
    fs::create_dir_all(&macos).unwrap();
    fs::create_dir(&helpers).unwrap();
    let helper = helpers.join("bunode");
    fs::copy(env!("CARGO_BIN_EXE_bunode"), &helper).unwrap();
    fs::copy(std::env::current_exe().unwrap(), macos.join("host-tests")).unwrap();
    fs::write(
        contents.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.github.imal1.bunode-test-{}</string>
<key>CFBundleExecutable</key><string>fixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSBackgroundOnly</key><true/>
</dict></plist>"#,
            std::process::id()
        ),
    )
    .unwrap();
    let executable = macos.join("fixture");
    fs::write(
        &executable,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
BUNODE_TEST_LAUNCHED_HOST=$(cd ../../.. && pwd)
export BUNODE_TEST_LAUNCHED_HOST
exec ./host-tests --exact launch_services_connects_to_the_app_that_shipped_the_helper
"#,
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();

    let socket = dir.path().join("control");
    let stream = connect_or_launch(&socket, || open_host(&helper)).unwrap();
    let reply = send(
        stream,
        &Request {
            mcp: Some(false),
            cwd: None,
            action: Action::Projects,
        },
    )
    .unwrap();
    assert_eq!(
        reply["projects"][0]["path"],
        dir.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(cli(&socket, dir.path(), &["projects"]), reply);
    fs::write(dir.path().join("done"), "").unwrap();
}

#[test]
fn ambiguous_names_return_actionable_candidates_without_starting_a_run() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let core = supervisor(dir.path());
    let socket = dir.path().join("control");
    let _server = Server::bind(&socket, core.clone()).unwrap();
    for parent in ["one", "two"] {
        let root = dir.path().join(parent).join("shop");
        for folder in ["apps/web", "packages/web"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let bunode_core::AddProjectOutcome::Added { project } = core.add_project(&root).unwrap()
        else {
            unreachable!()
        };
        for folder in ["apps/web", "packages/web"] {
            core.add_service(
                project.id,
                bunode_core::NewService {
                    name: "dev".into(),
                    command: "node server.js".into(),
                    folder: Some(folder.into()),
                },
            )
            .unwrap();
        }
    }
    let projects = cli(&socket, dir.path(), &["start", "dev", "--project", "shop"]);
    assert_eq!(projects["error"]["code"], "ambiguous_project");
    let root = dir.path().join("one/shop");
    let services = cli(
        &socket,
        dir.path(),
        &["start", "dev", "--project", root.to_str().unwrap()],
    );
    assert_eq!(services["error"]["code"], "ambiguous_service");
    let choices = services["error"]["candidates"].as_array().unwrap();
    assert_eq!(choices[0]["folder"], "apps/web");
    assert_eq!(choices[1]["folder"], "packages/web");
    assert!(
        core.snapshot()
            .projects
            .iter()
            .flat_map(|p| &p.services)
            .all(|s| s.run_number.is_none())
    );
}

#[test]
fn mcp_switch_only_gates_mcp_calls() {
    use bunode_control::{Action, Request, connect_or_launch, send};
    let dir = TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("control");
    let core = supervisor(dir.path());
    let _server = Server::bind(&socket, core.clone()).unwrap();
    let request = || {
        let stream = connect_or_launch(&socket, || panic!("already running")).unwrap();
        send(
            stream,
            &Request {
                action: Action::Projects,
                cwd: None,
                mcp: Some(true),
            },
        )
        .unwrap()
    };
    assert!(request()["projects"].is_array());
    core.set_mcp_enabled(false).unwrap();
    assert_eq!(request()["error"]["code"], "mcp_disabled");
    assert!(cli(&socket, dir.path(), &["projects"])["projects"].is_array());
    core.set_mcp_enabled(true).unwrap();
    assert!(request()["projects"].is_array());
}
