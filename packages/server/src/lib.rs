//! Shared authenticated loopback transport and the real service entry point.
mod auth;
mod backend;
mod client;
mod connection;
mod discovery;
#[cfg(all(test, windows))]
#[path = "service/windows_evidence.rs"]
pub(crate) mod windows_evidence;
mod workspace;
pub use qo_harness as harness;
mod service;
pub use service::ServiceBackend;
pub mod storage;

pub use backend::{Backend, Failure, Notifications, Peer, Role, RpcResult};
pub use client::{DesktopClient, connect_native, open_browser};
pub use connection::{Assets, serve_with, serve_with_factory};
pub use discovery::{Settings, private_dirs, runtime_dir};

pub fn login_codex() -> std::io::Result<std::process::ExitStatus> {
    let settings = Settings::load()?;
    let state = discovery::state_dir()?;
    discovery::private_dir(&state)?;
    settings.codex_factory(&state).login()
}

#[cfg(feature = "embedded-web")]
pub fn run() -> std::io::Result<()> {
    run_service(None, |_| {})
}

#[cfg(feature = "embedded-web")]
pub fn run_service(
    factory: Option<Box<dyn harness::HarnessFactory>>,
    configure: impl FnOnce(&mut storage::Store),
) -> std::io::Result<()> {
    use std::io::IsTerminal;
    let settings = Settings::load()?;
    let dir = discovery::runtime_dir()?;
    tokio::runtime::Runtime::new()?.block_on(serve_with_factory(
        settings,
        dir,
        Assets::Embedded,
        |settings| {
            let mut store = storage::Store::open(settings).map_err(std::io::Error::other)?;
            configure(&mut store);
            let dirs = discovery::private_dirs()?;
            let factory = factory.unwrap_or_else(|| Box::new(settings.codex_factory(&dirs[2])));
            Ok(ServiceBackend::new(
                store,
                settings,
                discovery::workspaces()?,
                dirs,
                Some(factory),
            )?)
        },
        |_, link| {
            if std::io::stdout().is_terminal() {
                println!("{link}\nOpen a fresh link with qo open or qo open --print.");
            }
        },
    ))
}
