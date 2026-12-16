//! Portable field runs always use the production controller. The profile is read-only.
//! Never expose console logs, recordings, configs, device IDs or dumps in the manifest.
mod analyze;
mod inventory;

use crate::AppResult;
use app::{AppController, Launch};
use sha2::{Digest, Sha256};
use skmix_config::{AppConfig, InputSourceConfig as Source, VideoBackend};
use skmix_core::OutputId;
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Profile {
    Quick,
    Weak,
    Soak8h,
    Hardware,
}

impl Profile {
    const fn file(self) -> &'static str {
        match self {
            Self::Quick => "01_quick_smoke.toml",
            Self::Weak => "02_weak_pc_profile.toml",
            Self::Soak8h => "03_soak_8h.toml",
            Self::Hardware => "04_hardware_sdi_uvc.toml",
        }
    }
    const fn seconds(self) -> u64 {
        if matches!(self, Self::Soak8h) {
            8 * 3600
        } else {
            300
        }
    }
}

fn offline(cfg: &AppConfig, profile: Profile) -> bool {
    cfg.outputs.recording.enabled
        && matches!(
            cfg.outputs.recording.container,
            skmix_config::RecordingContainer::Mkv
        )
        && matches!(
            cfg.encode.recording_mode,
            skmix_config::RecordingMode::SameAsStream
        )
        && OutputId::ALL
            .into_iter()
            .all(|id| id == OutputId::Recorder || !cfg.outputs.enabled(id))
        && cfg
            .outputs
            .rtmp
            .iter()
            .all(|out| out.stream_key.expose_secret().is_empty())
        && cfg.outputs.srt.passphrase.is_none()
        && cfg.outputs.srt.stream_id.is_none()
        && cfg
            .inputs
            .iter()
            .enumerate()
            .all(|(i, input)| match &input.source {
                Source::Disabled | Source::TestPattern { .. } => true,
                Source::Png { path } => path == Path::new("media/slate.png"),
                Source::Mp4Loop { path, .. } => path == Path::new("media/loop.mp4"),
                Source::DeckLink { .. }
                | Source::AjaCorvid { .. }
                | Source::CaptureDevice { .. } => profile == Profile::Hardware && i == 0,
                _ => false,
            })
}

fn choose(cfg: &mut AppConfig, available: &[VideoBackend]) -> AppResult<()> {
    use VideoBackend::{Amf, Auto, MediaFoundation, Nvenc, Qsv, Vaapi, X264};
    let p = &mut cfg.encode.stream;
    if available.is_empty() {
        return Err("no available video encoder".into());
    }
    // Keep Auto through the real open so a transient session limit during
    // startup still permits the next driver, even after a successful probe.
    if p.backend != Auto && !available.contains(&p.backend) {
        p.backend = Auto;
    }
    p.preset = match p.backend {
        Nvenc => "p4",
        Amf => "speed",
        Auto | Qsv | X264 => "veryfast",
        MediaFoundation | Vaapi => "balanced",
    }
    .into();
    Ok(())
}

fn sensitive(bytes: &[u8]) -> bool {
    let line = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "stream_key",
        "passphrase",
        "rtmp://",
        "rtmps://",
        "srt://",
        "authorization:",
        "private key",
        "github_pat_",
    ]
    .iter()
    .any(|needle| line.contains(needle))
}
fn manifest(dir: &Path) -> AppResult<()> {
    use std::fmt::Write as _;
    let mut list = String::new();
    for file in [
        "environment.txt",
        "metrics.csv",
        "summary.txt",
        "probe.txt",
        "memory.svg",
        "field.log",
    ] {
        let path = dir.join(file);
        if !path.try_exists()? {
            continue;
        }
        if !path.symlink_metadata()?.file_type().is_file() {
            return Err("nonregular report file".into());
        }
        let bytes = fs::read(path)?;
        if sensitive(&bytes) {
            return Err("unexpected secret marker in report".into());
        }
        writeln!(list, "{:x}  {file}", Sha256::digest(&bytes))?;
    }
    fs::write(dir.join("SHA256SUMS.txt"), list)?;
    Ok(())
}

pub fn execute(profile: Profile, dir: &Path, quit: Arc<AtomicBool>) -> AppResult<()> {
    let mut log = fs::File::create_new(dir.join("field.log"))?;
    writeln!(
        log,
        "profile={profile:?} target_seconds={}",
        profile.seconds()
    )?;
    let result = run(profile, dir, quit, &mut log);
    writeln!(
        log,
        "result={}",
        match &result {
            Ok(true) => "PASS",
            Ok(false) => "SKIPPED",
            Err(_) => "FAIL",
        }
    )?;
    // Console text is deliberately excluded. Scan local structured diagnostics
    // and fail closed before creating any manifest for the outer packer.
    for entry in fs::read_dir(dir.join("logs"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "log") && sensitive(&fs::read(path)?) {
            return Err("unshareable diagnostics, no manifest created".into());
        }
    }
    writeln!(log, "secret_hits=0")?;
    drop(log);
    manifest(dir)?;
    result.map(|_| ())
}

fn run(profile: Profile, dir: &Path, quit: Arc<AtomicBool>, log: &mut fs::File) -> AppResult<bool> {
    let mut cfg = skmix_config::load(Path::new("profiles").join(profile.file()).as_path())?;
    if !offline(&cfg, profile) {
        return Err(
            "field mode requires an offline recording profile with empty credentials".into(),
        );
    }
    let backends = encode::probe_available_encoders();
    let discovered = inventory::survey(dir, &backends)?;
    if profile == Profile::Hardware {
        if let Some(reason) = discovered.skip(&cfg) {
            writeln!(log, "SKIPPED {reason}")?;
            println!("SKIPPED {reason}");
            return Ok(false);
        }
    }
    choose(&mut cfg, &backends)?;
    let recording = dir.join("recordings");
    fs::create_dir(&recording)?;
    cfg.outputs.recording.output_dir.clone_from(&recording);
    cfg.outputs.recording.filename_template = "SKMIX_%Y%m%d_%H%M%S".into();
    let seconds = profile.seconds();
    let fps = cfg.project.fps.fps_num();
    writeln!(
        log,
        "encoder={:?} preset={} fps={fps}",
        cfg.encode.stream.backend, cfg.encode.stream.preset
    )?;
    let path = dir.join("metrics.csv");
    let summary = AppController::start(
        cfg,
        Launch {
            backend: mixer::BackendChoice::Auto,
            metrics: Some(path),
            seconds: Some(seconds),
            quit,
            ..Launch::default()
        },
    )?
    .wait()?;
    writeln!(
        log,
        "ticks={} in_use={} pool_failures={} stop_us={}",
        summary.ticks, summary.in_use, summary.failures, summary.stop_us
    )?;
    let passed = analyze::report(dir, seconds, fps, profile == Profile::Hardware)?;
    if !passed {
        return Err("field thresholds not met, review summary.txt".into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_scripts_use_the_clap_names() {
        use clap::ValueEnum;
        for (name, profile) in [
            ("quick", Profile::Quick),
            ("weak", Profile::Weak),
            ("soak8h", Profile::Soak8h),
            ("hardware", Profile::Hardware),
        ] {
            assert_eq!(Profile::from_str(name, false).unwrap(), profile);
            assert_eq!(
                profile.seconds(),
                if profile == Profile::Soak8h {
                    28800
                } else {
                    300
                }
            );
        }
    }

    #[test]
    fn supplied_profiles_are_isolated_and_parse() {
        for profile in [
            Profile::Quick,
            Profile::Weak,
            Profile::Soak8h,
            Profile::Hardware,
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../packaging/profiles")
                .join(profile.file());
            let mut cfg = skmix_config::load(&path).unwrap();
            assert!(offline(&cfg, profile));
            choose(&mut cfg, &[VideoBackend::X264]).unwrap();
            assert_eq!(cfg.encode.stream.preset, "veryfast");
            cfg.outputs.rtmp[0].enabled = true;
            assert!(!offline(&cfg, profile));
            cfg.outputs.rtmp[0].enabled = false;
            cfg.outputs.rtmp[0].stream_key = "private".into();
            assert!(!offline(&cfg, profile));
        }
    }

    #[test]
    fn no_secrets_or_extra_files_in_manifest() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("crash.dmp"), "must stay local").unwrap();
        fs::write(d.path().join("field.log"), "PassPhrase=oops").unwrap();
        assert!(manifest(d.path()).is_err());
        fs::write(d.path().join("field.log"), "ok").unwrap();
        manifest(d.path()).unwrap();
        let data = fs::read_to_string(d.path().join("SHA256SUMS.txt")).unwrap();
        assert_eq!(data.lines().count(), 1);
        assert!(data.ends_with("  field.log\n"));
    }
}
