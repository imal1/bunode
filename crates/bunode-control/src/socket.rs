use crate::{Request, commands::execute, failure};
use bunode_core::Supervisor;
use nix::{
    fcntl::{Flock, FlockArg},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    unistd::Uid,
};
use serde_json::Value;
use std::{
    fs::{self, DirBuilder, File},
    io::{self, BufReader, BufWriter, Read, Write},
    net::Shutdown,
    os::fd::AsFd,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub fn default_directory() -> PathBuf {
    PathBuf::from(format!("/tmp/bunode-{}", Uid::effective()))
}

fn private_directory(dir: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != Uid::effective().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Bunode control directory must be private to the current user",
        ));
    }
    Ok(())
}

pub struct Server {
    path: PathBuf,
    wake: UnixStream,
    listener: Option<thread::JoinHandle<()>>,
    _lock: Flock<File>,
}

impl Server {
    pub fn bind(dir: &Path, core: Arc<Supervisor>) -> io::Result<Self> {
        private_directory(dir)?;
        let lock_file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        let lock = Flock::lock(lock_file, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, e)| io::Error::from(e))?;
        let path = dir.join("control.sock");
        // Holding the instance lock means any leftover socket is stale.
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let socket = UnixListener::bind(&path)?;
        let (wake, cancel) = UnixStream::pair()?;
        let listener = thread::Builder::new()
            .name("bunode-control".into())
            .spawn(move || {
                let mut fds = [
                    PollFd::new(socket.as_fd(), PollFlags::POLLIN),
                    PollFd::new(cancel.as_fd(), PollFlags::POLLIN),
                ];
                loop {
                    match poll(&mut fds, PollTimeout::NONE) {
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(_) => break,
                        Ok(_) => {}
                    }
                    if !fds[1].revents().unwrap_or(PollFlags::empty()).is_empty() {
                        break;
                    }
                    let Ok((stream, _)) = socket.accept() else {
                        continue;
                    };
                    let core = core.clone();
                    let _ = thread::Builder::new().spawn(move || {
                        let _ = handle(stream, &core);
                    });
                }
            })?;
        Ok(Self {
            path,
            wake,
            listener: Some(listener),
            _lock: lock,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.wake.shutdown(Shutdown::Write);
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn handle(stream: UnixStream, core: &Supervisor) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut bytes = Vec::new();
    const LIMIT: u64 = 64 * 1024;
    (&stream).take(LIMIT + 1).read_to_end(&mut bytes)?;
    let reply = if bytes.len() as u64 > LIMIT {
        failure("invalid_request", "Request too large")
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(request) => execute(core, request),
            Err(error) => failure("invalid_request", error),
        }
    };
    let mut out = BufWriter::new(stream);
    serde_json::to_writer(&mut out, &reply)?;
    out.flush()
}

/// Launch the specific app that shipped this helper, including when the
/// executable was found through a symlink on PATH.
pub fn open_host(helper: &Path) -> io::Result<()> {
    let helper = helper.canonicalize()?;
    let app = helper
        .ancestors()
        .nth(3)
        .filter(|app| {
            app.extension().is_some_and(|ext| ext == "app")
                && helper.starts_with(app.join("Contents/Helpers"))
        })
        .ok_or_else(|| io::Error::other("Use the bunode helper installed inside Bunode.app"))?;
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-g", "-j"])
        .arg(app)
        .args(["--args", "--bunode-control-launch"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "Could not open the app containing this helper",
        ))
    }
}

pub fn connect_or_launch(
    dir: &Path,
    launch: impl FnOnce() -> io::Result<()>,
) -> io::Result<UnixStream> {
    private_directory(dir)?;
    let path = dir.join("control.sock");
    let unavailable = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    };
    match UnixStream::connect(&path) {
        Err(e) if unavailable(&e) => {}
        result => return result,
    }
    launch()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(&path) {
            Err(e) if unavailable(&e) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("Bunode control endpoint unavailable: {e}"),
                ));
            }
            Ok(stream) => return Ok(stream),
        }
    }
}

pub fn send(stream: UnixStream, request: &Request) -> io::Result<Value> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    serde_json::to_writer(&stream, request)?;
    stream.shutdown(Shutdown::Write)?;
    Ok(serde_json::from_reader(BufReader::new(stream))?)
}
