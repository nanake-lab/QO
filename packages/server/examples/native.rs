//! Run `native METHOD [--task UUID] [--follow]` with one JSON params object on stdin.
//! Set QO_OWNER_KEY to the creator's private key for create/attach. Use --task to
//! reattach before an owner-only RPC. Replies and notifications are JSON lines.
//! For replay, pass the last applied afterCursor to events.subscribe with --follow.
use serde_json::{Value, json};
use std::{env, io, net::TcpStream};
use tungstenite::{Message, WebSocket};

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let usage = || io::Error::other("usage: native METHOD [--task UUID] [--follow] < params.json");
    let method = args.next().ok_or_else(usage)?;
    let mut task = None;
    let mut follow = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--task" => task = Some(args.next().ok_or_else(usage)?),
            "--follow" => follow = true,
            _ => return Err(usage()),
        }
    }
    let mut params: Value = serde_json::from_reader(io::stdin().lock())?;
    if !params.is_object() {
        return Err(io::Error::other("expected a JSON params object"));
    }
    let owner_key = || env::var("QO_OWNER_KEY").map_err(|_| io::Error::other("set QO_OWNER_KEY"));
    let mut socket = qo_server::connect_native()?;
    if let Some(task) = task {
        call(
            &mut socket,
            2,
            "task.attach",
            json!({"taskId":task,"ownerKey":owner_key()?}),
        )?;
    }
    if matches!(method.as_str(), "task.create" | "task.attach") {
        params["ownerKey"] = json!(owner_key()?);
    }
    let reply = call(&mut socket, 3, &method, params)?;
    println!("{reply}");
    if follow {
        loop {
            println!("{}", receive(&mut socket)?);
        }
    }
    Ok(())
}

fn call(
    socket: &mut WebSocket<TcpStream>,
    id: u8,
    method: &str,
    params: Value,
) -> io::Result<Value> {
    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    socket
        .send(Message::Text(request.to_string().into()))
        .map_err(io::Error::other)?;
    loop {
        let frame = receive(socket)?;
        if frame.get("method").is_some() {
            println!("{frame}");
        } else if frame["id"] == id && frame.get("result").is_some() {
            return Ok(frame);
        } else if frame["id"] == id && frame.get("error").is_some() {
            return Err(io::Error::other(format!(
                "{method}: {}",
                frame["error"]["message"]
            )));
        } else {
            return Err(io::Error::other("unexpected RPC response"));
        }
    }
}

fn receive(socket: &mut WebSocket<TcpStream>) -> io::Result<Value> {
    loop {
        match socket.read().map_err(io::Error::other)? {
            Message::Text(text) => return Ok(serde_json::from_str(&text)?),
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return Err(io::Error::other("QO connection closed or invalid frame")),
        }
    }
}
