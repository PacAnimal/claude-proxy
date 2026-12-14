//! Running as a Windows service.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use claude_proxy::config::{Config, LogConfig};

const NAME: &str = "claude-proxy";
const DISPLAY_NAME: &str = "Claude Proxy";
const DESCRIPTION: &str = "Anthropic Messages API in front of an OpenAI-compatible endpoint";

static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// The usual service-wrapper verbs, as in `WinSW` or `NSSM`.
#[derive(Clone, Copy, clap::Subcommand)]
pub enum Action {
    /// install or update the service for this executable and config, then (re)start it
    Install,
    /// stop and remove the service
    Uninstall,
    /// start the installed service
    Start,
    /// stop, letting open requests finish
    Stop,
    /// stop, then start
    Restart,
    /// print whether it is running
    Status,
}

pub fn manage(action: Action, config: &Path) -> anyhow::Result<()> {
    match action {
        Action::Install => install(config),
        Action::Uninstall => uninstall(),
        Action::Start => start(&open(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?),
        Action::Stop => stop(&open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?),
        Action::Restart => {
            let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::START)?;
            stop(&service)?;
            start(&service)
        }
        Action::Status => {
            println!("{NAME}: {:?}", open(ServiceAccess::QUERY_STATUS)?.query_status()?.current_state);
            Ok(())
        }
    }
}

/// the service manager, with a hint when the prompt isn't elevated
fn manager(access: ServiceManagerAccess) -> anyhow::Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(elevation_hint)
}

fn open(access: ServiceAccess) -> anyhow::Result<Service> {
    manager(ServiceManagerAccess::CONNECT)?
        .open_service(NAME, access)
        .map_err(elevation_hint)
        .with_context(|| format!("opening service {NAME}; is it installed?"))
}

fn elevation_hint(error: windows_service::Error) -> anyhow::Error {
    const ACCESS_DENIED: i32 = 5;
    match &error {
        windows_service::Error::Winapi(e) if e.raw_os_error() == Some(ACCESS_DENIED) => {
            anyhow::Error::new(error).context("access denied; run this from an elevated (administrator) prompt")
        }
        _ => error.into(),
    }
}

fn install(config: &Path) -> anyhow::Result<()> {
    Config::load(config)?;
    let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec![OsString::from("--config"), config.as_os_str().into(), OsString::from("run-service")],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::STOP;
    let service = match manager.open_service(NAME, access) {
        Ok(service) => {
            service.change_config(&info)?;
            service
        }
        Err(_) => manager.create_service(&info, access)?,
    };
    service.set_description(DESCRIPTION)?;
    // restart on any failure, a few seconds apart
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart; 3]),
    })?;
    service.set_failure_actions_on_non_crash_failures(true)?;
    println!("installed {NAME}: {} --config {}", info.executable_path.display(), config.display());
    // a running service picks up the new settings only on a restart
    stop(&service)?;
    start(&service)
}

fn uninstall() -> anyhow::Result<()> {
    let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
    stop(&service)?;
    service.delete()?;
    println!("removed {NAME}");
    Ok(())
}

fn start(service: &Service) -> anyhow::Result<()> {
    if service.query_status()?.current_state != ServiceState::Running {
        service.start::<&str>(&[])?;
        wait_for(service, ServiceState::Running)?;
    }
    println!("{NAME}: Running");
    Ok(())
}

fn stop(service: &Service) -> anyhow::Result<()> {
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop()?;
        wait_for(service, ServiceState::Stopped)?;
    }
    println!("{NAME}: Stopped");
    Ok(())
}

/// waits out a start or a stop, which drains open requests first
fn wait_for(service: &Service, state: ServiceState) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + claude_proxy::SHUTDOWN_GRACE + Duration::from_secs(20);
    loop {
        let now = service.query_status()?.current_state;
        if now == state {
            return Ok(());
        }
        if state == ServiceState::Running && now == ServiceState::Stopped {
            anyhow::bail!("{NAME} stopped while starting; see its log");
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!("{NAME} is still {now:?}, not {state:?}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn run(config: PathBuf) -> anyhow::Result<()> {
    CONFIG_PATH.set(config).ok();
    service_dispatcher::start(NAME, ffi_service_main).context("not started by the service manager; use `serve` to run in the foreground")
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_arguments: Vec<OsString>) {
    let Some(path) = CONFIG_PATH.get() else { return };
    let config = Config::load(path);
    // a service has no console, so even a broken config logs, next to the config file
    let log = config.as_ref().map_or_else(|_| LogConfig { dir: path.parent().map(|d| d.join("logs")), ..LogConfig::default() }, |c| c.log.clone());
    let _guard = claude_proxy::logging::init(&log).ok().flatten();
    if let Err(e) = run_service(config) {
        tracing::error!("service failed: {e:#}");
    }
}

/// Reports to the service manager before anything can fail, so a bad config is a failed start, not a timeout.
fn run_service(config: anyhow::Result<Config>) -> anyhow::Result<()> {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let mut stop_tx = Some(stop_tx);
    let handler = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            if let Some(tx) = stop_tx.take() {
                let _ = tx.send(());
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let status = |state, accept, exit| ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(exit),
        checkpoint: 0,
        // the stop drains open requests first
        wait_hint: claude_proxy::SHUTDOWN_GRACE + Duration::from_secs(5),
        process_id: None,
    };
    // only a crash is restarted; a broken config would just fail again
    let restartable = config.is_ok();
    let result = config.and_then(|config| {
        handler.set_service_status(status(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, 0))?;
        tokio::runtime::Runtime::new()?.block_on(claude_proxy::serve(config, async move {
            let _ = stop_rx.await;
            // still reporting Running here reads as a refused stop
            let _ = handler.set_service_status(status(ServiceState::StopPending, ServiceControlAccept::empty(), 0));
            tracing::info!("service stopping");
        }))
    });
    // a non-zero exit code makes the service manager apply the restart actions
    handler.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty(), u32::from(result.is_err() && restartable)))?;
    result
}
