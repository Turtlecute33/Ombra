//! The far end of a lab on another machine: the QUIC relay and the WireGuard exit of the test relay of the core
//! (`../obscura-core/src/test_relay/exit.rs`), alone in one small program. `scripts/lab.zsh relay` puts it on a
//! server with Docker (`compose.yaml`), and `scripts/lab.zsh run -r` uses it.
//!
//! `LAB_RELAY_KEY`: 64 hex digits, the seed of all keys. The exit answers only a client that has it.
//! `LAB_RELAY_LISTEN`: the address and the UDP port. Default: 0.0.0.0:47810.
//! `LAB_RELAY_BBR=1`: quinn's BBR in place of Cubic, as in the labs.

#[allow(dead_code)]
#[path = "../../obscura-core/src/test_relay/exit.rs"]
mod exit;

use boringtun::noise::Tunn;
use boringtun::x25519::{PublicKey, StaticSecret};
use std::net::UdpSocket;
use std::sync::Arc;

fn stop(text: String) -> ! {
    eprintln!("error: {text}");
    std::process::exit(2)
}

fn main() {
    // The build of the image runs this, to see that the program starts on an empty image.
    if std::env::args().nth(1).as_deref() == Some("check") {
        println!("ombra-lab-relay");
        return;
    }
    let keys = exit::SeededKeys::from_hex(&std::env::var("LAB_RELAY_KEY").unwrap_or_default())
        .unwrap_or_else(|| stop("LAB_RELAY_KEY must be 64 hex digits".into()));
    let listen = std::env::var("LAB_RELAY_LISTEN").unwrap_or_else(|_| "0.0.0.0:47810".into());
    let socket = UdpSocket::bind(&listen).unwrap_or_else(|error| stop(format!("no UDP socket on {listen}: {error}")));
    let client = PublicKey::from(&StaticSecret::from(keys.client_secret));
    let exit_secret = keys.exit_secret;
    let new_exit = move || Tunn::new(StaticSecret::from(exit_secret), client, None, None, rand::random(), None).unwrap();
    // Three threads, as the relay of the labs on the loopback interface.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let tls = exit::tls_config(&keys.cert, &keys.tls_key, b"h3");
        let server = exit::quic_server(socket, tls, new_exit, Arc::default(), Arc::default());
        println!("the lab relay listens on {listen}");
        server.await
    });
}
