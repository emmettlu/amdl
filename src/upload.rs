use crate::{config::Config, netease};
use anyhow::{Context, Result, anyhow, ensure};
use futures_util::future::join;
use ntex::{client::Client, rt::spawn_blocking};
use serde::{Deserialize, Serialize};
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

#[derive(Serialize, Deserialize)]
struct Job {
    path: OsString,
    retry_delay_secs: u32,
    max_retries: u32,
}

impl Job {
    fn new(config: &Config, path: OsString) -> Self {
        Self {
            path,
            retry_delay_secs: config.netease_retry_delay_secs,
            max_retries: config.netease_max_retries,
        }
    }
}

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

pub(crate) async fn enqueue(config: &Config, path: &Path) {
    let job = Job::new(config, path.as_os_str().to_owned());
    let result = spawn_blocking(move || send(job))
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

fn send(mut job: Job) -> Result<()> {
    ensure!(
        CLI.load(Ordering::Relaxed),
        "background upload requires the amdl upload worker"
    );
    job.path = std::path::absolute(&job.path)?.into_os_string();
    let mut line = sonic_rs::to_vec(&job)?;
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
    let (sender, receiver) = async_channel::unbounded::<Job>();
    let read = spawn_blocking(move || {
        for line in io::stdin().lock().split(b'\n') {
            let line = line?;
            let job = sonic_rs::from_slice(&line).or_else(|_| {
                sonic_rs::from_slice(&line).map(|path| Job::new(&Config::default(), path))
            })?;
            sender.try_send(job)?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let upload = async {
        let client = Client::new();
        while let Ok(job) = receiver.recv().await {
            let path = Path::new(&job.path);
            let result =
                netease::upload_with_retry(&client, path, job.retry_delay_secs, job.max_retries)
                    .await;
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
