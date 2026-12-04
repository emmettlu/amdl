use crate::{config::Config, fairplay, wrapper_install};
use anyhow::{Context, Result, anyhow, bail, ensure};
use command_group::{CommandGroup, GroupChild};
use ntex::client::{
    Client,
    error::{ClientError, ConnectError},
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use url::Url;

#[derive(Deserialize)]
struct Reply<T> {
    code: i64,
    #[serde(default, deserialize_with = "message")]
    msg: Box<str>,
    data: Option<T>,
}

fn message<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Box<str>, D::Error> {
    Ok(Option::<Box<str>>::deserialize(deserializer)?.unwrap_or_default())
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

async fn get<T: serde::de::DeserializeOwned>(client: &Client, url: &Url) -> Result<T> {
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
    let reply: Reply<T> = sonic_rs::from_slice(&body)
        .with_context(|| format!("invalid wrapper response (HTTP {code})"))?;
    if !code.is_success() || reply.code != 0 {
        if reply.msg.is_empty() {
            bail!("wrapper HTTP {code} (code {})", reply.code);
        }
        bail!("wrapper HTTP {code}: {}", reply.msg);
    }
    reply.data.context("wrapper returned no data")
}

fn endpoint(config: &Config, route: &str) -> Result<Url> {
    let mut endpoint = Url::parse(&config.wrapper).context("invalid wrapper URL")?;
    ensure!(
        matches!(endpoint.scheme(), "http" | "https"),
        "expected HTTP wrapper URL"
    );
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    endpoint
        .path_segments_mut()
        .map_err(|_| anyhow!("invalid wrapper URL"))?
        .pop_if_empty()
        .push(route);
    Ok(endpoint)
}

pub async fn status(config: &Config) -> Result<Option<Status>> {
    match get(&Client::new(), &endpoint(config, "status")?).await {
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

pub async fn manifest(config: &Config, client: &Client, id: &str) -> Result<Url> {
    let mut url = endpoint(config, "m3u8")?;
    url.query_pairs_mut().append_pair("adamId", id);
    let reply: Manifest = get(client, &url)
        .await
        .context("wrapper manifest request")?;
    Ok(url.join(&reply.m3u8)?)
}

pub async fn key(config: &Config, client: &Client, id: &str, uri: &str) -> Result<fairplay::Key> {
    let mut url = endpoint(config, "key")?;
    let id = if uri == fairplay::PREFETCH_URI {
        "0"
    } else {
        id
    };
    url.query_pairs_mut()
        .append_pair("adamId", id)
        .append_pair("uri", uri)
        .append_pair("format", "aes128cbc");
    let data = get(client, &url)
        .await
        .context("wrapper FairPlay key request")?;
    fairplay::Key::parse(&data)
}

async fn runtime(config: &Config) -> Result<Command> {
    let default_path;
    let path = if let Some(path) = config.wrapper_runtime.as_deref() {
        path
    } else {
        default_path = wrapper_install::install(None, config.download_concurrency).await?;
        &default_path
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve wrapper runtime {}", path.display()))?;
    let mut command = Command::new(&path);
    // The launcher finds rootfs and other assets relative to its directory.
    command.current_dir(
        path.parent()
            .context("wrapper runtime has no parent directory")?,
    );
    command.arg("--base-dir").arg(&config.wrapper_data_dir);
    Ok(command)
}

pub async fn login(config: &Config, username: &str) -> Result<()> {
    ensure!(
        !username.is_empty() && !username.contains([':', '\0', '\r', '\n']),
        "invalid username"
    );
    let mut command = runtime(config).await?;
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

async fn run_command(config: &Config) -> Result<(Command, u16)> {
    let port = local_port(config)?;
    let mut command = runtime(config).await?;
    let port_flag = if is_qemu(command.get_program().as_ref()) {
        "--host-port"
    } else {
        "--port"
    };
    command.args(["--host", "127.0.0.1", port_flag, &port.to_string()]);
    Ok((command, port))
}

pub async fn run(config: &Config) -> Result<()> {
    let (mut command, _) = run_command(config).await?;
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

fn is_qemu(path: &Path) -> bool {
    path.file_stem()
        .is_some_and(|name| name == "wrapper-lite-qemu")
}

fn local_port(config: &Config) -> Result<u16> {
    let url = Url::parse(&config.wrapper)?;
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
    let port = url
        .port_or_known_default()
        .context("missing wrapper port")?;
    ensure!(port != 0, "invalid wrapper port");
    Ok(port)
}

pub struct Managed(GroupChild);

impl Managed {
    pub async fn start(config: &Config) -> Result<Option<Self>> {
        if config.wrapper_runtime.is_none() {
            return Ok(None);
        }
        let (mut command, port) = run_command(config).await?;
        ensure!(
            !is_qemu(command.get_program().as_ref()),
            "start wrapper-lite-qemu with `amdl wrapper run` and leave wrapper_runtime unset"
        );
        command.stdout(Stdio::null());
        Self::launch(config, command, port).await.map(Some)
    }

    pub async fn interactive(config: &Config) -> Result<Option<Self>> {
        local_port(config)?;
        if status(config).await?.is_some() {
            eprintln!("Using the running wrapper.");
            return Ok(None);
        }
        let (command, port) = run_command(config).await?;
        Self::launch(config, command, port).await.map(Some)
    }

    async fn launch(config: &Config, mut command: Command, port: u16) -> Result<Self> {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        drop(std::net::TcpListener::bind(addr).context("managed wrapper port is unavailable")?);
        let child = command
            .stdin(Stdio::null())
            .group_spawn()
            .context("cannot start wrapper runtime")?;
        let mut managed = Self(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(exit) = managed.0.try_wait()? {
                bail!("wrapper runtime exited before startup ({exit})");
            }
            if matches!(status(config).await, Ok(Some(_))) && managed.0.try_wait()?.is_none() {
                return Ok(managed);
            }
            ensure!(
                Instant::now() < deadline,
                "wrapper runtime startup timed out"
            );
            ntex::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub async fn wait_for_exit(&mut self) -> Result<()> {
        loop {
            if let Some(exit) = self.0.try_wait()? {
                bail!("wrapper runtime exited ({exit})");
            }
            ntex::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use command_group::{Signal, UnixChildExt};
            if self.0.signal(Signal::SIGTERM).is_ok() {
                let deadline = Instant::now() + Duration::from_millis(500);
                while Instant::now() < deadline {
                    if matches!(self.0.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
