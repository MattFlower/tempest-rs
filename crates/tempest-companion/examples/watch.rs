//! A WebSocket client for trying the daemon by hand: prints each message
//! from `/v1/events`, one JSON object per line.
//!
//! `cargo run -p tempest-companion --example watch -- [--port N] [--token T] [--since EPOCH:SEQ]`
//! (the token defaults to `TEMPEST_COMPANION_TOKEN`).

use futures_util::StreamExt;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut port = 7419u16;
    let mut token = std::env::var("TEMPEST_COMPANION_TOKEN").unwrap_or_default();
    let mut query = String::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().unwrap_or_default();
        match arg.as_str() {
            "--port" => port = value.parse().expect("a port number"),
            "--token" => token = value,
            "--since" => {
                let (epoch, seq) = value.split_once(':').expect("EPOCH:SEQ");
                query = format!("?epoch={epoch}&since={seq}");
            }
            other => panic!("unknown argument {other}"),
        }
    }
    let mut request =
        format!("ws://127.0.0.1:{port}/v1/events{query}").into_client_request().unwrap();
    request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = match tokio_tungstenite::connect_async(request).await {
        Ok(connected) => connected,
        Err(error) => {
            eprintln!("watch: {error}");
            std::process::exit(1);
        }
    };
    while let Some(Ok(message)) = socket.next().await {
        if let Message::Text(text) = message {
            println!("{text}");
        }
    }
}
