//! Exclusive file creation and disk-space policy for the recording worker.
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use chrono::{format::StrftimeItems, Local};
use skmix_config::{RecordingContainer, RecordingOutputConfig};
use skmix_core::MediaError;

const MIB: u64 = 1 << 20;
const WARN: u64 = 2048 * MIB;

pub struct RecorderOutput {
    pub(crate) path: PathBuf,
    pub(crate) free: u64,
    limit: u64,
    warned: bool,
}

fn filename(template: &str) -> Result<String, MediaError> {
    if StrftimeItems::new(template).any(|i| i == chrono::format::Item::Error) {
        return Err(MediaError::InvalidConfig(
            "invalid recording time format".into(),
        ));
    }
    let name = Local::now().format(template).to_string();
    let stem = name
        .strip_suffix(".mkv")
        .or_else(|| name.strip_suffix(".mp4"))
        .unwrap_or(&name);
    if stem.trim().is_empty() || stem.contains(['/', '\\', ':', '\0']) || matches!(stem, "." | "..")
    {
        return Err(MediaError::InvalidConfig(
            "invalid recording filename".into(),
        ));
    }
    Ok(stem.to_owned())
}

fn reserve(directory: &Path, stem: &str, extension: &str) -> Result<(PathBuf, File), MediaError> {
    for i in 0..10_000 {
        let name = if i == 0 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}_{i:03}.{extension}")
        };
        let path = directory.join(name);
        match File::options().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(MediaError::Fatal(
        "recording name collision limit reached".into(),
    ))
}

impl RecorderOutput {
    pub(crate) fn create(config: &RecordingOutputConfig) -> Result<(Self, File), MediaError> {
        let stem = filename(&config.filename_template)?;
        let extension = match config.container {
            RecordingContainer::Mkv => "mkv",
            RecordingContainer::FragmentedMp4 => "mp4",
        };
        fs::create_dir_all(&config.output_dir)?;
        let limit = config.min_free_space_mb.max(500).saturating_mul(MIB);
        let free = fs2::available_space(&config.output_dir)?;
        if free < limit {
            return Err(MediaError::Fatal("insufficient recording space".into()));
        }
        let (path, file) = reserve(&config.output_dir, &stem, extension)?;
        let mut output = Self {
            path,
            free,
            limit,
            warned: false,
        };
        output.warn();
        Ok((output, file))
    }

    fn warn(&mut self) {
        if self.free < WARN && !self.warned {
            tracing::warn!(free_bytes = self.free, "recording space below 2 GiB");
        }
        self.warned = self.free < WARN;
    }

    pub(crate) fn can_continue(&mut self) -> Result<bool, MediaError> {
        self.free = fs2::available_space(self.path.parent().unwrap_or_else(|| Path::new(".")))?;
        self.warn();
        Ok(self.free >= self.limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_is_a_filename_not_another_path() {
        assert!(filename("SKMIX_%Y%m%d_%H%M%S")
            .unwrap()
            .starts_with("SKMIX_"));
        for invalid in ["", "%Q", "../outside", "D:\\file", "name%F/other"] {
            assert!(filename(invalid).is_err());
        }
    }

    #[test]
    fn collision_never_truncates_a_previous_recording() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("live.mkv");
        fs::write(&first, b"preserve").unwrap();
        let (second, _) = reserve(dir.path(), "live", "mkv").unwrap();
        assert_eq!(second, dir.path().join("live_001.mkv"));
        assert_eq!(fs::read(first).unwrap(), b"preserve");
    }
}
