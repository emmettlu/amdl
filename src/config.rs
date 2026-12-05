use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Deserialize;
use std::{
    env, fs,
    fs::{File, OpenOptions},
    io,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, Default, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    #[default]
    Alac,
    Aac,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub download_concurrency: NonZeroUsize,
    pub prefer_dolby: bool,
    pub codec: Codec,
    pub to_flac: bool,
    pub flac_compression_level: u8,
    pub wrapper: Box<str>,
    pub wrapper_runtime: Option<PathBuf>,
    pub wrapper_data_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub upload_to_netease: bool,
    pub netease_retry_delay_secs: u32,
    pub netease_max_retries: u32,
    pub ffmpeg: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            download_concurrency: NonZeroUsize::new(16).unwrap(),
            prefer_dolby: false,
            codec: Codec::default(),
            to_flac: false,
            flac_compression_level: 5,
            wrapper: "http://127.0.0.1:12340".into(),
            wrapper_runtime: None,
            wrapper_data_dir: "/data".into(),
            downloads_dir: "downloads".into(),
            upload_to_netease: false,
            netease_retry_delay_secs: 2,
            netease_max_retries: 5,
            ffmpeg: "ffmpeg".into(),
        }
    }
}

impl Config {
    pub(crate) fn directory() -> Option<PathBuf> {
        env::home_dir().map(|home| home.join(".config").join("amdl"))
    }

    pub fn open_log() -> Result<File> {
        let directory = Self::directory().unwrap_or_else(|| PathBuf::from("."));
        let path = directory.join("amdl.log");
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        fs::create_dir_all(directory)
            .and_then(|()| options.create(true).append(true).open(&path))
            .with_context(|| format!("cannot open log {}", path.display()))
    }

    pub fn load(path: Option<&Path>) -> io::Result<Self> {
        if let Some(path) = path {
            return Self::read(path);
        }
        let Some(directory) = Self::directory() else {
            return Ok(Self::default());
        };
        match Self::read(&directory.join("config.toml")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            result => result,
        }
    }

    fn read(path: &Path) -> io::Result<Self> {
        let contents = fs::read_to_string(path).map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })?;
        let mut config: Self = toml::from_str(&contents)
            .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
        if config.flac_compression_level > 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: flac_compression_level must be 0..=8", path.display()),
            ));
        }
        if let Ok(suffix) = config.downloads_dir.strip_prefix("~") {
            if matches!(
                suffix.components().next(),
                Some(Component::Prefix(_) | Component::RootDir)
            ) {
                return Err(io::Error::other(
                    "downloads_dir must use a relative path after ~",
                ));
            }
            let home = env::home_dir().ok_or_else(|| {
                io::Error::other("cannot expand ~ in downloads_dir without a home directory")
            })?;
            config.downloads_dir = home.join(suffix);
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn downloads_dir_expands_a_leading_home_component() -> io::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let home = env::home_dir().unwrap();
        for (input, expected) in [
            ("~/Music/Downloads", home.join("Music").join("Downloads")),
            ("~", home),
            ("~other/Music", PathBuf::from("~other/Music")),
            ("Music", PathBuf::from("Music")),
        ] {
            fs::write(file.path(), format!("downloads_dir = {input:?}"))?;
            assert_eq!(Config::load(Some(file.path()))?.downloads_dir, expected);
        }
        Ok(())
    }

    #[test]
    fn config_accepts_dolby_preference_and_a_fallback_codec() {
        let example: Config = toml::from_str(include_str!("../amdl.example.toml")).unwrap();
        assert!(!example.prefer_dolby);
        assert!(matches!(example.codec, Codec::Alac));
        let config: Config = toml::from_str("prefer_dolby = true\ncodec = \"aac\"").unwrap();
        assert!(config.prefer_dolby);
        assert!(matches!(config.codec, Codec::Aac));
        assert!(toml::from_str::<Config>("codec = \"ec-3\"").is_err());
    }

    #[test]
    fn netease_upload_settings_have_defaults_and_accept_overrides() {
        let example: Config = toml::from_str(include_str!("../amdl.example.toml")).unwrap();
        assert!(!example.upload_to_netease);
        assert_eq!(example.netease_retry_delay_secs, 2);
        assert_eq!(example.netease_max_retries, 5);
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.upload_to_netease);
        assert_eq!(config.netease_retry_delay_secs, 2);
        assert_eq!(config.netease_max_retries, 5);
        let config: Config = toml::from_str(
            "upload_to_netease = true\nnetease_retry_delay_secs = 7\nnetease_max_retries = 0",
        )
        .unwrap();
        assert!(config.upload_to_netease);
        assert_eq!(config.netease_retry_delay_secs, 7);
        assert_eq!(config.netease_max_retries, 0);
    }

    #[test]
    fn download_concurrency_defaults_and_requires_a_positive_value() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            Config::load(Some(file.path()))
                .unwrap()
                .download_concurrency
                .get(),
            16
        );
        writeln!(file, "download_concurrency = 0").unwrap();
        assert!(Config::load(Some(file.path())).is_err());
        std::fs::write(file.path(), "download_concurrency = 3").unwrap();
        assert_eq!(
            Config::load(Some(file.path()))
                .unwrap()
                .download_concurrency
                .get(),
            3
        );
    }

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
        assert!(!Config::default().to_flac);
    }
}
