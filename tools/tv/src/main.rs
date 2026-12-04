//! `lego-tv` CLI binary entry point (#461).

use lego_legacy_core::host::{headless::Headless, Host};
use lego_tv::cli::{parse_args, ParsedCli, TvCli, USAGE};
use lego_tv::playlist::PlaylistConfig;
use lego_tv::runner::{ChildLauncher, RunnerConfig};
use lego_tv::server::{handoff_existing_instance, ServerConfig, StartError, TvServer};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    match parse_args(std::env::args().skip(1)) {
        Ok(ParsedCli::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(ParsedCli::Version) => {
            println!("lego-tv {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(ParsedCli::Daemon(cli)) => run_daemon(cli),
        Err(err) => {
            eprintln!("lego-tv: {err}");
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        if let Err(err) = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            eprintln!("lego-tv: warning: failed to open browser for {url}: {err}");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = url;
    }
}

fn run_daemon(cli: TvCli) -> ExitCode {
    lego_legacy_core::host::listen();

    let handoff_title = cli.title.clone();
    let handoff_route = cli.route.clone();
    let open_browser = cli.open_browser;

    let playlist_config = PlaylistConfig {
        routes_dirs: cli.routes_dirs,
        include_default_disk_roots: true,
        data_dir: cli.data_dir,
        title_filter: cli.title,
        explicit_route: cli.route,
        channel: cli.channel,
        include_short: cli.include_short,
        ..PlaylistConfig::default()
    };

    let runner = RunnerConfig {
        playlist_config,
        linger: Duration::from_secs(cli.linger_secs),
        max_duration: if cli.max_duration_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(cli.max_duration_secs))
        },
        local_audio: cli.local_audio,
        child_launcher: ChildLauncher::real(),
        ..RunnerConfig::default()
    };

    let server_cfg = ServerConfig {
        bind: cli.bind,
        runner,
        agent_idle_secs: cli.agent_idle_secs,
        no_session_registry: cli.no_session_registry,
        session_dir_override: None,
    };

    let mut server = match TvServer::start_detailed(server_cfg) {
        Ok(s) => s,
        Err(StartError::AddrInUse { bind, message }) => {
            if let Some(handoff) =
                handoff_existing_instance(&bind, handoff_title.as_deref(), handoff_route.as_deref())
            {
                if let Some(err) = handoff.tune_error {
                    eprintln!("lego-tv: warning: failed to tune running instance: {err}");
                }
                if open_browser {
                    open_in_browser(&handoff.tv_url);
                }
                println!("lego-tv: already running at {}", handoff.tv_url);
                return ExitCode::SUCCESS;
            }
            eprintln!("lego-tv: {message}");
            return ExitCode::FAILURE;
        }
        Err(StartError::Other(err)) => {
            eprintln!("lego-tv: {err}");
            return ExitCode::FAILURE;
        }
    };

    let tv_url = server.tv_url();
    println!("lego-tv listening on {} (TV UI: {tv_url})", server.url());
    if open_browser {
        open_in_browser(&tv_url);
    }

    let signal_probe = Headless::new();
    while signal_probe.closes() == 0 {
        thread::sleep(Duration::from_millis(100));
    }

    eprintln!("lego-tv: shutting down...");
    server.stop();
    ExitCode::SUCCESS
}
