use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::NamedTempFile;

/// Drops copied tags and chapters, and keeps ffmpeg from writing its own
/// encoder tags.
const NO_TAGS: [&str; 8] = [
    "-map_metadata",
    "-1",
    "-map_chapters",
    "-1",
    "-fflags",
    "+bitexact",
    "-flags:a",
    "+bitexact",
];

pub fn encode(
    ffmpeg: &Path,
    level: u8,
    remove_tags: bool,
    source: &Path,
    parent: &Path,
) -> io::Result<NamedTempFile> {
    let level = level.to_string();
    let mut args = vec!["-map", "0:a:0"];
    if remove_tags {
        args.extend(NO_TAGS);
    } else {
        args.extend([
            "-map",
            "0:v:0?",
            "-map_metadata",
            "0",
            "-c:v",
            "copy",
            "-disposition:v",
            "attached_pic",
        ]);
    }
    args.extend(["-c:a", "flac", "-compression_level", &level, "-f", "flac"]);
    run(ffmpeg, source, &args, parent)
}

/// Rewrites an MP4 without tags, copying the audio stream unchanged.
pub fn strip_tags(ffmpeg: &Path, source: &Path, parent: &Path) -> io::Result<NamedTempFile> {
    let mut args = vec!["-map", "0:a:0", "-c", "copy"];
    args.extend(NO_TAGS);
    args.extend(["-f", "mp4"]);
    run(ffmpeg, source, &args, parent)
}

fn run(
    ffmpeg: &Path,
    source: &Path,
    args: &[&str],
    parent: &Path,
) -> io::Result<NamedTempFile> {
    let staged = NamedTempFile::new_in(parent)?;
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(source)
        .args(args.iter().map(OsStr::new))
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
