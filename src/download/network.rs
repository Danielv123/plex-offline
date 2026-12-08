//! Network gating for the scheduler: "download on Wi-Fi only" and "no network at all".
//! The platform reports the default network (Android: `ConnectivityManager.NetworkCallback`);
//! desktop never reports anything, so `known` stays false and nothing is ever gated.
use serde::{Deserialize, Serialize};

/// Shown in the UI / notification while queued downloads wait for an unmetered network.
pub const WAITING_FOR_WIFI: &str = "Waiting for Wi-Fi";
/// Shown while the device has no usable network.
pub const WAITING_FOR_NETWORK: &str = "Waiting for a network connection";

/// Shown while the platform holds downloads back between background run windows (Android:
/// the app is not visible and no foreground job/service may run; periodic jobs make progress
/// in short bursts).
pub const HELD_IN_BACKGROUND: &str =
    "Continues in the background in short bursts; open the app for full speed";

/// The device's current default network as reported by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct NetworkState {
    /// False until the platform has reported anything (then nothing is gated).
    pub known: bool,
    /// A network with internet capability is available.
    pub connected: bool,
    /// The network is metered (mobile data, metered hotspot). Wi-Fi/Ethernet usually aren't.
    pub metered: bool,
}

/// Why downloads must not run on `net` right now, if they mustn't.
pub fn block_reason(wifi_only: bool, net: NetworkState) -> Option<&'static str> {
    if !net.known {
        return None;
    }
    if !net.connected {
        return Some(WAITING_FOR_NETWORK);
    }
    if wifi_only && net.metered {
        return Some(WAITING_FOR_WIFI);
    }
    None
}

/// Why downloads must not run now: the network reason first (more useful to the user), else
/// the platform's background hold.
pub fn gate(wifi_only: bool, net: NetworkState, held: bool) -> Option<&'static str> {
    block_reason(wifi_only, net).or(held.then_some(HELD_IN_BACKGROUND))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(connected: bool, metered: bool) -> NetworkState {
        NetworkState {
            known: true,
            connected,
            metered,
        }
    }

    #[test]
    fn wifi_only_gating() {
        // Unknown network (desktop): never gated, whatever the setting.
        assert_eq!(block_reason(true, NetworkState::default()), None);
        assert_eq!(block_reason(false, NetworkState::default()), None);
        // Unmetered: always allowed.
        assert_eq!(block_reason(true, net(true, false)), None);
        assert_eq!(block_reason(false, net(true, false)), None);
        // Metered: only allowed when Wi-Fi-only is off.
        assert_eq!(block_reason(true, net(true, true)), Some(WAITING_FOR_WIFI));
        assert_eq!(block_reason(false, net(true, true)), None);
        // No network at all.
        assert_eq!(block_reason(true, net(false, false)), Some(WAITING_FOR_NETWORK));
        assert_eq!(block_reason(false, net(false, true)), Some(WAITING_FOR_NETWORK));
    }

    #[test]
    fn background_hold_ranks_after_network_reasons() {
        assert_eq!(gate(true, net(true, false), false), None);
        assert_eq!(gate(true, net(true, false), true), Some(HELD_IN_BACKGROUND));
        assert_eq!(gate(false, NetworkState::default(), true), Some(HELD_IN_BACKGROUND));
        assert_eq!(gate(true, net(true, true), true), Some(WAITING_FOR_WIFI));
        assert_eq!(gate(true, net(false, false), true), Some(WAITING_FOR_NETWORK));
    }

    #[test]
    fn network_state_json_is_lenient() {
        let n: NetworkState = serde_json::from_str(r#"{"known":true,"metered":true}"#).unwrap();
        assert_eq!(n, NetworkState { known: true, connected: false, metered: true });
    }
}
