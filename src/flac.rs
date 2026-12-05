use std::{
    io,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::NamedTempFile;

pub fn encode(ffmpeg: &Path, level: u8, source: &Path, parent: &Path) -> io::Result<NamedTempFile> {
    let staged = NamedTempFile::new_in(parent)?;
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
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
            "-compression_level",
        ])
        .arg(level.to_string())
        .args(["-f", "flac"])
        .arg(staged.path())
        .stdout(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(staged)
}
