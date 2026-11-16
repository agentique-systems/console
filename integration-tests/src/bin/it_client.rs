//! The helper client of the integration harness: a real client in a process of its own that
//! follows a `ClientScript` (spec §14.1 "Multiplexer", §14.3 Spike C).
//!
//! `it-client sweep` asks daemons that a killed test run left behind to stop.

fn main() {
    std::process::exit(console_integration_tests::script::helper_main());
}
