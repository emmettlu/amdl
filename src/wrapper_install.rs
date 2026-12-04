use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    fs::File,
    io::{self, BufRead, BufReader, Seek},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

const WRAPPER_DIR: &str = ".wrapper";
#[cfg(windows)]
const LAUNCHER: &str = "wrapper-lite-qemu.exe";
#[cfg(not(windows))]
const LAUNCHER: &str = "wrapper-lite-qemu";

struct Package {
    id: &'static str,
    sha256: &'static str,
}

fn package(os: &str, arch: &str) -> Result<Package> {
    // AMDL-Web/wrapper build-lite run 41657138092, commit 8885e67.
    let (id, sha256) = match (os, arch) {
        ("macos", "aarch64") => (
            "13240187551",
            "fb3136b35b3715d03ddc192bbaf99a98704be87c8019afe61dc67596de72a9bb",
        ),
        ("linux", "x86_64") => (
            "13240596837",
            "c31aa966932a07264a80808d7ffe64b3724dd1e6b492a8d0909fd50451efd8ba",
        ),
        ("linux", "aarch64") => (
            "13239713254",
            "28c4c798d9392c146d4275f123410aa488f34e6aa9a731bef4b80ab578b66cfc",
        ),
        ("windows", "x86_64") => (
            "13239413294",
            "1dac92d4b93ee2cb4a2c45aa68afbf17ef3f777557760ff5f333a5485eee7904",
        ),
        _ => bail!("no upstream wrapper-lite-qemu package for {os}/{arch}"),
    };
    Ok(Package { id, sha256 })
}

pub fn default_launcher() -> PathBuf {
    let root = Path::new(WRAPPER_DIR);
    let legacy = root.join(LAUNCHER);
    if legacy.is_file() {
        legacy
    } else {
        root.join("runtime").join(LAUNCHER)
    }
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
fn restore_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = path.metadata()?.permissions();
    permissions.set_mode(permissions.mode() | 0o100);
    fs::set_permissions(path, permissions)
}

fn download(package: &Package, path: &Path) -> Result<()> {
    const MAX_ATTEMPTS: u64 = 3;
    let endpoint = format!(
        "repos/AMDL-Web/wrapper/actions/artifacts/{}/zip",
        package.id
    );
    eprintln!(
        "Downloading wrapper-lite-qemu for {}/{}...",
        env::consts::OS,
        env::consts::ARCH
    );
    let mut attempt = 1;
    loop {
        let output = Command::new("gh")
            .args(["api", &endpoint])
            .stdout(File::create(path)?)
            .output()
            .context("cannot run GitHub CLI (gh); install it or supply --archive")?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let status = stderr.lines().find_map(|line| {
            let (_, code) = line.trim_end().strip_suffix(')')?.rsplit_once("(HTTP ")?;
            code.parse::<u16>().ok()
        });
        if let Some(status @ (408 | 429 | 500..=599)) = status
            && attempt < MAX_ATTEMPTS
        {
            let delay = 1 << attempt;
            eprintln!(
                "GitHub artifact download failed (HTTP {}). Retrying in {delay}s ({}/{MAX_ATTEMPTS}).",
                status,
                attempt + 1
            );
            thread::sleep(Duration::from_secs(delay));
            attempt += 1;
            continue;
        }
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "GitHub artifact download failed ({}). Use --archive with the artifact ZIP.",
                output.status
            );
        }
        bail!("GitHub artifact download failed. Use --archive with the artifact ZIP.\n{detail}");
    }
}

pub fn install(archive: Option<&Path>) -> Result<PathBuf> {
    let package = package(env::consts::OS, env::consts::ARCH)?;
    let launcher = default_launcher();
    if launcher.is_file() {
        validate_layout(launcher.parent().context("missing runtime directory")?)?;
        return Ok(launcher);
    }

    let root = Path::new(WRAPPER_DIR);
    let destination = root.join("runtime");
    ensure!(
        !destination.exists(),
        "existing runtime directory is incomplete"
    );
    ensure!(
        !root.join("qemu").exists(),
        "existing runtime state is incomplete"
    );
    fs::create_dir_all(root)?;
    let staging = tempfile::tempdir_in(root)?;
    let downloaded = staging.path().join("package.zip");
    let archive = match archive {
        Some(path) => path,
        None => {
            download(&package, &downloaded)?;
            &downloaded
        }
    };
    let mut file = BufReader::new(File::open(archive)?);
    let mut sha256 = Sha256::new();
    loop {
        let bytes = file.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        sha256.update(bytes);
        let len = bytes.len();
        file.consume(len);
    }
    ensure!(
        hex::encode(sha256.finalize()) == package.sha256,
        "wrapper archive SHA-256 mismatch"
    );
    file.rewind()?;
    let unpacked = staging.path().join("runtime");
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

    fs::rename(&unpacked, &destination).context("cannot publish the wrapper runtime")?;
    Ok(destination.join(LAUNCHER))
}
