//! Configuration persistence on a local filesystem. Each replacement is atomic.
//! The backup and primary are separate commits. Use a single writer process.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

use thiserror::Error;

use crate::{sports_template, AppConfig, ConfigError, FrameRate, StreamFpsMode};

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: AppConfig,
    pub used_backup: bool,
}

/// Never retain a parser error: its message, Debug representation or source
/// chain could quote a key or passphrase, including on an unrelated line.
#[derive(Debug, Error)]
pub enum ConfigStorageError {
    #[error("configuration I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("unsupported configuration extension (expected .toml or .json)")]
    UnsupportedFormat,
    #[error("configuration is not UTF-8 at byte {0}")]
    InvalidUtf8(usize),
    #[error("invalid TOML configuration near byte {0}")]
    InvalidToml(usize),
    #[error("invalid JSON configuration at line {line}, column {column}")]
    InvalidJson { line: usize, column: usize },
    #[error("configuration cannot be serialized as {0}")]
    Serialization(&'static str),
    #[error("configuration validation failed:\n{}", validation_messages(.0))]
    Validation(Vec<ConfigError>),
    #[error("primary configuration: {primary}\nbackup configuration: {backup}")]
    Recovery {
        primary: Box<Self>,
        backup: Box<Self>,
    },
}

fn validation_messages(errors: &[ConfigError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Copy)]
enum Format {
    Toml,
    Json,
}

impl Format {
    fn for_path(path: &Path) -> Result<Self, ConfigStorageError> {
        match path.extension() {
            None => Ok(Self::Toml),
            Some(ext) if ext.eq_ignore_ascii_case("toml") => Ok(Self::Toml),
            Some(ext) if ext.eq_ignore_ascii_case("json") => Ok(Self::Json),
            _ => Err(ConfigStorageError::UnsupportedFormat),
        }
    }

    fn decode(self, bytes: &[u8]) -> Result<AppConfig, ConfigStorageError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| ConfigStorageError::InvalidUtf8(error.valid_up_to()))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let config: AppConfig = match self {
            Self::Toml => toml::from_str(text).map_err(|error| {
                ConfigStorageError::InvalidToml(error.span().map_or(0, |span| span.start))
            })?,
            Self::Json => {
                serde_json::from_str(text).map_err(|error| ConfigStorageError::InvalidJson {
                    line: error.line(),
                    column: error.column(),
                })?
            }
        };
        config.validate().map_err(ConfigStorageError::Validation)?;
        Ok(config)
    }

    fn encode(self, config: &AppConfig) -> Result<String, ConfigStorageError> {
        config.validate().map_err(ConfigStorageError::Validation)?;
        match self {
            Self::Toml => toml::to_string_pretty(config)
                .map_err(|_| ConfigStorageError::Serialization("TOML")),
            Self::Json => serde_json::to_string_pretty(config)
                .map_err(|_| ConfigStorageError::Serialization("JSON")),
        }
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

// Retry only Windows access/sharing/lock violations. Never unlink the target.
fn retry_io<T>(operation: impl Fn() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    for delay_ms in [10, 20, 40, 80, 160, 320] {
        match operation() {
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    operation()
}

fn read(path: &Path, format: Format) -> Result<AppConfig, ConfigStorageError> {
    let config = format.decode(&retry_io(|| fs::read(path))?)?;
    // Warn on session load, including backup recovery. The backup validation
    // during an unrelated save goes through Format::decode directly.
    if config.encode.stream_fps_mode == StreamFpsMode::HalfRateBlend {
        tracing::warn!(
            "Loaded experimental HalfRateBlend from a saved session. Moving objects may show double contours. Select Native or Decimate and restart SKMIX for standard operation."
        );
    }
    Ok(config)
}

/// Read and validate exactly one file, as required by the validation CLI.
///
/// # Errors
/// Returns I/O, format, decoding or validation errors for the specified file.
pub fn load(path: &Path) -> Result<AppConfig, ConfigStorageError> {
    read(path, Format::for_path(path)?)
}

/// Load the primary session, then try its validated `.bak` on failure.
/// A successful recovery leaves both files untouched.
///
/// # Errors
/// Returns an unsupported format or diagnostics for both failed reads.
pub fn load_with_fallback(path: &Path) -> Result<LoadedConfig, ConfigStorageError> {
    let format = Format::for_path(path)?;
    match read(path, format) {
        Ok(config) => Ok(LoadedConfig {
            config,
            used_backup: false,
        }),
        Err(primary) => {
            tracing::warn!("primary configuration unavailable or invalid, trying .bak");
            let config = read(&suffixed(path, ".bak"), format).map_err(|backup| {
                ConfigStorageError::Recovery {
                    primary: Box::new(primary),
                    backup: Box::new(backup),
                }
            })?;
            Ok(LoadedConfig {
                config,
                used_backup: true,
            })
        }
    }
}

fn temporary(path: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never truncate an abandoned file or follow a pre-existing symlink.
    loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let temp = suffixed(path, &format!(".{}.{id}.tmp", std::process::id()));
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (temp, mut file) = temporary(path)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|()| retry_io(|| fs::rename(&temp, path))) {
        let _ = fs::remove_file(temp);
        return Err(error);
    }
    #[cfg(unix)]
    {
        let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        File::open(parent.unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    }
    Ok(())
}

/// Validate before touching disk. Copy a valid previous session byte-for-byte
/// to `<path>.bak`, then replace the primary via a synced sibling temporary file.
/// Corrupt primaries never displace a usable backup.
///
/// # Errors
/// Returns validation, serialization or filesystem errors. The parent
/// directory must already exist. On Unix a directory sync error may be
/// reported after the rename has committed.
pub fn save_atomic(path: &Path, config: &AppConfig) -> Result<(), ConfigStorageError> {
    let format = Format::for_path(path)?;
    let text = format.encode(config)?;
    commit(path, format, text.as_bytes())
}

/// Export a sports preset using the same backup and replacement policy as
/// [`save_atomic`]. TOML includes commented hardware examples.
///
/// # Errors
/// Returns validation, serialization or filesystem errors.
///
/// # Panics
/// Only if the built-in TOML template cannot be serialized.
pub fn save_sports_template_atomic(path: &Path, fps: FrameRate) -> Result<(), ConfigStorageError> {
    let format = Format::for_path(path)?;
    let text = match format {
        Format::Toml => {
            let template = sports_template(fps);
            format.decode(template.as_bytes())?;
            template
        }
        Format::Json => format.encode(&AppConfig::sports(fps))?,
    };
    commit(path, format, text.as_bytes())
}

fn commit(path: &Path, format: Format, bytes: &[u8]) -> Result<(), ConfigStorageError> {
    static SAVE: Mutex<()> = Mutex::new(());
    // Keep competing in-process saves from racing the backup snapshot.
    let _guard = SAVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match retry_io(|| fs::read(path)) {
        Ok(previous) if format.decode(&previous).is_ok() => {
            replace(&suffixed(path, ".bak"), &previous)?;
        }
        Ok(_) => tracing::warn!("invalid primary configuration, keeping existing backup"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    replace(path, bytes)?;
    Ok(())
}
