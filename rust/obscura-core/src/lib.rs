#[macro_use]
pub mod rate_limited_log;

/// The behaviour that is different on Ombra Mac (Ombra patches P55 to P59): a Mac has a fast uplink most of the time, and it
/// wakes from sleep in another way than a phone. The feature `phone` turns it off, so that the host tests and the labs can
/// also run the behaviour of the Android app.
pub(crate) const MAC_CLIENT: bool = cfg!(all(target_os = "macos", not(feature = "phone")));

pub mod backoff;
// A copy of quinn's code: it keeps quinn's `as` conversions.
#[allow(clippy::as_conversions)]
mod bbr;
mod bytes_arena;
pub mod client_state;
pub mod config;
mod datagram_coalescer;
pub mod errors;
pub mod exit_selection;
pub mod ffi_helpers;
pub mod hosting;
mod hosting_table;
pub mod int_helper;
pub mod manager;
pub mod manager_cmd;
pub mod net;
pub mod network_config;
pub mod quic_tuning;
pub mod quicwg;
pub mod relay_selection;
#[cfg(all(target_os = "macos", feature = "connected-udp"))]
mod relay_socket;
mod serde_safe;
pub mod tokio;
pub mod tunnel_state;
pub mod udp_tunnel;
pub mod ui_config;
pub mod version;
pub mod wg_key_store;

#[cfg(test)]
mod backoff_test;
#[cfg(test)]
mod kotlin_contract_test;
// Test-only measurement code: its statistics use float `as` conversions.
#[cfg(test)]
#[allow(clippy::as_conversions)]
mod lab;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;
mod cached_value;
mod constants;
pub mod debug_bundle;
mod dns;
mod handover;
#[cfg(target_os = "linux")]
pub mod linux;
mod liveness;
pub mod local_network;
pub mod logging;
pub mod os;
pub mod positive_u31;
#[cfg(test)]
mod test_relay;
mod wake_instant;
mod wg_control_message_header;
