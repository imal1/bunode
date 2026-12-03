use bunode_core::{ProjectState, ServiceState, Supervisor};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Args)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// Registered project name or absolute directory. Defaults to the enclosing project in the CLI.
    #[arg(long)]
    pub project: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Args)]
pub struct Target {
    #[command(flatten)]
    #[serde(flatten)]
    pub scope: Scope,
    /// Service name, display name or id:NUMBER from the service list.
    pub service: String,
}

#[derive(Debug, Serialize, Deserialize, Subcommand)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Action {
    /// List registered projects, including their directory paths.
    Projects,
    /// List services belonging to one project.
    Services(Scope),
    /// Read a service's actual state and listening ports.
    Status(Target),
    /// Start the service and observe its Run for up to five seconds.
    Start(Target),
    /// Stop the service and wait for its Run to end.
    Stop(Target),
    /// Stop the old Run completely and observe the new Run.
    Restart(Target),
    /// Read the last lines of the current or most recent run.
    Logs {
        #[command(flatten)]
        #[serde(flatten)]
        target: Target,
        #[arg(long, default_value_t = 50)]
        #[serde(default = "default_lines")]
        lines: usize,
    },
}

fn default_lines() -> usize {
    50
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    /// Older helpers sent a working directory only for CLI requests.
    #[serde(default)]
    pub mcp: Option<bool>,
    pub cwd: Option<PathBuf>,
    pub action: Action,
}

pub fn failure(code: &str, message: impl ToString) -> Value {
    json!({"error":{"code":code,"message":message.to_string()}})
}

fn project(p: &ProjectState) -> Value {
    json!({"id":p.id,"name":p.name,"path":p.path})
}

fn service(s: &ServiceState) -> Value {
    json!({"id":s.id, "project_id":s.project_id, "name":s.name, "folder":s.folder, "display_name":s.display_name,
        "status":s.status, "ports":s.live_ports, "run":s.run_number,
        "ended_by":s.ended_by, "exit":s.last_exit.as_ref().map(ToString::to_string)})
}

fn select_project<'a>(
    projects: &'a [ProjectState],
    scope: &Scope,
    cwd: Option<&Path>,
) -> Result<&'a ProjectState, Value> {
    let Some(selector) = &scope.project else {
        return cwd
            .and_then(|cwd| {
                projects
                    .iter()
                    .filter(|p| cwd.starts_with(&p.path))
                    .max_by_key(|p| p.path.len())
            })
            .ok_or_else(|| {
                failure(
                    "project_required",
                    "Specify a registered project name or directory.",
                )
            });
    };
    let path = Path::new(selector);
    if path.is_absolute() {
        let resolved = path.canonicalize().ok();
        if let Some(p) = projects
            .iter()
            .find(|p| p.path == *selector || resolved.as_deref() == Some(Path::new(&p.path)))
        {
            return Ok(p);
        }
    }
    let matches: Vec<_> = projects.iter().filter(|p| p.name == *selector).collect();
    match matches.as_slice() {
        [p] => Ok(*p),
        [] => Err(failure(
            "unknown_project",
            "No matching registered project.",
        )),
        _ => Err(
            json!({"error":{"code":"ambiguous_project","message":"Select a project by its directory.",
            "candidates":matches.into_iter().map(project).collect::<Vec<_>>()}}),
        ),
    }
}

fn select_service<'a>(
    project: &'a ProjectState,
    selector: &str,
) -> Result<&'a ServiceState, Value> {
    let id = selector
        .strip_prefix("id:")
        .and_then(|id| id.parse::<u64>().ok());
    let matches: Vec<_> = project
        .services
        .iter()
        .filter(|s| match id {
            Some(id) => s.id == id,
            None => s.name == selector || s.display_name == selector,
        })
        .collect();
    match matches.as_slice() {
        [s] => Ok(*s),
        [] => Err(failure(
            "unknown_service",
            "No matching service in this project.",
        )),
        _ => Err(
            json!({"error":{"code":"ambiguous_service","message":"Select a service with id:NUMBER.",
            "candidates":matches.into_iter().map(service).collect::<Vec<_>>()}}),
        ),
    }
}

pub(crate) fn execute(core: &Supervisor, request: Request) -> Value {
    dispatch(core, request).unwrap_or_else(|e| e)
}

fn dispatch(core: &Supervisor, request: Request) -> Result<Value, Value> {
    let snapshot = core.snapshot();
    if request.mcp.unwrap_or(request.cwd.is_none()) && !snapshot.settings.mcp_enabled {
        return Err(failure(
            "mcp_disabled",
            "MCP is turned off in Bunode Settings.",
        ));
    }
    let scope = match &request.action {
        Action::Projects => {
            return Ok(
                json!({"projects":snapshot.projects.iter().map(project).collect::<Vec<_>>()}),
            );
        }
        Action::Services(scope) => scope,
        Action::Start(target)
        | Action::Stop(target)
        | Action::Restart(target)
        | Action::Status(target)
        | Action::Logs { target, .. } => &target.scope,
    };
    let p = select_project(&snapshot.projects, scope, request.cwd.as_deref())?;
    match request.action {
        Action::Services(_) => Ok(
            json!({"project":project(p),"services":p.services.iter().map(service).collect::<Vec<_>>()}),
        ),
        Action::Status(target) => {
            Ok(json!({"service":service(select_service(p,&target.service)?)}))
        }
        Action::Start(ref target) | Action::Stop(ref target) | Action::Restart(ref target) => {
            let id = select_service(p, &target.service)?.id;
            control_run(core, id, &request.action)
        }
        Action::Logs { target, lines } => {
            let s = select_service(p, &target.service)?;
            logs(core, s.id, None, lines)
        }
        Action::Projects => unreachable!(),
    }
}

fn logs(
    core: &Supervisor,
    service_id: u64,
    number: Option<u64>,
    count: usize,
) -> Result<Value, Value> {
    let (run, files) = core.run_log_files(service_id, number);
    let lines = crate::tail::read(&files, count).map_err(|e| failure("log_unavailable", e))?;
    Ok(json!({"service_id":service_id,"run":run,"lines":lines}))
}

fn control_run(core: &Supervisor, id: u64, action: &Action) -> Result<Value, Value> {
    use bunode_core::{FORCE_STOP_CHOICES, supervisor::RunStart};
    use std::time::{Duration, Instant};

    if !core.wait_for_startup(Duration::from_secs(15)) {
        return Err(failure(
            "app_starting",
            "Bunode is still preparing its services. Retry shortly.",
        ));
    }
    let stopping = matches!(action, Action::Stop(_));
    // A live Run keeps the timeout it was launched with even if Settings changes.
    let stop_wait = Duration::from_secs(u64::from(*FORCE_STOP_CHOICES.last().unwrap()) + 5);
    let control_error = |e| failure("control_failed", e);
    let outcome = match action {
        Action::Start(_) => Some(core.start_run(id).map_err(control_error)?),
        Action::Restart(_) => {
            let pending = core.restart_with_outcome(id).map_err(control_error)?;
            Some(
                pending
                    .recv_timeout(stop_wait)
                    .map_err(|e| failure("restart_incomplete", e))?
                    .map_err(|e| failure("control_failed", e))?,
            )
        }
        Action::Stop(_) => core.stop_run(id).map(RunStart::Run),
        _ => unreachable!(),
    };
    let number = match outcome {
        Some(RunStart::Run(number)) => Some(number),
        None => None,
        Some(RunStart::Conflict(conflict)) => {
            return Err(json!({"error":{
            "code":"port_conflict", "message":"Service port is in use.",
            "port":conflict.port, "owner":conflict.owner}}));
        }
    };
    let deadline = Instant::now()
        + if stopping {
            stop_wait
        } else {
            Duration::from_secs(5)
        };
    loop {
        let s = core
            .service_state(id)
            .ok_or_else(|| failure("unknown_service", "Service was removed."))?;
        if s.run_number != number {
            return Err(
                json!({"error":{"code":"run_replaced","message":"Another operation started a newer Run."},
                "service_id":id,"run":number,"current_run":s.run_number}),
            );
        }
        if !s.status.is_live()
            || (!stopping && !s.live_ports.is_empty())
            || Instant::now() >= deadline
        {
            let mut result = json!({"service":service(&s)});
            if !stopping && !s.status.is_live() && s.run_number.is_some() {
                match logs(core, id, s.run_number, 50) {
                    Ok(mut logs) => result["lines"] = logs["lines"].take(),
                    Err(mut problem) => result["log_error"] = problem["error"].take(),
                }
                if matches!(
                    s.status,
                    bunode_core::RunStatus::Failed | bunode_core::RunStatus::Crashed
                ) {
                    result["error"] = failure(
                        "run_failed",
                        s.last_exit
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "Run failed".into()),
                    )["error"]
                        .take();
                }
            }
            if stopping && s.status.is_live() {
                result["error"] = failure("stop_incomplete", "The Run has not finished stopping.")
                    ["error"]
                    .take();
            }
            return Ok(result);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
