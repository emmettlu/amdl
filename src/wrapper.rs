pub mod install;

use crate::{config::Config, fairplay};
use anyhow::{Context, Result, anyhow, bail, ensure};
use command_group::{CommandGroup, GroupChild};
use ntex::client::{
    Client,
    error::{ClientError, ConnectError},
};
use ntex::{
    http::StatusCode,
    rt::{
        signals::{Signal, signal},
        spawn_blocking,
    },
    time::{sleep, timeout},
};
use serde::{Deserialize, Serialize};
use sonic_rs::LazyValue;
use std::{
    fs::File,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4},
    num::NonZeroU16,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use url::Url;

#[derive(Deserialize)]
struct Reply<T> {
    code: i64,
    msg: Option<Box<str>>,
    data: Option<T>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    #[serde(default)]
    regions: Vec<Box<str>>,
    #[serde(default)]
    name: Box<str>,
    ready: Option<bool>,
    client_count: Option<usize>,
}

#[derive(Deserialize)]
struct Manifest {
    m3u8: Box<str>,
}

async fn get<T>(
    client: &Client,
    url: &Url,
    decode: impl FnOnce(&[u8], StatusCode) -> Result<T>,
) -> Result<T> {
    let response = client
        .get(url.as_str())
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|error| match &*error {
            ClientError::Connect(ConnectError::Disconnected(Some(source)))
                if source.kind() == io::ErrorKind::ConnectionRefused =>
            {
                io::Error::new(source.kind(), source.to_string()).into()
            }
            _ => anyhow!("{error}"),
        })?;
    let code = response.status();
    let body = response
        .body()
        .limit(8 << 20)
        .timeout(Duration::from_secs(15))
        .await
        .map_err(|e| anyhow!("{e}"))?;
    decode(&body, code)
}

fn parse_reply<'a, T: Deserialize<'a>>(body: &'a [u8], code: StatusCode) -> Result<T> {
    let reply: Reply<T> = sonic_rs::from_slice(body)
        .with_context(|| format!("invalid wrapper response (HTTP {code})"))?;
    if !code.is_success() || reply.code != 0 {
        if let Some(msg) = reply.msg.filter(|msg| !msg.is_empty()) {
            bail!("wrapper HTTP {code}: {msg}");
        }
        bail!("wrapper HTTP {code} (code {})", reply.code);
    }
    reply.data.context("wrapper returned no data")
}

pub fn url(config: &Config) -> Result<Url> {
    let url = Url::parse(&config.wrapper).context("invalid wrapper URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "expected HTTP wrapper URL"
    );
    Ok(url)
}

fn endpoint(base: &Url, route: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .expect("HTTP URL has path segments")
        .pop_if_empty()
        .push(route);
    url
}

pub async fn status(base: &Url, client: &Client) -> Result<Option<Status>> {
    match get(client, &endpoint(base, "status"), |body, code| {
        parse_reply::<Status>(body, code)
    })
    .await
    {
        Ok(status) => Ok(Some(status)),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|source| source.kind() == io::ErrorKind::ConnectionRefused) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn manifest(base: &Url, client: &Client, id: &str) -> Result<Url> {
    let mut url = endpoint(base, "m3u8");
    url.query_pairs_mut().append_pair("adamId", id);
    let reply = get(client, &url, |body, code| {
        parse_reply::<Manifest>(body, code)
    })
    .await
    .context("wrapper manifest request")?;
    Ok(url.join(&reply.m3u8)?)
}

pub(crate) async fn key(base: &Url, client: &Client, id: &str, uri: &str) -> Result<fairplay::Key> {
    let mut url = endpoint(base, "key");
    let id = if uri == fairplay::PREFETCH_URI {
        "0"
    } else {
        id
    };
    url.query_pairs_mut()
        .append_pair("adamId", id)
        .append_pair("uri", uri)
        .append_pair("format", "aes128cbc");
    get(client, &url, |body, code| {
        fairplay::Key::parse(&parse_reply::<LazyValue<'_>>(body, code)?)
    })
    .await
    .context("wrapper FairPlay key request")
}

async fn runtime(config: &Config, client: &Client) -> Result<Command> {
    let path = match &config.wrapper_runtime {
        Some(path) => path.clone(),
        None => install::run(None, config.download_concurrency, client).await?,
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve wrapper runtime {}", path.display()))?;
    let mut command = Command::new(&path);
    command.current_dir(
        path.parent()
            .context("wrapper runtime has no parent directory")?,
    );
    command.arg("--base-dir").arg(&config.wrapper_data_dir);
    Ok(command)
}

pub async fn login(config: &Config, client: &Client, username: &str) -> Result<()> {
    ensure!(
        !username.is_empty() && !username.contains([':', '\0', '\r', '\n']),
        "invalid username"
    );
    let mut command = runtime(config, client).await?;
    let password = rpassword::prompt_password("Apple ID password: ")?;
    ensure!(
        !password.is_empty() && !password.contains(['\0', '\r', '\n']),
        "invalid password"
    );
    let exit = command
        .arg("--login")
        .arg(format!("{username}:{password}"))
        .status()?;
    ensure!(exit.success(), "wrapper login failed ({exit})");
    Ok(())
}

async fn run_command(
    config: &Config,
    client: &Client,
    port: NonZeroU16,
    allow_qemu: bool,
) -> Result<Command> {
    let mut command = runtime(config, client).await?;
    let qemu = Path::new(command.get_program())
        .file_stem()
        .is_some_and(|name| name == "wrapper-lite-qemu");
    ensure!(
        allow_qemu || !qemu,
        "start wrapper-lite-qemu with `amdl wrapper run` and leave wrapper_runtime unset"
    );
    let flag = if qemu { "--host-port" } else { "--port" };
    command.args(["--host", "127.0.0.1", flag, &port.to_string()]);
    let log = Config::open_log()?;
    command.stdout(log.try_clone()?).stderr(log);
    Ok(command)
}

pub async fn run(config: &Config, base: &Url, client: &Client) -> Result<()> {
    let mut command = run_command(config, client, local_port(base)?, true).await?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).context("cannot start wrapper runtime")
    }
    #[cfg(not(unix))]
    {
        let exit = command.status()?;
        ensure!(exit.success(), "wrapper runtime failed ({exit})");
        Ok(())
    }
}

fn local_port(url: &Url) -> Result<NonZeroU16> {
    ensure!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "a local wrapper requires a plain http://127.0.0.1:<port> URL"
    );
    url.port_or_known_default()
        .and_then(NonZeroU16::new)
        .context("invalid wrapper port")
}

pub async fn shutdown_signal() -> Result<()> {
    loop {
        let signals = signal().await.context("signal handler stopped")?;
        if signals
            .iter()
            .any(|sig| matches!(sig, Signal::Int | Signal::Term))
        {
            return Ok(());
        }
    }
}

pub struct Managed(Option<GroupChild>);

impl Managed {
    pub async fn start(config: &Config, base: &Result<Url>, client: &Client) -> Result<Self> {
        if config.wrapper_runtime.is_none() {
            return Ok(Self(None));
        }
        let base = base.as_ref().map_err(|error| anyhow!("{error:#}"))?;
        let port = local_port(base)?;
        let command = run_command(config, client, port, false).await?;
        Self::launch(base, client, command, port).await
    }

    pub async fn interactive(
        config: &Config,
        base: &Url,
        client: &Client,
        mut log: &File,
    ) -> Result<Self> {
        let port = local_port(base)?;
        if status(base, client).await?.is_some() {
            writeln!(log, "Using the running wrapper.")?;
            return Ok(Self(None));
        }
        let command = run_command(config, client, port, true).await?;
        Self::launch(base, client, command, port).await
    }

    async fn launch(
        base: &Url,
        client: &Client,
        mut command: Command,
        port: NonZeroU16,
    ) -> Result<Self> {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port.get());
        drop(std::net::TcpListener::bind(addr).context("managed wrapper port is unavailable")?);
        let child = command
            .stdin(Stdio::null())
            .group_spawn()
            .context("cannot start wrapper runtime")?;
        let mut managed = Self(Some(child));
        let child = managed.0.as_mut().unwrap();
        timeout(Duration::from_secs(60), async {
            loop {
                if let Some(exit) = child.try_wait()? {
                    bail!("wrapper runtime exited before startup ({exit})");
                }
                let probe = timeout(Duration::from_secs(2), status(base, client)).await;
                if matches!(probe, Ok(Ok(Some(_)))) && child.try_wait()?.is_none() {
                    return Ok(());
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .map_err(|_| anyhow!("wrapper runtime startup timed out"))??;
        Ok(managed)
    }

    pub async fn wait_for_exit(&mut self) -> Result<()> {
        let Some(child) = &mut self.0 else {
            return std::future::pending().await;
        };
        loop {
            if let Some(exit) = child.try_wait()? {
                bail!("wrapper runtime exited ({exit})");
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    pub async fn close(mut self) {
        #[cfg(unix)]
        {
            use command_group::{Signal, UnixChildExt};
            if let Some(child) = &mut self.0
                && child.signal(Signal::SIGTERM).is_ok()
            {
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        self.0 = None;
                        return;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            }
        }
        let reap = Self(self.0.take());
        if reap.0.is_some() {
            let _ = spawn_blocking(move || drop(reap)).await;
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
