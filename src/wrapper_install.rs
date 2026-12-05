use crate::config::Config;
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{StreamExt, stream};
use ntex::{
    client::{Client, ClientResponse},
    http::header,
    rt::spawn_blocking,
    time::timeout,
    util::select,
};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    cell::Cell,
    env, fs,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    num::NonZeroUsize,
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use url::Url;

const WRAPPER_DIR: &str = ".wrapper";
const WRAPPER_RELEASE: &str =
    "https://github.com/emmettlu/amdl/releases/download/wrapper-lite-qemu-8885e67ac96b";
const DOWNLOAD_IDLE: Duration = Duration::from_secs(45);
const MIB: f64 = (1 << 20) as f64;
#[cfg(windows)]
const LAUNCHER: &str = "wrapper-lite-qemu.exe";
#[cfg(not(windows))]
const LAUNCHER: &str = "wrapper-lite-qemu";

struct Package {
    platform: &'static str,
    size: u64,
    sha256: &'static str,
}

fn package() -> Result<Package> {
    let (platform, size, sha256) = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => (
            "macos-aarch64",
            86586876,
            "fb3136b35b3715d03ddc192bbaf99a98704be87c8019afe61dc67596de72a9bb",
        ),
        ("linux", "x86_64") => (
            "linux-x86_64",
            84286416,
            "c31aa966932a07264a80808d7ffe64b3724dd1e6b492a8d0909fd50451efd8ba",
        ),
        ("linux", "aarch64") => (
            "linux-aarch64",
            84111722,
            "28c4c798d9392c146d4275f123410aa488f34e6aa9a731bef4b80ab578b66cfc",
        ),
        ("windows", "x86_64") => (
            "windows-x86_64",
            157825409,
            "1dac92d4b93ee2cb4a2c45aa68afbf17ef3f777557760ff5f333a5485eee7904",
        ),
        (os, arch) => bail!("no upstream wrapper-lite-qemu package for {os}/{arch}"),
    };
    Ok(Package {
        platform,
        size,
        sha256,
    })
}

fn launcher_in(root: &Path) -> Option<PathBuf> {
    [root.join(LAUNCHER), root.join("runtime").join(LAUNCHER)]
        .into_iter()
        .find(|path| path.is_file())
}

pub async fn install(
    archive: Option<&Path>,
    concurrency: NonZeroUsize,
    client: &Client,
) -> Result<PathBuf> {
    let local = Path::new(WRAPPER_DIR);
    if let Some(launcher) = launcher_in(local) {
        return Ok(launcher);
    }
    let root = if let Some(home) = env::home_dir() {
        let root = home.join(local);
        if let Some(launcher) = launcher_in(&root) {
            return Ok(launcher);
        }
        root
    } else {
        local.to_path_buf()
    };
    let destination = root.join("runtime");
    if destination.exists() {
        validate_layout(&destination).context("existing runtime directory is incomplete")?;
        return Ok(destination.join(LAUNCHER));
    }
    ensure!(
        !root.join("qemu").exists(),
        "existing runtime state is incomplete"
    );
    let package = package()?;
    fs::create_dir_all(&root)?;
    let staging = tempfile::tempdir_in(&root)?;
    let archive = match archive {
        Some(path) => path.to_owned(),
        None => {
            let path = staging.path().join("package.zip");
            select(async {
                crate::shutdown_signal().await?;
                bail!("wrapper download interrupted")
            }, download(client, &package, &path, concurrency)).await.into_inner().context(
                "wrapper download failed; use `amdl wrapper install --archive <zip>` to install a local copy"
            )?;
            path
        }
    };
    spawn_blocking(move || unpack(&archive, &package, staging.path(), &destination)).await?
}

async fn download(
    client: &Client,
    package: &Package,
    path: &Path,
    concurrency: NonZeroUsize,
) -> Result<()> {
    let url = Url::parse(&format!(
        "{WRAPPER_RELEASE}/wrapper-lite-qemu-{}.zip",
        package.platform
    ))?;
    let total_mib = package.size as f64 / MIB;
    let mut log = Config::open_log()?;
    log.write_all(
        format!(
            "Downloading wrapper-lite-qemu for {}/{} ({total_mib:.1} MiB)...\n",
            env::consts::OS,
            env::consts::ARCH,
        )
        .as_bytes(),
    )?;
    let response = client
        .get(url.as_str())
        .timeout(DOWNLOAD_IDLE)
        .send()
        .await
        .map_err(|e| anyhow!("{e}"))
        .context("resolve wrapper archive URL")?;
    ensure!(
        response.status().is_redirection(),
        "wrapper archive lookup returned HTTP {}",
        response.status()
    );
    let archive_url = Cow::Owned(redirect(&url, &response)?);
    drop(response);
    let parts = concurrency
        .get()
        .min(package.size.div_ceil(1 << 20) as usize)
        .min(64);
    download_parts(
        client,
        &archive_url,
        package.size,
        path,
        NonZeroUsize::new(parts).context("wrapper archive is empty")?,
        &log,
    )
    .await
}

fn redirect(url: &Url, response: &ClientResponse) -> Result<Url> {
    let location = response
        .header(header::LOCATION)
        .context("missing redirect location")?;
    let next = url
        .join(location.to_str()?)
        .map_err(|_| anyhow!("invalid download redirect"))?;
    ensure!(
        next.scheme() == "https",
        "wrapper download redirect requires HTTPS"
    );
    Ok(next)
}

async fn download_parts(
    client: &Client,
    url: &Url,
    size: u64,
    path: &Path,
    concurrency: NonZeroUsize,
    log: &File,
) -> Result<()> {
    ensure!(size > 0, "wrapper archive is empty");
    File::create(path)?.set_len(size)?;
    let parts = size.min(concurrency.get() as u64);
    let part_size = size / parts;
    let remainder = size % parts;
    let progress = Cell::new((0, Instant::now()));
    let mut pending = stream::iter(0..parts)
        .map(|index| {
            let progress = &progress;
            async move {
                let start = index * part_size + index.min(remainder);
                let end = start + part_size + u64::from(index < remainder);
                let mut file = OpenOptions::new().write(true).open(path)?;
                file.seek(SeekFrom::Start(start))?;
                download_range(
                    client,
                    url,
                    size,
                    start..end,
                    BufWriter::with_capacity(64 << 10, file),
                    progress,
                    log,
                )
                .await
            }
        })
        .buffer_unordered(parts as usize);
    while let Some(result) = pending.next().await {
        result?;
    }
    Ok(())
}

async fn download_range(
    client: &Client,
    url: &Url,
    size: u64,
    range: Range<u64>,
    mut file: impl Write,
    progress: &Cell<(u64, Instant)>,
    mut log: &File,
) -> Result<()> {
    let mut url = Cow::Borrowed(url);
    let start = range.start;
    let end = range.end - 1;
    let length = range.end - start;
    let requested = format!("bytes={start}-{end}");
    let expected = format!("bytes {start}-{end}/{size}");
    for _ in 0..=4 {
        let response = client
            .get(url.as_str())
            .header(header::RANGE, requested.as_str())
            .timeout(DOWNLOAD_IDLE)
            .send()
            .await
            .map_err(|e| anyhow!("{e}"))
            .with_context(|| {
                format!(
                    "request bytes {start}-{end} from {}",
                    url.host_str().unwrap_or_default()
                )
            })?;
        let status = response.status();
        if status.is_redirection() {
            url = Cow::Owned(redirect(&url, &response)?);
            continue;
        }
        ensure!(
            status.as_u16() == 206,
            "wrapper archive range {start}-{end} from {} returned HTTP {status}",
            url.host_str().unwrap_or_default()
        );
        ensure!(
            response.header(header::CONTENT_RANGE).map(|v| v.as_bytes())
                == Some(expected.as_bytes()),
            "incorrect Content-Range for wrapper archive bytes {start}-{end}"
        );
        let mut payload = response.take_payload();
        let mut bytes = 0u64;
        while let Some(chunk) = timeout(DOWNLOAD_IDLE, payload.next()).await.map_err(|_| {
            anyhow!(
                "no wrapper data for bytes {start}-{end} in {} seconds",
                DOWNLOAD_IDLE.as_secs()
            )
        })? {
            let chunk = chunk.map_err(|e| anyhow!("{e}"))?;
            let count = chunk.len() as u64;
            bytes += count;
            ensure!(
                bytes <= length,
                "wrapper archive range exceeds expected size"
            );
            file.write_all(&chunk)?;
            let (total, mut last_report) = progress.get();
            let total = total + count;
            if last_report.elapsed() >= Duration::from_secs(5) {
                log.write_all(
                    format!(
                        "Wrapper download: {:.1}/{:.1} MiB\n",
                        total as f64 / MIB,
                        size as f64 / MIB,
                    )
                    .as_bytes(),
                )?;
                last_report = Instant::now();
            }
            progress.set((total, last_report));
        }
        ensure!(
            bytes == length,
            "incomplete wrapper archive range {start}-{end} ({bytes} bytes)"
        );
        file.flush()?;
        return Ok(());
    }
    bail!("too many wrapper download redirects")
}

fn validate_layout(directory: &Path) -> Result<()> {
    for path in [
        directory.join(LAUNCHER),
        directory.join("qemu/vmlinuz-lite-qemu"),
        directory.join("qemu/lite-initramfs.cpio.gz"),
        directory.join("qemu/data.img"),
    ] {
        ensure!(path.is_file(), "missing runtime file {}", path.display());
    }
    Ok(())
}

#[cfg(unix)]
fn restore_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = path.metadata()?.permissions();
    permissions.set_mode(permissions.mode() | 0o100);
    fs::set_permissions(path, permissions)
}

fn unpack(
    archive: &Path,
    package: &Package,
    staging: &Path,
    destination: &Path,
) -> Result<PathBuf> {
    let mut file = BufReader::with_capacity(128 << 10, File::open(archive)?);
    let mut sha256 = Sha256::new();
    loop {
        let bytes = file.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        sha256.update(bytes);
        let length = bytes.len();
        file.consume(length);
    }
    ensure!(
        hex::encode(sha256.finalize()) == package.sha256,
        "wrapper archive SHA-256 mismatch"
    );
    file.rewind()?;
    let unpacked = staging.join("runtime");
    fs::create_dir(&unpacked)?;
    zip::ZipArchive::new(file)?.extract(&unpacked)?;
    validate_layout(&unpacked)?;

    #[cfg(unix)]
    {
        restore_executable(&unpacked.join(LAUNCHER))?;
        let qemu = unpacked.join("qemu/bin/qemu-system-x86_64");
        if qemu.is_file() {
            restore_executable(&qemu)?;
        }
    }

    if let Err(error) = fs::rename(&unpacked, destination) {
        if !destination.is_dir() {
            return Err(error).context("cannot publish the wrapper runtime");
        }
        validate_layout(destination).context("cannot publish the wrapper runtime")?;
    }
    Ok(destination.join(LAUNCHER))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntex::{
        time::sleep,
        web::{self, App, HttpRequest, HttpResponse, test},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };

    #[ntex::test]
    async fn downloads_configured_ranges_concurrently_and_preserves_byte_order() -> Result<()> {
        let arrivals = Arc::new(AtomicU8::new(0));
        let server = test::server(async move |_| {
            let arrivals = arrivals.clone();
            App::new().service(web::resource("/").to(async move |request: HttpRequest| {
                let (bit, range, bytes) =
                    match request.headers().get(header::RANGE).map(|v| v.as_bytes()) {
                        Some(b"bytes=0-2") => (1, "bytes 0-2/7", "abc"),
                        Some(b"bytes=3-4") => (2, "bytes 3-4/7", "de"),
                        Some(b"bytes=5-6") => (4, "bytes 5-6/7", "fg"),
                        _ => return HttpResponse::BadRequest().build(),
                    };
                arrivals.fetch_or(bit, Ordering::Relaxed);
                while arrivals.load(Ordering::Relaxed) != 7 {
                    sleep(Duration::from_millis(10)).await;
                }
                if bit == 1 {
                    sleep(Duration::from_millis(100)).await;
                }
                HttpResponse::PartialContent()
                    .header(header::CONTENT_RANGE, range)
                    .body(bytes)
            }))
        });
        let staging = tempfile::tempdir()?;
        let path = staging.path().join("package.zip");
        timeout(
            Duration::from_secs(5),
            download_parts(
                &Client::new(),
                &Url::parse(&server.url("/"))?,
                7,
                &path,
                NonZeroUsize::new(3).unwrap(),
                &tempfile::tempfile()?,
            ),
        )
        .await
        .map_err(|_| anyhow!("concurrent range requests did not complete"))??;
        assert_eq!(fs::read(path)?, b"abcdefg");
        Ok(())
    }
}
