use std::{
    io,
    path::Path,
    process::{Command, Stdio},
};

/// Encode in the destination directory so publication cannot expose a partial file.
pub fn encode(ffmpeg: &Path, level: u8, source: &Path, destination: &Path) -> io::Result<()> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staged = tempfile::NamedTempFile::new_in(parent)?;
    let output = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-threads:a",
            "1",
            "-i",
        ])
        .arg(source)
        .args([
            "-map",
            "0:a:0",
            "-map",
            "0:v:0?",
            "-map_metadata",
            "0",
            "-c:v",
            "copy",
            "-disposition:v",
            "attached_pic",
            "-c:a",
            "flac",
            "-threads:a",
            "1",
            "-compression_level",
        ])
        .arg(level.to_string())
        .args(["-f", "flac"])
        .arg(staged.path())
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    staged.as_file().sync_all()?;
    staged.persist_noclobber(destination)?;
    Ok(())
}
