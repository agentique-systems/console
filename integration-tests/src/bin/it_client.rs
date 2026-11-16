//! The helper client of the integration harness: a real client in a process of its own that
//! follows a `ClientScript` (spec §15.1).
//!
//! `it-client sweep` asks daemons that a killed test run left behind to stop.

fn main() {
    std::process::exit(console_integration_tests::script::helper_main());
}
