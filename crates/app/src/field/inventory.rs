//! Read-only field inventory. Selectors stay in memory and never enter the report.
//! No NDI finder, capture session, output, or `DeckLink` profile change is started here.

use crate::AppResult;
use skmix_config::{AppConfig, DeckLinkDuplex, InputSourceConfig as Source, VideoBackend};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Default)]
struct Board {
    index: u32,
    id: i64,
    serial: String,
    channels: u32,
    busy: Option<u32>,
    inactive: bool,
    full_duplex: bool,
}

#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
fn real(cards: Vec<inputs::sdi::SdiDevice>) -> Vec<Board> {
    cards
        .into_iter()
        .filter(|d| !d.mock)
        .map(|d| Board {
            index: d.index,
            id: d.persistent_id,
            serial: d.serial,
            channels: d.channels,
            busy: d.busy,
            inactive: d.inactive,
            full_duplex: d.full_duplex,
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Inventory {
    deck: Vec<Board>,
    aja: Vec<Board>,
    capture: Vec<(String, String)>,
}

impl Inventory {
    fn discover() -> Self {
        #[cfg(feature = "decklink")]
        let deck = real(inputs::DeckLinkInput::enumerate().unwrap_or_default());
        #[cfg(not(feature = "decklink"))]
        let deck = Vec::new();
        #[cfg(feature = "aja-ntv2")]
        let aja = real(inputs::AjaCorvidInput::enumerate().unwrap_or_default());
        #[cfg(not(feature = "aja-ntv2"))]
        let aja = Vec::new();
        #[cfg(all(feature = "capture", windows))]
        let capture = inputs::capture::enumerate()
            .unwrap_or_default()
            .into_iter()
            .map(|d| (d.id, d.name))
            .collect();
        // Inspect sysfs without opening a capture device, including a busy one.
        #[cfg(all(feature = "capture", target_os = "linux"))]
        let capture = fs::read_dir("/sys/class/video4linux")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = fs::read_to_string(entry.path().join("name")).ok()?;
                let node = Path::new("/dev").join(entry.file_name());
                node.exists()
                    .then(|| (node.to_string_lossy().into_owned(), name.trim().to_owned()))
            })
            .collect();
        #[cfg(not(all(feature = "capture", any(windows, target_os = "linux"))))]
        let capture = Vec::new();
        Self { deck, aja, capture }
    }

    pub(super) fn skip(&self, cfg: &AppConfig) -> Option<&'static str> {
        // Only the first input is part of the hardware template. Avoid taking
        // another endpoint if the operator edited the wrong input block.
        if cfg.inputs.iter().skip(1).any(|input| {
            matches!(
                input.source,
                Source::DeckLink { .. } | Source::AjaCorvid { .. } | Source::CaptureDevice { .. }
            )
        }) {
            return Some("select only one hardware source on input 1");
        }
        match &cfg.inputs[0].source {
            Source::Disabled => Some("input 1 is disabled; select a free local device first"),
            Source::DeckLink {
                device_index,
                device_persistent_id,
                duplex_mode,
                ..
            } => {
                let device = self.deck.iter().find(|d| {
                    device_persistent_id.map_or(d.index == *device_index, |id| d.id == id)
                });
                match device {
                    None => Some("DeckLink endpoint or driver unavailable"),
                    Some(d) if d.inactive => Some("DeckLink endpoint inactive"),
                    Some(d) if d.busy != Some(0) => {
                        Some("DeckLink endpoint busy or status unknown")
                    }
                    Some(d) if d.full_duplex != (*duplex_mode == DeckLinkDuplex::Full) => {
                        Some("DeckLink duplex mismatch; leave the active profile unchanged")
                    }
                    Some(_) => None,
                }
            }
            Source::AjaCorvid {
                device_index,
                device_serial,
                sdi_channel,
                ..
            } => {
                let device = self.aja.iter().find(|d| {
                    device_serial
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map_or(d.index == *device_index, |serial| d.serial == serial)
                });
                match device {
                    None => Some("AJA Corvid card or driver unavailable"),
                    Some(d) if d.inactive || d.busy.unwrap_or(0) != 0 => {
                        Some("AJA card inactive or busy")
                    }
                    Some(d) if !(1..=d.channels).contains(&u32::from(*sdi_channel)) => {
                        Some("AJA channel unavailable")
                    }
                    Some(_) => None,
                }
            }
            Source::CaptureDevice {
                device_name_or_id, ..
            } => {
                let count = self
                    .capture
                    .iter()
                    .filter(|(id, name)| device_name_or_id == id || device_name_or_id == name)
                    .count();
                match count {
                    0 => Some("capture device not enumerated"),
                    1 => None,
                    _ => Some("ambiguous device name; select a unique local device"),
                }
            }
            _ => Some("hardware mode requires a local device on input 1"),
        }
    }

    fn report(&self, out: &mut fs::File) -> std::io::Result<()> {
        for (kind, cards) in [("DeckLink", &self.deck), ("AJA_Corvid", &self.aja)] {
            if cards.is_empty() {
                writeln!(
                    out,
                    "{kind}=SKIPPED no real adapters enumerated (check hardware, driver and build)"
                )?;
            } else {
                let inactive = cards.iter().filter(|d| d.inactive).count();
                let busy = cards.iter().filter(|d| d.busy.unwrap_or(0) != 0).count();
                let unknown = cards.iter().filter(|d| d.busy.is_none()).count();
                writeln!(
                    out,
                    "{kind}={} inactive={inactive} busy={busy} busy_unknown={unknown}",
                    cards.len()
                )?;
            }
        }
        let utap = self
            .capture
            .iter()
            .filter(|(_, name)| {
                let lower = name.to_ascii_lowercase();
                ["u-tap", "utap", "u tap"]
                    .iter()
                    .any(|key| lower.contains(key))
            })
            .count();
        for (kind, count) in [
            ("capture_endpoints", self.capture.len()),
            (
                "USB_video_candidates",
                self.capture
                    .iter()
                    .filter(|(id, _)| usb_candidate(id))
                    .count(),
            ),
            ("AJA_U_TAP_candidates", utap),
        ] {
            if count == 0 {
                writeln!(out, "{kind}=SKIPPED none detected")?;
            } else {
                writeln!(out, "{kind}={count} busy_unknown={count}")?;
            }
        }
        Ok(())
    }
}

fn usb_candidate(id: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(id).file_name().is_some_and(|node| {
            fs::read_link(
                Path::new("/sys/class/video4linux")
                    .join(node)
                    .join("device/driver"),
            )
            .is_ok_and(|driver| driver.ends_with("uvcvideo"))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        id.to_ascii_lowercase().contains(r"\usb#vid_")
    }
}

fn label(value: &str) -> &str {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 160
        || !value
            .chars()
            .all(|c| c.is_alphanumeric() || " ._()+,@~-".contains(c))
        || super::sensitive(value.as_bytes())
    {
        "unavailable"
    } else {
        value
    }
}

fn ndi_path() -> Option<PathBuf> {
    #[cfg(feature = "ndi")]
    {
        inputs::ndi::NdiLifecycle::load()
            .ok()
            .map(|runtime| runtime.path().to_owned())
    }
    #[cfg(not(feature = "ndi"))]
    {
        None
    }
}

fn ffmpeg() -> String {
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let version = std::env::current_exe().ok().and_then(|path| {
        let mut command = Command::new(path.with_file_name(exe));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let output = command.arg("-version").output().ok()?;
        let text = std::str::from_utf8(&output.stdout).ok()?;
        output.status.success().then_some(())?;
        let value = text
            .strip_prefix("ffmpeg version ")?
            .split_whitespace()
            .next()?;
        Some(label(value.split("-www.").next()?).to_owned())
    });
    version.unwrap_or_else(|| "unavailable".into())
}

pub(super) fn survey(dir: &Path, backends: &[VideoBackend]) -> AppResult<Inventory> {
    let mut out = fs::File::create_new(dir.join("environment.txt"))?;
    writeln!(
        out,
        "platform={} arch={} logical_cpus={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get)
    )?;
    writeln!(out, "ffmpeg={} encoders={backends:?}", ffmpeg())?;
    let ndi = ndi_path();
    if ndi.is_some() {
        writeln!(out, "NDI_runtime=available (discovery disabled)")?;
    } else {
        writeln!(
            out,
            "NDI_runtime=SKIPPED runtime not loadable or not compiled"
        )?;
    }
    #[cfg(any(windows, target_os = "linux"))]
    platform(&mut out, ndi.as_deref())?;
    let inventory = Inventory::discover();
    inventory.report(&mut out)?;
    Ok(inventory)
}

#[cfg(windows)]
fn platform(out: &mut fs::File, ndi: Option<&Path>) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    // Fixed script only. Report product names and version numbers, never entire CIM records.
    const SCRIPT: &str = r"
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$ErrorActionPreference='SilentlyContinue'
function Read-Cim($class) { Get-CimInstance -ClassName $class -OperationTimeoutSec 5 }
Read-Cim Win32_OperatingSystem | ForEach-Object { 'os='+$_.Caption+' '+$_.Version }
Read-Cim Win32_Processor | ForEach-Object { 'cpu='+$_.Name }
Read-Cim Win32_VideoController | ForEach-Object { 'gpu='+$_.Name; 'gpu_driver='+$_.DriverVersion }
Read-Cim Win32_PnPSignedDriver | ForEach-Object {
  if ($_.DeviceName -match 'Blackmagic|DeckLink') { 'Blackmagic_driver='+$_.DriverVersion }
  elseif ($_.DeviceName -match 'AJA|Corvid|U-TAP') { 'AJA_driver='+$_.DriverVersion }
  elseif ($_.InfName -eq 'usbvideo.inf') { 'UVC_driver='+$_.DriverVersion }
} | Sort-Object -Unique
if ($env:SKMIX_NDI_DLL) {
    $v=(Get-Item -LiteralPath $env:SKMIX_NDI_DLL).VersionInfo
    if ($v) { 'NDI_version='+$v.FileVersion }
}
";
    let root =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let response = Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .creation_flags(0x0800_0000)
        .env("SKMIX_NDI_DLL", ndi.unwrap_or_else(|| Path::new("")))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-NoLogo",
            "-Command",
            SCRIPT,
        ])
        .output();
    let Ok(data) = response else {
        return writeln!(out, "CIM=unavailable");
    };
    for line in String::from_utf8_lossy(&data.stdout).lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if matches!(
            key,
            "os" | "cpu"
                | "gpu"
                | "gpu_driver"
                | "Blackmagic_driver"
                | "AJA_driver"
                | "UVC_driver"
                | "NDI_version"
        ) {
            writeln!(out, "{key}={}", label(value))?;
        }
    }
    if data.stdout.is_empty() {
        writeln!(out, "CIM=unavailable")?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn platform(out: &mut fs::File, ndi: Option<&Path>) -> std::io::Result<()> {
    fn read(path: impl AsRef<Path>) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }
    let release = read("/etc/os-release");
    let os = release
        .lines()
        .find_map(|s| s.strip_prefix("PRETTY_NAME="))
        .unwrap_or("");
    writeln!(
        out,
        "os={} kernel={}",
        label(os.trim_matches('"')),
        label(&read("/proc/sys/kernel/osrelease"))
    )?;
    let cpu = read("/proc/cpuinfo");
    let model = cpu.lines().find_map(|s| {
        s.strip_prefix("model name")?
            .split_once(':')
            .map(|(_, v)| v)
    });
    writeln!(out, "cpu={}", label(model.unwrap_or("")))?;
    for item in fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
    {
        if item
            .file_name()
            .to_string_lossy()
            .strip_prefix("card")
            .is_none_or(|s| s.parse::<u32>().is_err())
        {
            continue;
        }
        let device = item.path().join("device");
        let vendor = match read(device.join("vendor")).trim() {
            "0x8086" => "Intel",
            "0x1002" => "AMD",
            "0x10de" => "NVIDIA",
            _ => "Other",
        };
        let driver = fs::read_link(device.join("driver")).unwrap_or_default();
        let name = driver
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("");
        let version = read(device.join("driver/module/version"));
        writeln!(
            out,
            "gpu={vendor} gpu_driver={} module_version={}",
            label(name),
            label(&version)
        )?;
    }
    for driver in ["blackmagic", "blackmagic_io", "ntv2", "uvcvideo"] {
        let dir = Path::new("/sys/module").join(driver);
        if dir.is_dir() {
            writeln!(out, "{driver}_driver={}", label(&read(dir.join("version"))))?;
        }
    }
    if let Some(path) = ndi {
        let version = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|s| s.strip_prefix("libndi.so."));
        writeln!(out, "NDI_soname_version={}", label(version.unwrap_or("")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_config::SdiPixelFormat;

    #[test]
    fn disabled_missing_inactive_and_busy_ports_never_pass_preflight() {
        let mut cfg = AppConfig::default();
        let mut found = Inventory::default();
        cfg.inputs[0].source = Source::Disabled;
        assert!(found.skip(&cfg).is_some());
        cfg.inputs[0].source = Source::DeckLink {
            device_index: 0,
            device_persistent_id: Some(9),
            duplex_mode: DeckLinkDuplex::Half,
            pixel_format: SdiPixelFormat::Uyvy8,
        };
        found.deck.push(Board {
            id: 3,
            busy: Some(0),
            ..Board::default()
        });
        assert!(found.skip(&cfg).is_some());
        found.deck[0].id = 9;
        found.deck[0].busy = None;
        assert!(found.skip(&cfg).is_some());
        found.deck[0].busy = Some(1);
        assert!(found.skip(&cfg).is_some());
        found.deck[0].busy = Some(0);
        found.deck[0].inactive = true;
        assert!(found.skip(&cfg).is_some());
        found.deck[0].inactive = false;
        assert!(found.skip(&cfg).is_none());
        found.deck[0].full_duplex = true;
        assert!(found.skip(&cfg).is_some());
    }

    #[test]
    fn inventory_keeps_device_selectors_and_paths_private() {
        for value in [r"C:\Users\Name", "srt://local", "foo\nsecret", "passphrase"] {
            assert_eq!(label(value), "unavailable");
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("environment.txt");
        let found = Inventory {
            capture: vec![(
                "private id".to_owned(),
                "AJA U-TAP private camera".to_owned(),
            )],
            aja: vec![Board {
                serial: "private serial".into(),
                ..Board::default()
            }],
            ..Inventory::default()
        };
        found
            .report(&mut fs::File::create_new(&path).unwrap())
            .unwrap();
        let summary = fs::read_to_string(path).unwrap();
        assert!(summary.contains("AJA_U_TAP_candidates=1"));
        assert!(!summary.contains("private"));
    }
}
