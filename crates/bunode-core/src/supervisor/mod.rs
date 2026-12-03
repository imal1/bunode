//! The Supervisor owns Bunode's true state: the configuration and every
//! Run. The UI sends it commands, which return at once, and renders its
//! snapshots; it is told about changes through a single coalesced listener.

mod run;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc as async_mpsc;

use crate::agent::{AgentServer, LaunchFiles};
use crate::diagnostics::Diagnostics;
use crate::discovery::{DiscoveredProcess, Ours, Scanner};
use crate::env;
use crate::error::{Error, Result};
use crate::launch;
use crate::leftovers::{self, RunRecord, RunRecords};
use crate::logfile::{Limits, LogFiles, RunLogWriter};
use crate::logs::LogStream;
use crate::model::{Config, ListLayout, PackageManager, Project, ProjectId, Service, ServiceId};
use crate::package::{self, Detection};
use crate::snapshot::{
    AddProjectOutcome, AgentServerState, ConfigIssue, EnvironmentProblem, EnvironmentState,
    NewService, PortConflict, PortConflictOwner, ProjectScripts, ProjectState, RunEnd, RunNote,
    RunStatus, ScriptGroup, ScriptOption, ServiceEdit, ServiceState, SettingsState, Snapshot,
    StartOutcome, Tool, ToolState,
};
use crate::store::ConfigStore;

use run::{Control, Outcome};

/// Changes are reported at most this often (requirements §2.2).
const COALESCE: Duration = Duration::from_millis(100);

/// How often other Node and Bun processes are looked for.
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(3);

/// The choices of Advanced › Force stop after, in seconds.
pub const FORCE_STOP_CHOICES: [u32; 4] = [3, 5, 10, 30];

/// Service names are 1–40 characters (design-handoff §6.2).
pub const MAX_SERVICE_NAME_LENGTH: usize = 40;

/// Told when the state changed. It then asks for a `snapshot()`. Calls come
/// from a background thread, at most once per 100 ms.
pub trait Listener: Send + Sync {
    fn state_changed(&self);
}

pub struct SupervisorOptions {
    /// Where `config.json` lives, normally `~/Library/Application Support/Bunode`.
    pub data_dir: PathBuf,
    /// The `bunode-runner` executable, normally inside the app bundle.
    pub runner_path: PathBuf,
    /// The login shell whose environment Runs get; the account's by default.
    /// `None` keeps Bunode's own environment (tests).
    pub login_shell: Option<PathBuf>,
    /// How long the login shell gets to print its environment.
    pub environment_timeout: Duration,
    /// Where Run logs are written; `<data_dir>/Logs` by default.
    pub logs_dir: PathBuf,
    pub log_limits: Limits,
    /// Where the Supervisor and the runners write their diagnostics,
    /// normally `~/Library/Logs/Bunode`; `None` writes none.
    pub diagnostics_dir: Option<PathBuf>,
}

impl SupervisorOptions {
    pub fn new(data_dir: impl Into<PathBuf>, runner_path: impl Into<PathBuf>) -> SupervisorOptions {
        let data_dir = data_dir.into();
        SupervisorOptions {
            logs_dir: data_dir.join("Logs"),
            data_dir,
            runner_path: runner_path.into(),
            login_shell: Some(env::default_shell()),
            environment_timeout: Duration::from_secs(10),
            log_limits: Limits::default(),
            diagnostics_dir: None,
        }
    }
}

pub struct Supervisor {
    startup: tokio::sync::watch::Receiver<bool>,
    shared: Arc<Shared>,
    runtime: tokio::runtime::Runtime,
}

/// What the Supervisor's background tasks share with it.
pub(crate) struct Shared {
    store: ConfigStore,
    state: Mutex<State>,
    notifier: Notifier,
    runner_path: PathBuf,
    login_shell: Option<PathBuf>,
    environment_timeout: Duration,
    log_files: LogFiles,
    /// The processes of every live Run, on disk for the next launch.
    records: Mutex<RunRecords>,
    diagnostics: Diagnostics,
    /// The runners' diagnostics file.
    runner_diagnostics: Option<PathBuf>,
    /// Where Runs' tasks run.
    runtime: tokio::runtime::Handle,
    /// Wakes the discovery scan before its interval is up.
    rescan: tokio::sync::Notify,
    /// Held while creating a lifeline and spawning a runner, so that no
    /// other spawn can inherit the lifeline before it is close-on-exec.
    spawn_lock: Mutex<()>,
}

struct State {
    config: Config,
    detections: HashMap<ProjectId, Detection>,
    config_issue: Option<ConfigIssue>,
    /// The current or last Run of each Service that has had one.
    runs: HashMap<ServiceId, RunEntry>,
    /// The environment new Runs start from.
    base_env: Vec<(OsString, OsString)>,
    environment: EnvironmentInfo,
    /// `Use :N`: the `PORT` of a Service's next Run only.
    port_overrides: HashMap<ServiceId, u16>,
    /// Services that were to start with Bunode and found their Port taken.
    startup_conflicts: HashMap<ServiceId, PortConflict>,
    /// Projects to remove once their last live Run has ended.
    removing_projects: std::collections::HashSet<ProjectId>,
    /// Node and Bun processes Bunode did not start, from the last scan.
    discovered: Vec<DiscoveredProcess>,
    /// Discovered Processes sent SIGTERM, by PID and start time.
    exiting: std::collections::HashSet<(u32, u64)>,
    /// The Projects' agent launch files; empty while Agent Servers are off.
    launch_files: LaunchFiles,
    /// Agent Servers, from the last scan.
    agent_servers: Vec<AgentServer>,
    /// The PIDs of Agent Servers being stopped.
    stopping_agents: std::collections::HashSet<u32>,
}

struct EnvironmentInfo {
    loaded_at: Option<SystemTime>,
    loading: bool,
    problem: Option<EnvironmentProblem>,
    tools: Vec<ToolState>,
    /// Counts tool lookups so that a slow, older one (one that read the
    /// settings before a Change…) can't overwrite a newer result.
    tools_lookup: u64,
}

/// The Run accepted by a control operation, or the conflict that prevented it.
#[derive(Clone)]
pub enum RunStart {
    Run(u64),
    Conflict(PortConflict),
}

type RestartReply = mpsc::Sender<std::result::Result<RunStart, String>>;

struct RunEntry {
    run_number: u64,
    status: RunStatus,
    pid: Option<u32>,
    stop_requested: bool,
    /// How to reach the Run's task while it is live.
    control: Option<async_mpsc::UnboundedSender<Control>>,
    last_exit: Option<RunNote>,
    /// The Run's log file. Kept after the Run ends, so an export can wait
    /// for the last lines to reach the disk; the next Run replaces it.
    file: Option<RunLogWriter>,
    /// Restart: start a new Run as soon as this one is over.
    restart_after: Option<Vec<RestartReply>>,
    /// Delete the Service as soon as this Run is over.
    delete_after: bool,
    /// The Service's settings changed while this Run was live.
    config_changed: bool,
    /// Stopped because Bunode is quitting.
    quitting: bool,
    ended_by: Option<RunEnd>,
    /// The TCP ports the Run's process group listens on, from the last scan.
    ports: Vec<u16>,
    /// The ports the Run's output announced, first one first.
    announced: Announced,
}

/// Ports a Run's output announced (`http://localhost:9000`), at most a few.
pub(crate) type Announced = Arc<Mutex<Vec<u16>>>;

/// Where a Run's output goes: its file, and the ports it announces.
#[derive(Clone)]
pub(crate) struct RunLog {
    pub(crate) file: RunLogWriter,
    pub(crate) announced: Announced,
}

impl RunLog {
    /// Writes one line; true when it announced a port not seen before.
    pub(crate) fn line(&self, stream: LogStream, text: &str) -> bool {
        self.file.line(now_ms(), stream, text);
        let Some(port) = crate::discovery::announced_port(text) else {
            return false;
        };
        let mut announced = self.announced.lock().unwrap_or_else(|e| e.into_inner());
        let new = announced.len() < 16 && !announced.contains(&port);
        if new {
            announced.push(port);
        }
        new
    }

    pub(crate) fn system(&self, text: &str) {
        self.file.line(now_ms(), LogStream::System, text);
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Supervisor {
    pub fn new(options: SupervisorOptions, listener: Arc<dyn Listener>) -> Supervisor {
        let store = ConfigStore::new(&options.data_dir);
        let (config, issue) = store.load();
        let detections = config
            .projects
            .iter()
            .map(|p| (p.id, package::detect(&p.path)))
            .collect();
        // The Services to start with Bunode are the ones chosen before
        // this launch: one switched on from now on waits for the next.
        let chosen: Vec<ServiceId> = config
            .projects
            .iter()
            .flat_map(|p| &p.services)
            .filter(|s| s.start_with_bunode)
            .map(|s| s.id)
            .collect();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("bunode-supervisor")
            .enable_all()
            .build()
            .expect("start the Supervisor's runtime");
        let diagnostics = Diagnostics::open(options.diagnostics_dir.as_deref(), "supervisor.log");
        diagnostics.log("Supervisor started");
        // Whatever the previous Bunode left running is ended in the
        // background; Runs started from now on get a fresh record file.
        let records = RunRecords::new(&options.data_dir);
        let leftover = records.load();
        records.save();
        let (ready, startup) = tokio::sync::watch::channel(false);
        let supervisor = Supervisor {
            startup,
            shared: Arc::new(Shared {
                store,
                state: Mutex::new(State {
                    config,
                    detections,
                    config_issue: issue,
                    runs: HashMap::new(),
                    // Until the login shell answers, Runs get Bunode's own.
                    base_env: std::env::vars_os().collect(),
                    environment: EnvironmentInfo {
                        loaded_at: None,
                        loading: false,
                        problem: None,
                        tools: Vec::new(),
                        tools_lookup: 0,
                    },
                    port_overrides: HashMap::new(),
                    startup_conflicts: HashMap::new(),
                    removing_projects: Default::default(),
                    discovered: Vec::new(),
                    exiting: Default::default(),
                    launch_files: LaunchFiles::default(),
                    agent_servers: Vec::new(),
                    stopping_agents: Default::default(),
                }),
                notifier: Notifier::new(listener),
                runner_path: options.runner_path,
                login_shell: options.login_shell,
                environment_timeout: options.environment_timeout,
                log_files: LogFiles::new(options.logs_dir, options.log_limits),
                records: Mutex::new(records),
                diagnostics,
                runner_diagnostics: options.diagnostics_dir.map(|d| d.join("runner.log")),
                runtime: runtime.handle().clone(),
                rescan: tokio::sync::Notify::new(),
                spawn_lock: Mutex::new(()),
            }),
            runtime,
        };
        let environment = supervisor.load_environment();
        supervisor.shared.refresh_launch_files(None);
        let shared = supervisor.shared.clone();
        supervisor.runtime.spawn(discover(shared));
        let cleanup = (!leftover.is_empty()).then(|| {
            let shared = supervisor.shared.clone();
            supervisor.runtime.spawn_blocking(move || {
                shared.diagnostics.log(&format!(
                    "Found {} Runs left over from the last launch",
                    leftover.len()
                ));
                for line in leftovers::clean_up(&leftover, Duration::from_secs(3)) {
                    shared.diagnostics.log(&line);
                }
            })
        });
        // Services that start with Bunode wait for both: a leftover Run
        // may still hold their port, and before the login shell answers
        // PATH is the app's own. Both give up after a few seconds.
        let shared = supervisor.shared.clone();
        supervisor.runtime.spawn(async move {
            if let Some(cleanup) = cleanup {
                let _ = cleanup.await;
            }
            if let Some(environment) = environment {
                let _ = environment.await;
            }
            let _ = tokio::task::spawn_blocking(move || shared.start_with_bunode(&chosen)).await;
            ready.send_replace(true);
        });
        supervisor
    }

    // MARK: - Discovered Processes

    /// An external control request can be the very thing that opened Bunode.
    /// Wait until cleanup, the login environment and login-started Services
    /// have settled before changing a Run.
    pub fn wait_for_startup(&self, timeout: Duration) -> bool {
        let mut startup = self.startup.clone();
        if *startup.borrow() {
            return true;
        }
        self.runtime.block_on(async {
            tokio::time::timeout(timeout, startup.wait_for(|ready| *ready))
                .await
                .is_ok_and(|ready| ready.is_ok())
        })
    }

    /// Looks for other Node and Bun processes now, not in a few seconds.
    pub fn rescan(&self) {
        self.shared.rescan.notify_one();
    }

    /// Other processes › Stop…: sends SIGTERM to the top process of a
    /// Discovered Process, if it is still the same process.
    pub fn stop_discovered(&self, pid: u32, start: u64) -> Result<()> {
        if !crate::sys::is_same_process(pid as i32, start) {
            return Err(Error::ProcessExited { pid });
        }
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .map_err(|e| Error::SignalFailed {
            pid,
            reason: e.to_string(),
        })?;
        self.shared
            .diagnostics
            .log(&format!("Sent SIGTERM to Discovered Process {pid}"));
        self.shared.lock().exiting.insert((pid, start));
        self.shared.notifier.notify();
        self.rescan();
        Ok(())
    }

    /// Stops an Agent Server: SIGTERM to its process group, then SIGKILL
    /// after Force stop after. Blocks until the group is gone, or still
    /// there a second after SIGKILL; never call it from Bunode's runtime.
    pub fn stop_agent_server(&self, pid: u32) -> Result<()> {
        let (server, timeout) = {
            let state = self.shared.lock();
            let server = state.agent_servers.iter().find(|s| s.pid == pid).cloned();
            let timeout = u64::from(state.config.settings.force_stop_after_secs);
            (server, Duration::from_secs(timeout))
        };
        let Some(server) = server.filter(|s| crate::sys::is_same_process(pid as i32, s.start))
        else {
            return Err(Error::ProcessExited { pid });
        };
        if !self.shared.lock().stopping_agents.insert(pid) {
            // Already being stopped; that call reports how it went.
            return Ok(());
        }
        self.shared.notifier.notify();
        self.shared.diagnostics.log(&format!(
            "Stopping Agent Server {} (PID {pid})",
            server.name
        ));
        let group = nix::unistd::Pid::from_raw(server.pgid as i32);
        let gone = self.shared.runtime.block_on(run::end_group(group, timeout));
        {
            let mut state = self.shared.lock();
            state.stopping_agents.remove(&pid);
            if gone {
                state.agent_servers.retain(|s| s.pid != pid);
            }
        }
        self.shared.notifier.notify();
        self.rescan();
        if gone {
            Ok(())
        } else {
            self.shared
                .diagnostics
                .log(&format!("Agent Server {} outlived SIGKILL", server.name));
            Err(Error::AgentServerSurvived { name: server.name })
        }
    }

    /// The Force Kill alert: SIGKILL to every process of a Discovered
    /// Process that is still the same process.
    pub fn force_kill_discovered(&self, pid: u32, start: u64) -> Result<()> {
        let process = self
            .shared
            .lock()
            .discovered
            .iter()
            .find(|p| p.pid == pid && p.start == start)
            .cloned();
        let (members, starts) = match process {
            Some(p) => (p.members, p.member_starts),
            None => (vec![pid], vec![start]),
        };
        for (member, member_start) in members.into_iter().zip(starts) {
            if crate::sys::is_same_process(member as i32, member_start) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(member as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        self.shared
            .diagnostics
            .log(&format!("Force killed Discovered Process {pid}"));
        self.rescan();
        Ok(())
    }

    /// Quit: stops every live Run. Returns how many there were; the app
    /// waits for the snapshot to show none before it quits.
    pub fn stop_all(&self) -> usize {
        let mut state = self.shared.lock();
        let mut count = 0;
        for run in state.runs.values_mut().filter(|r| r.status.is_live()) {
            count += 1;
            run.quitting = true;
            run.stop_requested = true;
            run.restart_after = None;
            if let Some(control) = &run.control {
                let _ = control.send(Control::Stop);
            }
            run.status = RunStatus::Stopping;
        }
        drop(state);
        self.shared
            .diagnostics
            .log(&format!("Quitting: stopping {count} Runs"));
        self.shared.notifier.notify();
        count
    }

    // MARK: - Environment

    /// Reads the login shell's environment again, in the background. New
    /// Runs get it; running ones keep theirs.
    pub fn reload_environment(&self) {
        self.load_environment();
    }

    /// The task reading the environment; `None` when one is already at it.
    fn load_environment(&self) -> Option<tokio::task::JoinHandle<()>> {
        {
            let mut state = self.shared.lock();
            if state.environment.loading {
                return None;
            }
            state.environment.loading = true;
        }
        self.shared.notifier.notify();
        let shared = self.shared.clone();
        Some(self.runtime.spawn(async move {
            let captured = match &shared.login_shell {
                Some(shell) => {
                    env::capture(shell, shared.environment_timeout, &shared.spawn_lock).await
                }
                None => Ok(std::env::vars_os().collect()),
            };
            {
                let mut state = shared.lock();
                match captured {
                    Ok(vars) => {
                        state.base_env = vars;
                        state.environment.problem = None;
                    }
                    Err(reason) => {
                        state.environment.problem = Some(reason);
                    }
                }
                state.environment.loaded_at = Some(SystemTime::now());
            }
            resolve_tools(&shared).await;
            shared.lock().environment.loading = false;
            shared.notifier.notify();
        }))
    }

    /// Advanced › Node.js / Bun › Change…: use this executable instead of
    /// the one in PATH. `None` goes back to PATH.
    pub fn set_tool_path(&self, tool: Tool, path: Option<&Path>) -> Result<()> {
        if let Some(path) = path
            && !env::is_executable(path)
        {
            return Err(Error::NotExecutable {
                path: path.display().to_string(),
            });
        }
        let path = path.map(Path::to_path_buf);
        self.update_settings(|settings| match tool {
            Tool::Node => settings.node_path = path,
            Tool::Bun => settings.bun_path = path,
        })?;
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            resolve_tools(&shared).await;
            shared.notifier.notify();
        });
        Ok(())
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.shared.lock();
        Snapshot {
            projects: state
                .config
                .projects
                .iter()
                .map(|p| project_state(p, &state))
                .collect(),
            settings: SettingsState {
                show_running_count: state.config.settings.show_running_count,
                mcp_enabled: state.config.settings.mcp_enabled,
                list_layout: state.config.settings.list_layout,
                show_agent_servers: state.config.settings.show_agent_servers,
                force_stop_after_secs: state.config.settings.force_stop_after_secs,
            },
            environment: EnvironmentState {
                shell: self
                    .shared
                    .login_shell
                    .as_ref()
                    .map(|s| s.display().to_string())
                    .unwrap_or_default(),
                variable_count: state.base_env.len() as u32,
                loaded_at: state.environment.loaded_at.map(|t| {
                    t.duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0)
                }),
                is_loading: state.environment.loading,
                problem: state.environment.problem.clone(),
                tools: state.environment.tools.clone(),
            },
            config_issue: state.config_issue.clone(),
            discovered: state
                .discovered
                .iter()
                .map(|p| DiscoveredProcess {
                    exiting: state.exiting.contains(&(p.pid, p.start)),
                    ..p.clone()
                })
                .collect(),
        }
    }

    /// Registers `path` as a Project and detects its package manager.
    pub fn add_project(&self, path: &Path) -> Result<AddProjectOutcome> {
        let not_a_folder = || Error::NotAFolder {
            path: path.display().to_string(),
        };
        let path = fs::canonicalize(path).map_err(|_| not_a_folder())?;
        if !path.is_dir() {
            return Err(not_a_folder());
        }
        let detection = package::detect(&path);

        let mut state = self.shared.lock();
        if let Some(existing) = state.config.projects.iter().find(|p| p.path == path) {
            return Ok(AddProjectOutcome::AlreadyAdded {
                project: project_state(existing, &state),
            });
        }

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let mut config = state.config.clone();
        let project = Project {
            id: config.allocate_id(),
            name,
            alias: None,
            path,
            package_manager: None,
            services: Vec::new(),
        };
        config.projects.push(project.clone());
        self.shared.save(&config)?;

        state.config = config;
        state.detections.insert(project.id, detection);
        let added = project_state(&project, &state);
        drop(state);
        if self.shared.refresh_launch_files(Some(project.id)) {
            self.rescan();
        }
        self.shared.notifier.notify();
        Ok(AddProjectOutcome::Added { project: added })
    }

    /// The scripts the New Service view offers, read fresh from disk.
    pub fn project_scripts(&self, project_id: ProjectId) -> Result<ProjectScripts> {
        let (path, manager, services) = {
            let state = self.shared.lock();
            let project = state
                .config
                .project(project_id)
                .ok_or(Error::UnknownProject)?;
            (
                project.path.clone(),
                effective_manager(project, &state.detections),
                project.services.clone(),
            )
        };
        let scripts = package::scripts(&path);
        let used = |command: &str, folder: Option<&Path>| {
            services
                .iter()
                .any(|s| s.command == command && s.folder.as_deref() == folder)
        };
        let options = |scripts: &[package::Script], folder: Option<&Path>| -> Vec<ScriptOption> {
            scripts
                .iter()
                .map(|script| {
                    let command = package::script_command(manager, &script.name);
                    ScriptOption {
                        used: used(&command, folder),
                        name: script.name.clone(),
                        command,
                    }
                })
                .collect()
        };
        let mut groups = vec![ScriptGroup {
            package_name: None,
            folder: None,
            scripts: options(scripts.as_deref().unwrap_or_default(), None),
        }];
        // Monorepo packages run their scripts in their own folder.
        for package in crate::workspace::packages(&path) {
            let folder = PathBuf::from(&package.folder);
            groups.push(ScriptGroup {
                scripts: options(&package.scripts, Some(&folder)),
                package_name: Some(package.name),
                folder: Some(package.folder),
            });
        }
        Ok(ProjectScripts {
            has_package_json: scripts.is_some(),
            groups,
        })
    }

    /// Adds a Service to a Project. Nothing is started.
    pub fn add_service(&self, project_id: ProjectId, new: NewService) -> Result<ServiceState> {
        let mut state = self.shared.lock();
        let project = state
            .config
            .project(project_id)
            .ok_or(Error::UnknownProject)?;
        let command = new.command.trim();
        if command.is_empty() {
            return Err(Error::EmptyCommand);
        }
        let folder = validate_folder(&project.path, new.folder.as_deref())?;
        let name = validate_service_name(project, &new.name, folder.as_deref(), None)?;

        let mut config = state.config.clone();
        let service = Service {
            id: config.allocate_id(),
            name,
            command: command.to_owned(),
            folder,
            port: None,
            run_through_shell: false,
            env: Default::default(),
            start_with_bunode: false,
            runs: 0,
        };
        let project = config
            .project_mut(project_id)
            .ok_or(Error::UnknownProject)?;
        project.services.push(service.clone());
        let added = service_state(project, &service, None, None);
        self.shared.save(&config)?;
        state.config = config;
        drop(state);
        self.shared.notifier.notify();
        Ok(added)
    }

    pub fn set_mcp_enabled(&self, enabled: bool) -> Result<()> {
        self.update_settings(|settings| settings.mcp_enabled = enabled)
    }

    /// General › Show running count.
    pub fn set_show_running_count(&self, show: bool) -> Result<()> {
        self.update_settings(|settings| settings.show_running_count = show)
    }

    /// General › List.
    pub fn set_list_layout(&self, layout: ListLayout) -> Result<()> {
        self.update_settings(|settings| settings.list_layout = layout)
    }

    /// Projects › Show dev servers started by agents. Off, launch files
    /// aren't read and Agent Servers are Discovered Processes again.
    pub fn set_show_agent_servers(&self, show: bool) -> Result<()> {
        self.update_settings(|settings| settings.show_agent_servers = show)?;
        if show {
            self.shared.refresh_launch_files(None);
        } else {
            let mut state = self.shared.lock();
            state.launch_files.clear();
            state.agent_servers.clear();
        }
        self.shared.notifier.notify();
        self.rescan();
        Ok(())
    }

    /// The popover opened: reads the launch files that changed since they
    /// were last read, and looks for Agent Servers again if any did.
    pub fn check_launch_files(&self) {
        if self.shared.refresh_launch_files(None) {
            self.rescan();
        }
    }

    /// Advanced › Force stop after: 3, 5, 10 or 30 seconds. Applies to Runs
    /// started from now on.
    pub fn set_force_stop_after(&self, seconds: u32) -> Result<()> {
        if !FORCE_STOP_CHOICES.contains(&seconds) {
            return Err(Error::InvalidForceStopAfter {
                choices: FORCE_STOP_CHOICES.to_vec(),
            });
        }
        self.update_settings(|settings| settings.force_stop_after_secs = seconds)
    }

    fn update_settings(&self, change: impl FnOnce(&mut crate::model::Settings)) -> Result<()> {
        let mut state = self.shared.lock();
        let mut config = state.config.clone();
        change(&mut config.settings);
        if config.settings == state.config.settings {
            return Ok(());
        }
        self.shared.save(&config)?;
        state.config = config;
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    /// Settings › Projects › package manager: `None` is Auto (detected).
    /// Applies to Services added from now on and their Runs.
    pub fn set_package_manager(
        &self,
        project_id: ProjectId,
        manager: Option<PackageManager>,
    ) -> Result<()> {
        let mut state = self.shared.lock();
        let mut config = state.config.clone();
        let project = config
            .project_mut(project_id)
            .ok_or(Error::UnknownProject)?;
        if project.package_manager == manager {
            return Ok(());
        }
        project.package_manager = manager;
        self.shared.save(&config)?;
        state.config = config;
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    /// Settings › Projects: the short name shown in place of the folder's.
    /// A blank one goes back to the folder's name.
    pub fn set_project_alias(&self, project_id: ProjectId, alias: &str) -> Result<()> {
        let alias = Some(alias.trim())
            .filter(|alias| !alias.is_empty())
            .map(str::to_owned);
        let mut state = self.shared.lock();
        let mut config = state.config.clone();
        let project = config
            .project_mut(project_id)
            .ok_or(Error::UnknownProject)?;
        if project.alias == alias {
            return Ok(());
        }
        project.alias = alias;
        self.shared.save(&config)?;
        state.config = config;
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    /// Settings › Projects › Remove…: removes a Project and its Services from
    /// Bunode. Live Runs are stopped first; the Project goes once the last
    /// one has ended. Files in its folder are never touched.
    pub fn remove_project(&self, project_id: ProjectId) -> Result<()> {
        let mut state = self.shared.lock();
        let project = state
            .config
            .project(project_id)
            .ok_or(Error::UnknownProject)?;
        let services: Vec<ServiceId> = project.services.iter().map(|s| s.id).collect();
        let mut waiting = false;
        for id in &services {
            if let Some(run) = state.runs.get_mut(id)
                && run.status.is_live()
            {
                waiting = true;
                run.delete_after = true;
                run.restart_after = None;
                run.stop_requested = true;
                if let Some(control) = &run.control {
                    let _ = control.send(Control::Stop);
                }
                run.status = RunStatus::Stopping;
            }
        }
        state.removing_projects.insert(project_id);
        drop(state);
        // Services without a live Run go at once.
        for id in services {
            let live = self
                .shared
                .lock()
                .runs
                .get(&id)
                .is_some_and(|r| r.status.is_live());
            if !live {
                self.shared.remove_service(id)?;
            }
        }
        if !waiting {
            self.shared.remove_project_if_done(project_id)?;
        }
        self.shared.notifier.notify();
        Ok(())
    }

    /// Home › Locate…: the Project's folder moved; point the Project at
    /// its new place and detect its package manager again.
    pub fn relocate_project(&self, project_id: ProjectId, path: &Path) -> Result<()> {
        let not_a_folder = || Error::NotAFolder {
            path: path.display().to_string(),
        };
        let path = fs::canonicalize(path).map_err(|_| not_a_folder())?;
        if !path.is_dir() {
            return Err(not_a_folder());
        }
        let detection = package::detect(&path);
        let mut state = self.shared.lock();
        if state
            .config
            .projects
            .iter()
            .any(|p| p.id != project_id && p.path == path)
        {
            return Err(Error::AlreadyAProject {
                path: path.display().to_string(),
            });
        }
        let mut config = state.config.clone();
        let project = config
            .project_mut(project_id)
            .ok_or(Error::UnknownProject)?;
        project.path = path;
        self.shared.save(&config)?;
        state.config = config;
        state.detections.insert(project_id, detection);
        drop(state);
        if self.shared.refresh_launch_files(Some(project_id)) {
            self.rescan();
        }
        self.shared.notifier.notify();
        Ok(())
    }

    /// Saves the Service view's settings. A live Run keeps running with the
    /// old ones; they apply to the next Run.
    pub fn update_service(&self, service_id: ServiceId, edit: ServiceEdit) -> Result<()> {
        let mut state = self.shared.lock();
        let (project, _) = find_service(&state.config, service_id)?;
        let command = edit.command.trim().to_owned();
        if command.is_empty() {
            return Err(Error::EmptyCommand);
        }
        if !edit.run_through_shell {
            launch::parse_command(&command)?;
        }
        if edit.port == Some(0) {
            return Err(Error::InvalidPort);
        }
        let folder = validate_folder(&project.path, edit.folder.as_deref())?;
        let project_id = project.id;

        let mut config = state.config.clone();
        let service = config
            .project_mut(project_id)
            .and_then(|p| p.services.iter_mut().find(|s| s.id == service_id))
            .ok_or(Error::UnknownService)?;
        let before = service.clone();
        service.command = command;
        service.folder = folder;
        service.port = edit.port;
        service.run_through_shell = edit.run_through_shell;
        if *service == before {
            return Ok(());
        }
        self.shared.save(&config)?;
        state.config = config;
        if let Some(run) = state.runs.get_mut(&service_id)
            && run.status.is_live()
        {
            run.config_changed = true;
        }
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    /// The Service view's Start with Bunode: whether a Run starts each time
    /// Bunode itself starts. Nothing starts or stops now, and a live Run
    /// has nothing to apply.
    pub fn set_start_with_bunode(&self, service_id: ServiceId, start: bool) -> Result<()> {
        let mut state = self.shared.lock();
        let project_id = find_service(&state.config, service_id)?.0.id;
        let mut config = state.config.clone();
        let service = config
            .project_mut(project_id)
            .and_then(|p| p.services.iter_mut().find(|s| s.id == service_id))
            .ok_or(Error::UnknownService)?;
        if service.start_with_bunode == start {
            return Ok(());
        }
        service.start_with_bunode = start;
        self.shared.save(&config)?;
        state.config = config;
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    /// Takes away the note that the Service's Port was taken when Bunode
    /// started.
    pub fn dismiss_startup_conflict(&self, service_id: ServiceId) {
        let dismissed = self
            .shared
            .lock()
            .startup_conflicts
            .remove(&service_id)
            .is_some();
        if dismissed {
            self.shared.notifier.notify();
        }
    }

    /// Deletes a Service from Bunode. A live Run is stopped first; the
    /// configuration goes once the Supervisor has seen the Run end. The
    /// Project's files are never touched; the Service's own log files are.
    pub fn delete_service(&self, service_id: ServiceId) -> Result<()> {
        let mut state = self.shared.lock();
        find_service(&state.config, service_id)?;
        if let Some(run) = state.runs.get_mut(&service_id)
            && run.status.is_live()
        {
            run.delete_after = true;
            run.restart_after = None;
            run.stop_requested = true;
            if let Some(control) = &run.control {
                let _ = control.send(Control::Stop);
            }
            run.status = RunStatus::Stopping;
            drop(state);
            self.shared.notifier.notify();
            return Ok(());
        }
        drop(state);
        self.shared.remove_service(service_id)
    }

    // MARK: - Runs

    /// Starts a Run of the Service, unless one is already live. Returns at
    /// once; the Run's progress arrives through snapshots. A Service with a
    /// Port is checked first: if something else listens there, nothing
    /// starts and the outcome says who (Bunode never stops it).
    pub fn start(&self, service_id: ServiceId) -> Result<StartOutcome> {
        Ok(match self.start_run(service_id)? {
            RunStart::Run(_) => StartOutcome::Started,
            RunStart::Conflict(conflict) => conflict.into(),
        })
    }

    pub fn start_run(&self, service_id: ServiceId) -> Result<RunStart> {
        self.shared.checked_start(service_id)
    }

    /// Port conflict › Use :N: starts this one Run with `PORT=N`. The
    /// Service's own Port stays as it is.
    pub fn start_with_port(&self, service_id: ServiceId, port: u16) -> Result<StartOutcome> {
        if let Some(conflict) = self.shared.port_conflict(port) {
            return Ok(conflict.into());
        }
        self.shared.lock().port_overrides.insert(service_id, port);
        self.shared.start(service_id)?;
        Ok(StartOutcome::Started)
    }

    /// State of a single Service, from the same source as the menu bar snapshot.
    pub fn service_state(&self, id: ServiceId) -> Option<ServiceState> {
        let state = self.shared.lock();
        let (p, s) = find_service(&state.config, id).ok()?;
        Some(service_state(
            p,
            s,
            state.runs.get(&id),
            state.startup_conflicts.get(&id),
        ))
    }

    /// Whether something listens on `port`; the port conflict bar goes
    /// away once it doesn't.
    pub fn port_in_use(&self, port: u16) -> bool {
        crate::discovery::port_in_use(port)
    }

    /// Restarts a running Service: its Run is stopped completely, process
    /// group and all, then a new Run starts. Restarting while a restart is
    /// under way does nothing. A Service that isn't running just starts.
    pub fn restart(&self, service_id: ServiceId) -> Result<()> {
        self.request_restart(service_id, None)
    }

    /// Remote callers also need the result of the port check performed
    /// after the old Run has completely stopped. Dropping the pending
    /// replies on Stop, Delete or Quit wakes callers without restarting.
    pub fn restart_with_outcome(
        &self,
        service_id: ServiceId,
    ) -> Result<mpsc::Receiver<std::result::Result<RunStart, String>>> {
        let (tx, rx) = mpsc::channel();
        self.request_restart(service_id, Some(tx))?;
        Ok(rx)
    }

    fn request_restart(&self, service_id: ServiceId, reply: Option<RestartReply>) -> Result<()> {
        let mut state = self.shared.lock();
        let Some(run) = state
            .runs
            .get_mut(&service_id)
            .filter(|run| run.status.is_live())
        else {
            drop(state);
            if let Some(reply) = reply {
                let outcome = self.start_run(service_id)?;
                let _ = reply.send(Ok(outcome));
                return Ok(());
            }
            return self.shared.start(service_id).map(|_| ());
        };
        if run.delete_after || run.quitting {
            return Ok(());
        }
        if let Some(waiting) = &mut run.restart_after {
            waiting.extend(reply);
            return Ok(());
        }
        if let Some(control) = &run.control {
            let _ = control.send(Control::Stop);
        }
        run.stop_requested = true;
        run.restart_after = Some(reply.into_iter().collect());
        run.status = RunStatus::Restarting;
        drop(state);
        self.shared.notifier.notify();
        Ok(())
    }

    // MARK: - Logs

    /// Logs › Open in Console: the newest file of the Service's current or
    /// last Run, flushed, for the Console app to follow. `None` before a
    /// Run, or when nothing reached the disk.
    pub fn current_log_file(&self, service_id: ServiceId) -> Option<PathBuf> {
        self.run_log_files(service_id, None).1.pop()
    }

    /// Select the files of one Run atomically, even if a restart occurs
    /// while the log writer is flushing. None selects the last recorded Run.
    pub fn run_log_files(
        &self,
        service_id: ServiceId,
        number: Option<u64>,
    ) -> (Option<u64>, Vec<PathBuf>) {
        let (number, writer) = {
            let state = self.shared.lock();
            let latest = find_service(&state.config, service_id)
                .ok()
                .map(|(_, s)| s.runs);
            let Some(number) = number.or(latest).filter(|n| *n > 0) else {
                return (None, vec![]);
            };
            let writer = state
                .runs
                .get(&service_id)
                .filter(|r| r.run_number == number)
                .and_then(|r| r.file.clone());
            (number, writer)
        };
        if let Some(writer) = writer {
            writer.flush(Duration::from_secs(2));
        }
        (
            Some(number),
            self.shared.log_files.files_of_run(service_id, number),
        )
    }

    /// Stops the Service's Run: SIGTERM to its process group, SIGKILL after
    /// the Force stop timeout. Returns at once.
    pub fn stop(&self, service_id: ServiceId) {
        self.control(service_id, Control::Stop);
    }

    pub fn stop_run(&self, service_id: ServiceId) -> Option<u64> {
        self.control(service_id, Control::Stop)
    }

    /// Force-kills the Service's Run (SIGKILL to the whole group).
    pub fn force_kill(&self, service_id: ServiceId) {
        self.control(service_id, Control::Kill);
    }

    fn control(&self, service_id: ServiceId, control: Control) -> Option<u64> {
        let mut state = self.shared.lock();
        let run = state.runs.get_mut(&service_id)?;
        let number = run.run_number;
        let Some(sender) = run.control.as_ref() else {
            return Some(number);
        };
        let _ = sender.send(control);
        run.stop_requested = true;
        // Stopping wins over a pending restart.
        run.restart_after = None;
        if matches!(
            run.status,
            RunStatus::Starting | RunStatus::Running | RunStatus::Restarting
        ) {
            run.status = RunStatus::Stopping;
        }
        drop(state);
        self.shared.notifier.notify();
        Some(number)
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Closing every lifeline makes each runner end its group.
        let mut state = self.shared.lock();
        for run in state.runs.values_mut() {
            run.control = None;
        }
    }
}

impl Shared {
    fn checked_start(self: &Arc<Self>, service_id: ServiceId) -> Result<RunStart> {
        let port = {
            let state = self.lock();
            if let Some(run) = state.runs.get(&service_id).filter(|r| r.status.is_live()) {
                return Ok(RunStart::Run(run.run_number));
            }
            find_service(&state.config, service_id)?.1.port
        };
        if let Some(port) = port
            && let Some(conflict) = self.port_conflict(port)
        {
            // Another client may have started this very Service during the scan.
            if let Some(run) = self
                .lock()
                .runs
                .get(&service_id)
                .filter(|r| r.status.is_live())
            {
                return Ok(RunStart::Run(run.run_number));
            }
            return Ok(RunStart::Conflict(conflict));
        }
        self.start(service_id).map(RunStart::Run)
    }

    /// Bunode has just started: starts a Run of every Service that was set
    /// to start with it, once. Each is on its own: one that can't start doesn't
    /// keep the others from starting, and none is tried again.
    fn start_with_bunode(self: &Arc<Self>, chosen: &[ServiceId]) {
        // Without the ones switched off or deleted in the meantime.
        let services: Vec<(ServiceId, Option<u16>)> = self
            .lock()
            .config
            .projects
            .iter()
            .flat_map(|p| &p.services)
            .filter(|s| s.start_with_bunode && chosen.contains(&s.id))
            .map(|s| (s.id, s.port))
            .collect();
        if services.is_empty() {
            return;
        }
        self.diagnostics
            .log(&format!("Starting {} Services with Bunode", services.len()));
        for (service_id, port) in services {
            if let Some(port) = port
                && let Some(conflict) = self.port_conflict(port)
            {
                self.diagnostics.log(&format!(
                    "Service {service_id} didn't start with Bunode: port {port} is taken"
                ));
                self.lock().startup_conflicts.insert(service_id, conflict);
                self.notifier.notify();
                continue;
            }
            // A Service deleted since is the only way this fails.
            let _ = self.start(service_id);
        }
    }

    /// Whether `port` is free for this Mac's user; the conflict when not.
    fn port_conflict(&self, port: u16) -> Option<PortConflict> {
        // One of Bunode's own Runs?
        let own = {
            let state = self.lock();
            state
                .runs
                .iter()
                .find_map(|(id, run)| {
                    (run.status.is_live() && run.ports.contains(&port)).then(|| {
                        let name = find_service(&state.config, *id)
                            .map(|(p, s)| format!("{} › {}", p.display_name(), s.name))
                            .unwrap_or_default();
                        PortConflictOwner {
                            pid: run.pid.unwrap_or(0),
                            command: name,
                            source: Some("Bunode".into()),
                            service_id: Some(*id),
                            agent_server: false,
                        }
                    })
                })
                .or_else(|| agent_server_owner(&state.agent_servers, port))
        };
        let owner = own.or_else(|| {
            crate::discovery::port_owner(port).map(|o| PortConflictOwner {
                pid: o.pid,
                command: o.command,
                source: o.source,
                service_id: None,
                agent_server: false,
            })
        });
        if owner.is_none() && !crate::discovery::port_in_use(port) {
            return None;
        }
        Some(PortConflict {
            port,
            owner,
            suggestion: crate::discovery::next_free_port(port),
        })
    }

    /// Starts a Run of the Service, unless one is already live.
    fn start(self: &Arc<Self>, service_id: ServiceId) -> Result<u64> {
        let mut state = self.lock();
        if let Some(run) = state.runs.get(&service_id).filter(|r| r.status.is_live()) {
            return Ok(run.run_number);
        }
        let port_override = state.port_overrides.remove(&service_id);
        state.startup_conflicts.remove(&service_id);
        let (project, service) = find_service(&state.config, service_id)?;
        let mut spec =
            launch::launch_spec(project, service, &state.config.settings, &state.base_env);
        if let (Ok(spec), Some(port)) = (&mut spec, port_override) {
            launch::set_env(&mut spec.env, "PORT".into(), port.to_string().into());
        }
        let project_id = project.id;
        let command = service.command.clone();

        // Run numbers count every Run, including ones that fail to start.
        let mut config = state.config.clone();
        let run_number = {
            let service = config
                .project_mut(project_id)
                .and_then(|p| p.services.iter_mut().find(|s| s.id == service_id))
                .ok_or(Error::UnknownService)?;
            service.runs += 1;
            service.runs
        };
        // A failed save must not keep the Service from starting.
        let _ = self.store.save(&config);
        state.config = config;
        let reporter = self.clone();
        let log = RunLog {
            file: RunLogWriter::start(&self.log_files, service_id, run_number, move |problem| {
                reporter.diagnostics.log(&problem)
            }),
            announced: Announced::default(),
        };
        log.system(&format!("Run #{run_number}: {command}"));
        if let Some(port) = port_override {
            log.system(&format!("PORT={port} for this Run"));
        }

        let spec = match spec {
            Ok(spec) => spec,
            Err(note) => {
                log.system(&note.to_string());
                state.runs.insert(
                    service_id,
                    RunEntry {
                        run_number,
                        status: RunStatus::Failed,
                        pid: None,
                        stop_requested: false,
                        control: None,
                        last_exit: Some(note),
                        file: Some(log.file.clone()),
                        restart_after: None,
                        delete_after: false,
                        config_changed: false,
                        quitting: false,
                        ended_by: Some(RunEnd::FailedToStart),
                        ports: Vec::new(),
                        announced: Announced::default(),
                    },
                );
                drop(state);
                self.notifier.notify();
                return Ok(run_number);
            }
        };

        let (control, control_rx) = async_mpsc::unbounded_channel();
        state.runs.insert(
            service_id,
            RunEntry {
                run_number,
                status: RunStatus::Starting,
                pid: None,
                stop_requested: false,
                control: Some(control),
                last_exit: None,
                file: Some(log.file.clone()),
                restart_after: None,
                delete_after: false,
                config_changed: false,
                quitting: false,
                ended_by: None,
                ports: Vec::new(),
                announced: log.announced.clone(),
            },
        );
        drop(state);
        self.notifier.notify();

        let shared = self.clone();
        self.runtime.spawn(async move {
            let outcome = run::drive(
                shared.clone(),
                service_id,
                run_number,
                spec,
                log,
                control_rx,
            )
            .await;
            let _ =
                tokio::task::spawn_blocking(move || shared.finish(service_id, run_number, outcome))
                    .await;
        });
        Ok(run_number)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock must not take the whole app down.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, config: &Config) -> Result<()> {
        self.store.save(config).map_err(|source| Error::Save {
            path: self.store.path().display().to_string(),
            source,
        })
    }

    /// Removes a Service that has no live Run, and its Project when that
    /// was being removed and this was its last Service.
    fn remove_service(&self, service_id: ServiceId) -> Result<()> {
        let mut state = self.lock();
        let project_id = state
            .config
            .projects
            .iter()
            .find(|p| p.services.iter().any(|s| s.id == service_id))
            .map(|p| p.id);
        let mut config = state.config.clone();
        for project in &mut config.projects {
            project.services.retain(|s| s.id != service_id);
        }
        self.save(&config)?;
        state.config = config;
        state.runs.remove(&service_id);
        state.startup_conflicts.remove(&service_id);
        drop(state);
        self.log_files.remove_service(service_id);
        if let Some(project_id) = project_id {
            self.remove_project_if_done(project_id)?;
        }
        self.notifier.notify();
        Ok(())
    }

    /// Removes a Project being removed once none of its Services is left.
    fn remove_project_if_done(&self, project_id: ProjectId) -> Result<()> {
        let mut state = self.lock();
        if !state.removing_projects.contains(&project_id) {
            return Ok(());
        }
        let empty = state
            .config
            .project(project_id)
            .is_none_or(|p| p.services.is_empty());
        if !empty {
            return Ok(());
        }
        let mut config = state.config.clone();
        config.projects.retain(|p| p.id != project_id);
        self.save(&config)?;
        state.config = config;
        state.detections.remove(&project_id);
        state.removing_projects.remove(&project_id);
        state.launch_files.forget(project_id);
        Ok(())
    }

    /// Reads the agent launch files of `project` (else of every Project)
    /// that changed since they were last read, unless Agent Servers are
    /// off. Whether any did.
    fn refresh_launch_files(&self, project: Option<ProjectId>) -> bool {
        let mut state = self.lock();
        if !state.config.settings.show_agent_servers {
            return false;
        }
        let roots: Vec<(ProjectId, PathBuf)> = state
            .config
            .projects
            .iter()
            .filter(|p| project.is_none_or(|id| id == p.id))
            .map(|p| (p.id, p.path.clone()))
            .collect();
        let mut changed = false;
        let mut problems = Vec::new();
        for (id, root) in roots {
            let (read, found) = state.launch_files.refresh(id, &root);
            changed |= read;
            problems.extend(found);
        }
        drop(state);
        for line in problems {
            self.diagnostics.log(&line);
        }
        changed
    }

    /// The runner of a Run was spawned: remember it on disk.
    pub(crate) fn runner_spawned(&self, service_id: ServiceId, run_number: u64, pid: u32) {
        let Some(info) = crate::sys::process(pid as i32) else {
            return;
        };
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(RunRecord {
                service: service_id,
                run: run_number,
                runner_pid: pid as i32,
                runner_start: info.start,
                group: None,
                group_start: None,
            });
    }

    /// The runner reported that the command started.
    fn started(self: &Arc<Self>, service_id: ServiceId, run_number: u64, pid: u32) {
        let mut state = self.lock();
        let Some(run) = state.runs.get_mut(&service_id) else {
            return;
        };
        if run.run_number != run_number {
            return;
        }
        run.pid = Some(pid);
        if run.status == RunStatus::Starting {
            run.status = RunStatus::Running;
        }
        drop(state);
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_group(service_id, run_number, pid as i32);
        self.notifier.notify();
        // Servers take a moment to listen; look for their ports soon.
        let shared = self.clone();
        self.runtime.spawn(async move {
            for delay in [500, 1000, 1500] {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                shared.rescan.notify_one();
            }
        });
    }

    /// The Run is over; record how it ended, and start the next one if this
    /// was a restart.
    fn finish(self: &Arc<Self>, service_id: ServiceId, run_number: u64, outcome: Outcome) {
        let mut state = self.lock();
        let Some(run) = state.runs.get_mut(&service_id) else {
            return;
        };
        if run.run_number != run_number {
            return;
        }
        let (status, note) = outcome.classify(run.stop_requested);
        run.ended_by = Some(match status {
            RunStatus::Failed => RunEnd::FailedToStart,
            RunStatus::Crashed => RunEnd::Crashed,
            _ if run.quitting => RunEnd::BunodeQuit,
            _ if run.stop_requested => RunEnd::StoppedByUser,
            _ => RunEnd::Exited,
        });
        let line = match (&note, run.quitting) {
            (None, true) => "Stopped because Bunode quit".to_owned(),
            (None, false) => "Stopped".to_owned(),
            (Some(note), _) => note.to_string(),
        };
        if let Some(file) = &run.file {
            file.line(now_ms(), LogStream::System, &line);
        }
        run.status = status;
        run.last_exit = note;
        run.pid = None;
        run.control = None;
        run.ports.clear();
        run.config_changed = false;
        let restart = std::mem::take(&mut run.restart_after);
        let delete = std::mem::take(&mut run.delete_after);
        let ended_by = run.ended_by;
        drop(state);
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(service_id, run_number);
        self.diagnostics.log(&format!(
            "Service {service_id} Run #{run_number} ended: {ended_by:?}"
        ));
        if delete {
            let _ = self.remove_service(service_id);
        } else if let Some(replies) = restart {
            if replies.is_empty() {
                let _ = self.start(service_id);
            } else {
                let outcome = self.checked_start(service_id).map_err(|e| e.to_string());
                for reply in replies {
                    let _ = reply.send(outcome.clone());
                }
            }
        }
        self.notifier.notify();
    }
}

/// Scans for Discovered Processes every few seconds, or when asked.
async fn discover(shared: Arc<Shared>) {
    let scanner = Arc::new(Mutex::new(Scanner::default()));
    loop {
        let watched;
        let roots: Vec<(ProjectId, std::path::PathBuf)>;
        let ours = {
            let state = shared.lock();
            let order: Vec<ProjectId> = state.config.projects.iter().map(|p| p.id).collect();
            watched = state.launch_files.watched(&order);
            roots = state
                .config
                .projects
                .iter()
                .map(|p| (p.id, p.path.clone()))
                .collect();
            Ours {
                groups: state
                    .runs
                    .values()
                    .filter_map(|r| r.pid)
                    .map(|p| p as i32)
                    .collect(),
                runners: Default::default(),
            }
        };
        let scanning = scanner.clone();
        let Ok(scan) = tokio::task::spawn_blocking(move || {
            scanning
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scan(&ours, &watched, &roots)
        })
        .await
        else {
            return;
        };
        let changed = {
            let mut state = shared.lock();
            let found = scan.discovered;
            let alive: std::collections::HashSet<(u32, u64)> =
                found.iter().map(|p| (p.pid, p.start)).collect();
            state.exiting.retain(|key| alive.contains(key));
            let mut changed = state.discovered != found;
            state.discovered = found;
            // Switched off during the scan: what it found is stale.
            let agent_servers = if state.config.settings.show_agent_servers {
                scan.agent_servers
            } else {
                Vec::new()
            };
            changed |= state.agent_servers != agent_servers;
            state.agent_servers = agent_servers;
            for run in state.runs.values_mut() {
                let ports = match run.pid {
                    Some(pid) if run.status.is_live() => scan
                        .group_ports
                        .get(&(pid as i32))
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                if run.ports != ports {
                    run.ports = ports;
                    changed = true;
                }
            }
            changed
        };
        if changed {
            shared.notifier.notify();
        }
        let _ = tokio::time::timeout(DISCOVERY_INTERVAL, shared.rescan.notified()).await;
    }
}

/// Finds `node` and `bun`, the user's picks first, and asks their versions.
async fn resolve_tools(shared: &Shared) {
    let (base_env, settings, lookup) = {
        let mut state = shared.lock();
        state.environment.tools_lookup += 1;
        (
            state.base_env.clone(),
            state.config.settings.clone(),
            state.environment.tools_lookup,
        )
    };
    let mut tools = Vec::new();
    for tool in [Tool::Node, Tool::Bun] {
        let custom = match tool {
            Tool::Node => settings.node_path.clone(),
            Tool::Bun => settings.bun_path.clone(),
        };
        let is_custom = custom.is_some();
        let path = match custom {
            Some(path) => env::is_executable(&path).then_some(path),
            None => env::which(&base_env, tool.executable()),
        };
        let version = match &path {
            Some(path) => env::version(path, &shared.spawn_lock).await,
            None => None,
        };
        tools.push(ToolState {
            tool,
            path: path.map(|p| p.display().to_string()),
            version,
            is_custom,
        });
    }
    let mut state = shared.lock();
    if state.environment.tools_lookup == lookup {
        state.environment.tools = tools;
    }
}

fn find_service(config: &Config, service_id: ServiceId) -> Result<(&Project, &Service)> {
    config
        .projects
        .iter()
        .find_map(|p| {
            p.services
                .iter()
                .find(|s| s.id == service_id)
                .map(|s| (p, s))
        })
        .ok_or(Error::UnknownService)
}

/// Checks that `folder` is the Project's directory or inside it, symlinks
/// and `..` resolved. Returns it relative to the Project; `None` for the
/// directory itself.
fn validate_folder(project: &Path, folder: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(folder) = folder.map(str::trim).filter(|f| !f.is_empty() && *f != ".") else {
        return Ok(None);
    };
    let outside = || Error::OutsideProject;
    let root = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let candidate = if Path::new(folder).is_absolute() {
        PathBuf::from(folder)
    } else {
        root.join(folder)
    };
    let resolved = fs::canonicalize(&candidate).map_err(|_| Error::Missing {
        path: candidate.display().to_string(),
    })?;
    let relative = resolved.strip_prefix(&root).map_err(|_| outside())?;
    if relative.as_os_str().is_empty() {
        return Ok(None);
    }
    if !resolved.is_dir() {
        return Err(Error::NotAFolder {
            path: resolved.display().to_string(),
        });
    }
    Ok(Some(relative.to_path_buf()))
}

/// Checks a Service name: 1–40 characters and unique among the Project's
/// Services in the same folder, ignoring case (a monorepo has a `dev` in
/// many packages). Returns it trimmed.
fn validate_service_name(
    project: &Project,
    name: &str,
    folder: Option<&Path>,
    except: Option<ServiceId>,
) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::EmptyName);
    }
    if name.chars().count() > MAX_SERVICE_NAME_LENGTH {
        return Err(Error::NameTooLong {
            max: MAX_SERVICE_NAME_LENGTH as u32,
        });
    }
    let taken = project.services.iter().any(|s| {
        Some(s.id) != except
            && s.folder.as_deref() == folder
            && s.name.to_lowercase() == name.to_lowercase()
    });
    if taken {
        return Err(Error::NameTaken {
            project: project.display_name().to_owned(),
        });
    }
    Ok(name.to_owned())
}

fn detection_of(project: &Project, detections: &HashMap<ProjectId, Detection>) -> Detection {
    detections
        .get(&project.id)
        .cloned()
        .unwrap_or_else(|| package::detect(&project.path))
}

fn effective_manager(
    project: &Project,
    detections: &HashMap<ProjectId, Detection>,
) -> PackageManager {
    project
        .package_manager
        .unwrap_or_else(|| detection_of(project, detections).manager)
}

fn service_state(
    project: &Project,
    service: &Service,
    run: Option<&RunEntry>,
    startup_conflict: Option<&PortConflict>,
) -> ServiceState {
    // A Service in a subfolder shows the folder's name first: "web › dev".
    let display_name = match service.folder.as_deref().and_then(Path::file_name) {
        Some(folder) => format!("{} › {}", folder.to_string_lossy(), service.name),
        None => service.name.clone(),
    };
    ServiceState {
        id: service.id,
        project_id: project.id,
        name: service.name.clone(),
        display_name,
        command: service.command.clone(),
        folder: service.folder.as_ref().map(|f| f.display().to_string()),
        port: service.port,
        run_through_shell: service.run_through_shell,
        start_with_bunode: service.start_with_bunode,
        startup_conflict: startup_conflict.cloned(),
        status: run.map_or(RunStatus::Stopped, |r| r.status),
        run_number: run.map(|r| r.run_number),
        pid: run.and_then(|r| r.pid),
        last_exit: run.and_then(|r| r.last_exit.clone()),
        has_pending_config: run.is_some_and(|r| r.config_changed && r.status.is_live()),
        ended_by: run.and_then(|r| r.ended_by),
        live_ports: run.map(|r| live_ports(service, r)).unwrap_or_default(),
    }
}

/// The Run's ports, the Service's port first, else the first one its
/// output announced.
fn live_ports(service: &Service, run: &RunEntry) -> Vec<u16> {
    let mut ports = run.ports.clone();
    let announced = run.announced.lock().unwrap_or_else(|e| e.into_inner());
    crate::discovery::lead_with(
        &mut ports,
        service.port.into_iter().chain(announced.iter().copied()),
    );
    ports
}

fn project_state(project: &Project, state: &State) -> ProjectState {
    let detection = detection_of(project, &state.detections);
    ProjectState {
        id: project.id,
        name: project.display_name().to_owned(),
        folder_name: project.name.clone(),
        path: project.path.display().to_string(),
        package_manager: project.package_manager.unwrap_or(detection.manager),
        detected_package_manager: detection.manager,
        package_manager_choice: project.package_manager,
        several_lockfiles: detection.several_lockfiles && project.package_manager.is_none(),
        is_missing: !project.path.is_dir(),
        external: external_processes(project, state),
        services: project
            .services
            .iter()
            .map(|s| {
                service_state(
                    project,
                    s,
                    state.runs.get(&s.id),
                    state.startup_conflicts.get(&s.id),
                )
            })
            .collect(),
        agent_servers: state
            .agent_servers
            .iter()
            .filter(|s| s.project_id == project.id)
            .map(|s| AgentServerState {
                project_id: s.project_id,
                agent: s.agent.to_owned(),
                name: s.name.clone(),
                command: s.command.clone(),
                pid: s.pid,
                pgid: s.pgid,
                live_ports: s.ports.clone(),
                stopping: state.stopping_agents.contains(&s.pid),
            })
            .collect(),
    }
}

/// The Agent Server listening on `port`, as a port conflict's owner.
fn agent_server_owner(servers: &[AgentServer], port: u16) -> Option<PortConflictOwner> {
    servers
        .iter()
        .find(|s| s.ports.contains(&port))
        .map(|s| PortConflictOwner {
            pid: s.pid,
            command: s.name.clone(),
            source: Some(s.agent.into()),
            service_id: None,
            agent_server: true,
        })
}

/// The Discovered Processes whose folder is inside `project`'s, unless a
/// Project nested deeper inside it claims them.
fn external_processes(project: &Project, state: &State) -> Vec<u32> {
    let inside = |dir: &Path, root: &Path| dir.starts_with(root);
    state
        .discovered
        .iter()
        .filter(|process| {
            let Some(cwd) = process.cwd.as_deref().map(Path::new) else {
                return false;
            };
            if !inside(cwd, &project.path) {
                return false;
            }
            // The deepest Project containing it is the one that shows it.
            !state.config.projects.iter().any(|other| {
                other.id != project.id
                    && other.path.starts_with(&project.path)
                    && other.path != project.path
                    && inside(cwd, &other.path)
            })
        })
        .map(|process| process.pid)
        .collect()
}

/// Calls the listener on its own thread, coalescing bursts of changes.
/// `notify` is cheap enough to call for every log line.
pub(crate) struct Notifier {
    tx: mpsc::Sender<()>,
    pending: Arc<AtomicBool>,
}

impl Notifier {
    fn new(listener: Arc<dyn Listener>) -> Notifier {
        let (tx, rx) = mpsc::channel::<()>();
        let pending = Arc::new(AtomicBool::new(false));
        let flag = pending.clone();
        thread::Builder::new()
            .name("bunode-notify".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    flag.store(false, Ordering::SeqCst);
                    listener.state_changed();
                    thread::sleep(COALESCE);
                }
            })
            .expect("spawn notifier thread");
        Notifier { tx, pending }
    }

    pub(crate) fn notify(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PackageManager;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counter(AtomicUsize);
    impl Listener for Counter {
        fn state_changed(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn open(data: &Path) -> (Supervisor, Arc<Counter>) {
        let counter = Arc::new(Counter::default());
        let mut options = SupervisorOptions::new(data, "/nonexistent/bunode-runner");
        options.login_shell = Some("/bin/sh".into());
        let supervisor = Supervisor::new(options, counter.clone());
        (supervisor, counter)
    }

    #[test]
    fn adds_a_project_and_keeps_it_across_restarts() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let api = code.path().join("api");
        fs::create_dir(&api).unwrap();
        fs::write(api.join("bun.lock"), "").unwrap();

        let (supervisor, counter) = open(data.path());
        let outcome = supervisor.add_project(&api).unwrap();
        let AddProjectOutcome::Added { project } = outcome else {
            panic!("expected Added, got {outcome:?}");
        };
        assert_eq!(project.name, "api");
        assert_eq!(project.package_manager, PackageManager::Bun);
        assert!(!project.several_lockfiles);

        // The listener hears about it.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while counter.0.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(counter.0.load(Ordering::SeqCst) >= 1);
        drop(supervisor);

        let (reloaded, _) = open(data.path());
        let snapshot = reloaded.snapshot();
        assert_eq!(snapshot.projects.len(), 1);
        assert_eq!(snapshot.projects[0].name, "api");
        assert_eq!(snapshot.projects[0].package_manager, PackageManager::Bun);
        assert!(snapshot.config_issue.is_none());
    }

    #[test]
    fn adding_the_same_folder_twice_is_reported() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        supervisor.add_project(code.path()).unwrap();
        // Through a different spelling of the same path.
        let again = code.path().join(".");
        assert!(matches!(
            supervisor.add_project(&again).unwrap(),
            AddProjectOutcome::AlreadyAdded { .. }
        ));
        assert_eq!(supervisor.snapshot().projects.len(), 1);
    }

    #[test]
    fn rejects_files_and_missing_paths() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let file = code.path().join("package.json");
        fs::write(&file, "{}").unwrap();
        let (supervisor, _) = open(data.path());
        assert!(matches!(
            supervisor.add_project(&file),
            Err(Error::NotAFolder { .. })
        ));
        assert!(matches!(
            supervisor.add_project(&code.path().join("missing")),
            Err(Error::NotAFolder { .. })
        ));
    }

    #[test]
    fn several_lockfiles_show_until_a_package_manager_is_picked() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::write(code.path().join("yarn.lock"), "").unwrap();
        fs::write(code.path().join("package-lock.json"), "").unwrap();
        let (supervisor, _) = open(data.path());
        let AddProjectOutcome::Added { project } = supervisor.add_project(code.path()).unwrap()
        else {
            panic!()
        };
        assert!(project.several_lockfiles);
        assert_eq!(project.package_manager, PackageManager::Yarn);
    }

    fn added_project(supervisor: &Supervisor, dir: &Path) -> ProjectState {
        match supervisor.add_project(dir).unwrap() {
            AddProjectOutcome::Added { project } => project,
            other => panic!("expected Added, got {other:?}"),
        }
    }

    fn new_service(name: &str, command: &str) -> NewService {
        NewService {
            name: name.into(),
            command: command.into(),
            folder: None,
        }
    }

    #[test]
    fn offers_scripts_with_package_manager_commands() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::write(
            code.path().join("package.json"),
            r#"{"scripts": {"dev": "vite", "storybook": "storybook dev"}}"#,
        )
        .unwrap();
        fs::write(code.path().join("pnpm-lock.yaml"), "").unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());

        supervisor
            .add_service(project.id, new_service("dev", "pnpm dev"))
            .unwrap();
        let scripts = supervisor.project_scripts(project.id).unwrap();
        assert!(scripts.has_package_json);
        let options = &scripts.groups[0].scripts;
        assert_eq!(options.len(), 2);
        assert_eq!(
            (options[0].command.as_str(), options[0].used),
            ("pnpm dev", true)
        );
        assert_eq!(
            (options[1].command.as_str(), options[1].used),
            ("pnpm storybook", false)
        );
    }

    #[test]
    fn project_without_package_json_offers_no_scripts() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        let scripts = supervisor.project_scripts(project.id).unwrap();
        assert!(!scripts.has_package_json);
        assert!(scripts.groups[0].scripts.is_empty());
    }

    #[test]
    fn adds_services_in_order_and_keeps_them() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        supervisor
            .add_service(project.id, new_service(" dev ", " bun run dev "))
            .unwrap();
        supervisor
            .add_service(project.id, new_service("worker", "node worker.js"))
            .unwrap();
        drop(supervisor);

        let (reloaded, _) = open(data.path());
        let services = &reloaded.snapshot().projects[0].services;
        let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["dev", "worker"]);
        assert_eq!(services[0].command, "bun run dev");
        assert_eq!(services[0].port, None);
    }

    #[test]
    fn service_names_are_checked() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        supervisor
            .add_service(project.id, new_service("dev", "bun run dev"))
            .unwrap();

        let error = supervisor
            .add_service(project.id, new_service("DEV", "bun run dev"))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Name already used in {}", project.name)
        );
        assert!(
            supervisor
                .add_service(project.id, new_service("", "x"))
                .is_err()
        );
        assert!(
            supervisor
                .add_service(project.id, new_service(&"x".repeat(41), "x"))
                .is_err()
        );
        assert!(
            supervisor
                .add_service(project.id, new_service(&"x".repeat(40), "x"))
                .is_ok()
        );
        assert!(
            supervisor
                .add_service(project.id, new_service("ok", "  "))
                .is_err()
        );
        assert!(matches!(
            supervisor.add_service(9999, new_service("a", "b")),
            Err(Error::UnknownProject)
        ));
    }

    #[test]
    fn settings_persist() {
        let data = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let settings = supervisor.snapshot().settings;
        assert!(settings.show_running_count);
        assert_eq!(settings.force_stop_after_secs, 5);
        assert_eq!(settings.list_layout, ListLayout::Flat);
        assert!(settings.show_agent_servers);
        supervisor.set_show_running_count(false).unwrap();
        supervisor.set_show_agent_servers(false).unwrap();
        supervisor.set_list_layout(ListLayout::ByProject).unwrap();
        supervisor.set_force_stop_after(10).unwrap();
        assert!(supervisor.set_force_stop_after(7).is_err());
        drop(supervisor);
        let (reloaded, _) = open(data.path());
        let settings = reloaded.snapshot().settings;
        assert!(!settings.show_running_count);
        assert_eq!(settings.force_stop_after_secs, 10);
        assert_eq!(settings.list_layout, ListLayout::ByProject);
        assert!(!settings.show_agent_servers);
    }

    #[test]
    fn stopping_an_unknown_agent_server_fails() {
        let data = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        assert!(matches!(
            supervisor.stop_agent_server(999_999),
            Err(Error::ProcessExited { pid: 999_999 })
        ));
    }

    #[test]
    fn a_port_held_by_an_agent_server_names_it() {
        let servers = [AgentServer {
            project_id: 1,
            agent: "Claude",
            name: "web".into(),
            command: "npm run dev".into(),
            pid: 4242,
            start: 1,
            pgid: 4242,
            port: None,
            ports: vec![3000, 3001],
        }];
        let owner = agent_server_owner(&servers, 3001).unwrap();
        assert_eq!(owner.pid, 4242);
        assert_eq!(owner.command, "web");
        assert_eq!(owner.source.as_deref(), Some("Claude"));
        assert!(owner.agent_server);
        assert_eq!(owner.service_id, None);
        assert_eq!(agent_server_owner(&servers, 3002), None);
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reads_the_login_shell_environment_and_finds_tools() {
        let data = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        wait_until("the environment", || {
            supervisor.snapshot().environment.loaded_at.is_some()
                && !supervisor.snapshot().environment.is_loading
        });
        let environment = supervisor.snapshot().environment;
        assert_eq!(environment.shell, "/bin/sh");
        assert!(environment.variable_count > 0);
        assert_eq!(environment.problem, None);
        assert_eq!(
            environment.tools.iter().map(|t| t.tool).collect::<Vec<_>>(),
            [Tool::Node, Tool::Bun]
        );
    }

    #[test]
    fn custom_tool_paths_are_checked_and_kept() {
        let data = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let fake = tools.path().join("node");
        fs::write(&fake, "not executable").unwrap();
        let (supervisor, _) = open(data.path());
        assert!(supervisor.set_tool_path(Tool::Node, Some(&fake)).is_err());
        crate::env::write_test_executable(&fake, "#!/bin/sh\necho v99.1.0\n");
        supervisor.set_tool_path(Tool::Node, Some(&fake)).unwrap();
        wait_until("the custom node", || {
            supervisor
                .snapshot()
                .environment
                .tools
                .first()
                .is_some_and(|t| t.is_custom && t.version.as_deref() == Some("99.1.0"))
        });
        let node = supervisor.snapshot().environment.tools[0].clone();
        assert_eq!(node.path, Some(fake.display().to_string()));

        supervisor.set_tool_path(Tool::Node, None).unwrap();
        wait_until("node from PATH", || {
            supervisor
                .snapshot()
                .environment
                .tools
                .first()
                .is_some_and(|t| !t.is_custom)
        });
    }

    fn edit(command: &str) -> ServiceEdit {
        ServiceEdit {
            command: command.into(),
            folder: None,
            port: None,
            run_through_shell: false,
        }
    }

    #[test]
    fn edits_are_checked_and_saved() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::create_dir_all(code.path().join("apps/web")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        let id = supervisor
            .add_service(project.id, new_service("dev", "bun run dev"))
            .unwrap()
            .id;

        assert!(supervisor.update_service(id, edit("")).is_err());
        assert!(supervisor.update_service(id, edit("node 'oops")).is_err());
        let mut shell = edit("node 'oops");
        shell.run_through_shell = true;
        assert!(
            supervisor.update_service(id, shell).is_ok(),
            "the shell parses it"
        );
        let mut zero = edit("x");
        zero.port = Some(0);
        assert!(supervisor.update_service(id, zero).is_err());

        let mut escape = edit("x");
        escape.folder = Some("../".into());
        assert!(supervisor.update_service(id, escape).is_err());
        let mut absolute = edit("x");
        absolute.folder = Some(outside.path().display().to_string());
        assert!(supervisor.update_service(id, absolute).is_err());

        let mut good = edit("vite --port 4321");
        good.folder = Some("apps/web/".into());
        good.port = Some(4321);
        supervisor.update_service(id, good).unwrap();
        drop(supervisor);

        let (reloaded, _) = open(data.path());
        let service = reloaded.snapshot().projects[0].services[0].clone();
        assert_eq!(service.command, "vite --port 4321");
        assert_eq!(service.folder.as_deref(), Some("apps/web"));
        assert_eq!(service.port, Some(4321));
        assert!(!service.has_pending_config);
    }

    #[test]
    fn start_with_bunode_is_off_until_chosen_and_kept() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        let id = supervisor
            .add_service(project.id, new_service("dev", "bun run dev"))
            .unwrap()
            .id;
        let saved = || fs::read_to_string(data.path().join("config.json")).unwrap();
        assert!(!supervisor.snapshot().projects[0].services[0].start_with_bunode);
        // A configuration from before the setting has no such field, and
        // reads as off.
        assert!(!saved().contains("startWithBunode"));

        supervisor.set_start_with_bunode(id, true).unwrap();
        assert!(saved().contains("\"startWithBunode\": true"));
        assert!(supervisor.set_start_with_bunode(id + 100, true).is_err());
        drop(supervisor);

        let (reloaded, _) = open(data.path());
        let service = reloaded.snapshot().projects[0].services[0].clone();
        assert!(service.start_with_bunode);
        assert_eq!(service.command, "bun run dev", "the rest is as it was");
        assert!(!service.has_pending_config);
    }

    #[test]
    fn deleting_a_stopped_service_removes_it_and_keeps_files() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::write(code.path().join("package.json"), "{}").unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        let id = supervisor
            .add_service(project.id, new_service("dev", "bun run dev"))
            .unwrap()
            .id;
        supervisor.delete_service(id).unwrap();
        assert!(supervisor.snapshot().projects[0].services.is_empty());
        assert!(code.path().join("package.json").exists());
        assert!(matches!(
            supervisor.delete_service(id),
            Err(Error::UnknownService)
        ));
    }

    #[test]
    fn picking_a_package_manager_clears_the_lockfile_warning() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::write(
            code.path().join("package.json"),
            r#"{"scripts": {"dev": "vite"}}"#,
        )
        .unwrap();
        fs::write(code.path().join("yarn.lock"), "").unwrap();
        fs::write(code.path().join("package-lock.json"), "").unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        assert!(project.several_lockfiles);

        supervisor
            .set_package_manager(project.id, Some(PackageManager::Npm))
            .unwrap();
        let project = supervisor.snapshot().projects[0].clone();
        assert!(!project.several_lockfiles);
        assert_eq!(project.package_manager, PackageManager::Npm);
        assert_eq!(project.detected_package_manager, PackageManager::Yarn);
        let scripts = supervisor.project_scripts(project.id).unwrap();
        assert_eq!(scripts.groups[0].scripts[0].command, "npm run dev");

        supervisor.set_package_manager(project.id, None).unwrap();
        assert!(supervisor.snapshot().projects[0].several_lockfiles);
    }

    #[test]
    fn an_alias_replaces_the_folder_name_until_it_is_cleared() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let folder = code.path().join("api");
        fs::create_dir(&folder).unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, &folder);
        assert_eq!(project.name, "api");

        supervisor
            .set_project_alias(project.id, "  Shop API ")
            .unwrap();
        drop(supervisor);
        let (supervisor, _) = open(data.path());
        let project = supervisor.snapshot().projects[0].clone();
        assert_eq!(project.name, "Shop API");
        assert_eq!(project.folder_name, "api");

        supervisor.set_project_alias(project.id, "   ").unwrap();
        assert_eq!(supervisor.snapshot().projects[0].name, "api");
    }

    #[test]
    fn removing_a_project_keeps_its_files() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        fs::write(code.path().join("package.json"), "{}").unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, code.path());
        supervisor
            .add_service(project.id, new_service("dev", "bun run dev"))
            .unwrap();
        supervisor.remove_project(project.id).unwrap();
        assert!(supervisor.snapshot().projects.is_empty());
        assert!(code.path().join("package.json").exists());
        drop(supervisor);
        assert!(open(data.path()).0.snapshot().projects.is_empty());
    }

    #[test]
    fn a_moved_folder_is_missing_until_located() {
        let data = tempfile::tempdir().unwrap();
        let code = tempfile::tempdir().unwrap();
        let old = code.path().join("api");
        fs::create_dir(&old).unwrap();
        let (supervisor, _) = open(data.path());
        let project = added_project(&supervisor, &old);
        assert!(!project.is_missing);

        let new = code.path().join("api-moved");
        fs::rename(&old, &new).unwrap();
        assert!(supervisor.snapshot().projects[0].is_missing);

        supervisor.relocate_project(project.id, &new).unwrap();
        let located = supervisor.snapshot().projects[0].clone();
        assert!(!located.is_missing);
        assert!(located.path.ends_with("api-moved"));
    }

    #[test]
    fn corrupt_config_starts_empty_with_an_issue() {
        let data = tempfile::tempdir().unwrap();
        fs::write(data.path().join("config.json"), "not json").unwrap();
        let (supervisor, _) = open(data.path());
        let snapshot = supervisor.snapshot();
        assert!(snapshot.projects.is_empty());
        assert!(matches!(
            snapshot.config_issue.unwrap().problem,
            crate::snapshot::ConfigProblem::Unreadable { .. }
        ));
    }
}
