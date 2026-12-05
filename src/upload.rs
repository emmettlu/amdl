use crate::{config::Config, netease};
use anyhow::{Context, Result, anyhow, ensure};
use futures_util::future::join;
use ntex::{client::Client, rt::spawn_blocking};
use std::{
    ffi::OsString,
    io::{self, BufRead, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const WORKER_ARG: &str = "--upload-worker";

static CLI: AtomicBool = AtomicBool::new(false);
static WORKER: Mutex<Option<Child>> = Mutex::new(None);

pub fn handle_cli() -> Result<bool> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == WORKER_ARG)
    {
        run()?;
        return Ok(true);
    }
    CLI.store(true, Ordering::Relaxed);
    Ok(false)
}

pub(crate) async fn enqueue(path: &Path) {
    let owned = path.to_owned();
    let result = spawn_blocking(move || send(&owned))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
    if let Err(error) = result
        && let Ok(mut log) = Config::open_log()
    {
        let _ = writeln!(
            log,
            "NetEase enqueue failed for {}: {error:#}",
            path.display()
        );
    }
}

fn send(path: &Path) -> Result<()> {
    ensure!(
        CLI.load(Ordering::Relaxed),
        "background upload requires the amdl upload worker"
    );
    let path = std::path::absolute(path)?;
    let mut line = sonic_rs::to_vec(path.as_os_str())?;
    line.push(b'\n');
    let mut worker = WORKER
        .lock()
        .map_err(|_| anyhow!("upload worker lock poisoned"))?;
    if let Some(child) = worker.as_mut()
        && child.try_wait()?.is_some()
    {
        *worker = None;
    }
    if worker.is_none() {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(WORKER_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Config::open_log().map_or_else(|_| Stdio::null(), Stdio::from));
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        {
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            std::os::windows::process::CommandExt::creation_flags(
                &mut command,
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            );
        }
        *worker = Some(command.spawn().context("start NetEase upload worker")?);
    }
    worker
        .as_mut()
        .and_then(|child| child.stdin.as_mut())
        .context("NetEase upload worker has no stdin")?
        .write_all(&line)
        .context("queue NetEase upload")
}

#[ntex::main(thread_pool = 2)]
async fn run() -> Result<()> {
    let (sender, receiver) = async_channel::unbounded::<OsString>();
    let read = spawn_blocking(move || {
        for line in io::stdin().lock().split(b'\n') {
            sender.try_send(sonic_rs::from_slice(&line?)?)?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let upload = async {
        let client = Client::new();
        while let Ok(path) = receiver.recv().await {
            let path = Path::new(&path);
            let result = netease::upload(&client, path).await;
            if let Ok(mut log) = Config::open_log() {
                let _ = match result {
                    Ok(()) => writeln!(log, "NetEase upload complete for {}", path.display()),
                    Err(error) => writeln!(
                        log,
                        "NetEase upload failed for {}: {error:#}",
                        path.display()
                    ),
                };
            }
        }
    };
    join(read, upload).await.0?
}
