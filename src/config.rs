use serde::Deserialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(alias = "to_flac")]
    pub to_flac: bool,
    pub flac_compression_level: u8,
    pub wrapper: String,
    pub wrapper_runtime: Option<PathBuf>,
    pub wrapper_data_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub ffmpeg: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            to_flac: false,
            flac_compression_level: 5,
            wrapper: "http://127.0.0.1:12340".into(),
            wrapper_runtime: None,
            wrapper_data_dir: "/data".into(),
            downloads_dir: "downloads".into(),
            ffmpeg: "ffmpeg".into(),
        }
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let config: Self = toml::from_str(&fs::read_to_string(path)?).map_err(io::Error::other)?;
        if config.flac_compression_level > 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "flac_compression_level must be 0..=8",
            ));
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn compression_levels_are_validated_at_load() {
        for (level, valid) in [
            ("-1", false),
            ("0", true),
            ("5", true),
            ("8", true),
            ("9", false),
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            writeln!(file, "flac_compression_level = {level}").unwrap();
            assert_eq!(Config::load(Some(file.path())).is_ok(), valid);
        }
        assert!(!Config::load(None).unwrap().to_flac);
    }
}
