#![forbid(unsafe_code)]

#[cfg(feature = "mem-diag")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

use app::{AppController, Launch};
use std::{
    error::Error,
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use clap::{Parser, ValueEnum};
use skmix_config::{
    load, load_with_fallback, save_sports_template_atomic, AppConfig, ConfigStorageError, FrameRate,
};
use tracing::{debug, error, info};
#[cfg(feature = "ffmpeg")]
mod field;
use app::logging;
use app::logging::WorkerGuard;
use tracing_subscriber::{filter::LevelFilter, fmt, prelude::*, EnvFilter};

type AppResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Copy, ValueEnum)]
enum SportsRate {
    #[value(name = "50p")]
    Fps50,
    #[value(name = "60p")]
    Fps60,
}

// The packager verifies the executable itself, independently of its feature list.
const BUILD_VERSION: &str = if cfg!(feature = "mem-diag") {
    concat!(env!("CARGO_PKG_VERSION"), "+mem-diag")
} else {
    env!("CARGO_PKG_VERSION")
};

// Independent clap switches include the hidden crash-handler self-test.
#[allow(clippy::struct_excessive_bools)]
#[derive(Parser)]
#[command(name = "skmix", version = BUILD_VERSION, about = "SKMIX • native 1080p production switcher")]
struct Cli {
    /// Offline field profile from this portable installation.
    #[cfg(feature = "ffmpeg")]
    #[arg(long, group = "operation", value_enum, requires = "field_dir")]
    field_test: Option<field::Profile>,

    /// Empty local destination. The runner shares only manifest-listed artifacts.
    #[cfg(feature = "ffmpeg")]
    #[arg(long, requires = "field_test")]
    field_dir: Option<PathBuf>,

    /// Load a TOML or JSON session, with .bak recovery. Defaults to built-in 1080p50.
    #[arg(long, group = "operation", value_name = "PATH")]
    config: Option<PathBuf>,

    /// Validate only this file, reporting every configuration error.
    #[arg(long, group = "operation", value_name = "PATH")]
    validate_config: Option<PathBuf>,

    /// Export a 1080p sports preset as commented TOML or JSON.
    #[arg(long, group = "operation", value_enum, requires = "out")]
    dump_default_config: Option<SportsRate>,

    /// Destination for --dump-default-config.
    #[arg(long, requires = "dump_default_config", value_name = "PATH")]
    out: Option<PathBuf>,

    /// Start without the graphical interface.
    #[arg(long)]
    headless: bool,

    /// Load the session and perform startup checks without opening devices.
    #[arg(long)]
    check_session: bool,

    /// Stop after this many seconds on the project clock.
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    seconds: Option<u64>,

    /// Create a new numeric log (.csv for process metrics, otherwise JSONL).
    #[arg(long, value_name = "PATH")]
    metrics: Option<PathBuf>,

    /// Exercise cuts and live bitrate changes on a disposable loopback profile.
    #[arg(long, hide = true, requires_all = ["config", "seconds", "metrics"])]
    qualify_local: bool,

    /// Exercise local crash diagnostics in an isolated test process.
    #[arg(long, hide = true, group = "operation")]
    check_crash_handler: bool,

    /// Force the software mixer for an unattended session.
    #[arg(long, requires = "headless")]
    cpu: bool,

    #[cfg(feature = "lab")]
    #[arg(long, value_enum, hide = true)]
    rehearsal: Option<app::Scenario>,

    /// Override the global `RUST_LOG` level. Target-specific directives still apply.
    #[arg(long, value_parser = ["trace", "debug", "info", "warn", "error"])]
    log_level: Option<String>,

    /// Write daily UTC logs to this directory.
    #[arg(long, value_name = "PATH", default_value = "logs")]
    log_dir: PathBuf,
}

fn init_logging(cli: &Cli) -> AppResult<WorkerGuard> {
    let mut filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()
        .map_err(|_| "invalid RUST_LOG filter")?;
    if let Some(level) = &cli.log_level {
        filter = filter.add_directive(level.parse()?);
    }

    let (writer, guard) = logging::daily(&cli.log_dir)?;
    let journal = fmt::layer()
        .with_ansi(false)
        .with_writer(move || writer.clone());
    tracing_subscriber::registry()
        .with(filter)
        .with(journal)
        .try_init()?;
    Ok(guard)
}

fn read_session(cli: &Cli, session: &std::path::Path) -> AppResult<(AppConfig, bool)> {
    if cli.config.is_some() || session.exists() || session.with_extension("toml.bak").exists() {
        let loaded = load_with_fallback(session)?;
        if cli.qualify_local && loaded.used_backup {
            return Err("Local qualification requires a valid primary config".into());
        }
        Ok((loaded.config, loaded.used_backup))
    } else {
        let config = AppConfig::default();
        config.validate().map_err(ConfigStorageError::Validation)?;
        Ok((config, false))
    }
}

fn run(cli: &Cli, quit: Arc<AtomicBool>) -> AppResult<()> {
    assert!(!cli.check_crash_handler, "intentional diagnostic panic");
    debug!(target:"app",
        headless = cli.headless,
        inputs = ?inputs::REQUESTED_FEATURES,
        outputs = ?outputs::REQUESTED_FEATURES,
        encode = ?encode::REQUESTED_FEATURES,
        "Requested build features"
    );
    #[cfg(feature = "ffmpeg")]
    if let Some(profile) = cli.field_test {
        let signal = quit.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
        return field::execute(
            profile,
            cli.field_dir.as_deref().ok_or("missing field directory")?,
            quit,
        );
    }
    if let (Some(rate), Some(out)) = (cli.dump_default_config, &cli.out) {
        let fps = match rate {
            SportsRate::Fps50 => FrameRate::Fps50,
            SportsRate::Fps60 => FrameRate::Fps60,
        };
        save_sports_template_atomic(out, fps)?;
        info!(fps = fps.fps_num(), "Wrote default configuration");
        return Ok(());
    }

    if let Some(path) = &cli.validate_config {
        let config = load(path)?;
        info!(fps = config.project.fps.fps_num(), "Configuration valid");
        return Ok(());
    }

    let session = cli
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from("skmix.toml"));
    let (config, used_backup) = read_session(cli, &session)?;
    info!(target:"app",
        schema_version = config.schema_version,
        fps = config.project.fps.fps_num(),
        headless = cli.headless,
        used_backup,
        "Session configuration loaded"
    );
    if cli.check_session {
        return Ok(());
    }
    if !cli.headless && !cfg!(feature = "gui") {
        return Err("GUI feature unavailable. Build with --features gui or use --headless".into());
    }
    if !cli.qualify_local && (used_backup || !session.exists()) {
        skmix_config::save_atomic(&session, &config)?;
    }
    let flag = quit.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::Release))?;
    let launch = Launch {
        qualify_local: cli.qualify_local,
        backend: if cli.cpu {
            mixer::BackendChoice::Cpu
        } else if cli.headless {
            mixer::BackendChoice::Auto
        } else {
            mixer::BackendChoice::Gpu
        },
        session: (!cli.qualify_local).then_some(session),
        metrics: cli.metrics.clone(),
        seconds: cli.seconds,
        quit,
        graphical: !cli.headless,
    };
    #[cfg(feature = "gui")]
    if !cli.headless {
        app::run_gui(
            config,
            launch,
            #[cfg(feature = "lab")]
            cli.rehearsal,
        )
        .map_err(|_| "GUI or media session failed")?;
        return Ok(());
    }
    let controller = AppController::start(config, launch).map_err(|_| {
        "Cannot start media session. Check selected sources, outputs and build features."
    })?;
    controller
        .wait()
        .map_err(|_| "Media shutdown or buffer check failed")?;
    Ok(())
}

#[cfg(any(windows, feature = "ffmpeg"))]
fn locations(cli: Cli) -> AppResult<Cli> {
    #[cfg(feature = "ffmpeg")]
    if let Some(dir) = &cli.field_dir {
        if !dir.is_absolute() {
            return Err("field directory must be absolute".into());
        }
        std::fs::create_dir_all(dir)?;
        if std::fs::read_dir(dir)?.next().is_some() {
            return Err("field directory must be empty".into());
        }
        return Ok(Cli {
            log_dir: dir.join("logs"),
            ..cli
        });
    }
    #[cfg(windows)]
    if cli.config.is_none()
        && cli.log_dir == std::path::Path::new("logs")
        && std::env::args_os().len() == 1
    {
        let cwd = std::env::current_dir()?;
        if ["ProgramFiles", "ProgramFiles(x86)"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|base| cwd.starts_with(base))
        {
            let home =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("missing local app data")?)
                    .join("SKMIX");
            std::fs::create_dir_all(&home)?;
            std::env::set_current_dir(home)?;
        }
    }
    Ok(cli)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    #[cfg(any(windows, feature = "ffmpeg"))]
    let cli = match locations(cli) {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("Cannot prepare session directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Drop the guard on every return path to flush the file writer before exit.
    let _guard = match init_logging(&cli) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("Cannot initialize logging: {err}");
            return ExitCode::FAILURE;
        }
    };
    let quit = Arc::new(AtomicBool::new(false));
    if skmix_platform::install_crash_handler(&cli.log_dir, quit.clone()).is_err() {
        eprintln!("Cannot initialize crash diagnostics");
        return ExitCode::FAILURE;
    }
    let result = run(&cli, quit);
    // Keep the process alive for TCP's final half-close after the media and
    // GUI workers have stopped. Late RTMP acknowledgements can otherwise
    // reset an outstanding WinSock send buffer even after shutdown(SD_SEND).
    #[cfg(feature = "ffmpeg")]
    let result = {
        let completion = outputs::wait_for_rtmp_completion();
        result.and(if completion.is_success() {
            Ok(())
        } else {
            Err("RTMP final delivery could not be confirmed".into())
        })
    };
    match result {
        Ok(()) if skmix_platform::failed() => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("Session checks failed");
            // CLI diagnostics must stay visible even when RUST_LOG disables tracing.
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
