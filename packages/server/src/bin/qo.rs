use std::{env, io, process};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "open" => qo_server::open_browser(),
        [cmd, flag] if cmd == "open" && flag == "--print" => {
            println!("{}", qo_server::DesktopClient::discover()?.login_link()?);
            Ok(())
        }
        [cmd, harness] if cmd == "login" && harness == "codex" => {
            let status = qo_server::login_codex()?;
            #[cfg(unix)]
            if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
                process::exit(128 + signal);
            }
            process::exit(status.code().unwrap_or(1))
        }
        _ => Err(io::Error::other(
            "usage: qo open [--print] | qo login codex",
        )),
    }
}
