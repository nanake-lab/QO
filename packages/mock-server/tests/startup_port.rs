use qo_conformance::{Instance, Mock, Options, Target};
use std::{
    cell::OnceCell,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
};

const MOCK: Mock = Mock(env!("CARGO_BIN_EXE_qo-mock"));

struct OccupyFirstPort(OnceCell<TcpListener>);

impl Target for OccupyFirstPort {
    fn command(&self, root: &Path, port: u16, options: Options) -> Command {
        // Claim the released port before the first child can bind it.
        self.0
            .get_or_init(|| TcpListener::bind(("127.0.0.1", port)).unwrap());
        MOCK.command(root, port, options)
    }

    fn discovery(&self, root: &Path) -> PathBuf {
        MOCK.discovery(root)
    }
}

#[test]
fn initial_bind_conflict_selects_a_new_port_and_restart_keeps_it() {
    let target = OccupyFirstPort(OnceCell::new());
    let mut service = Instance::start(&target, Options::default());
    let chosen = service.port;
    assert_ne!(chosen, target.0.get().unwrap().local_addr().unwrap().port());
    service.restart();
    assert_eq!(service.port, chosen);
}
