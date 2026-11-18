//! The benchmarks of this package under the driver of `console_benchmarks::suite` (spec §1.5):
//! the C-2.0 codec and the local endpoint.
//!
//! ```text
//! cargo xtask bench --os linux-arm64 --metric M-04.codec
//! ```

use std::process::ExitCode;

use console_benchmarks::{endpoint, protocol, suite};

fn main() -> ExitCode {
    suite::main("suite", &[protocol::GROUP, endpoint::GROUP])
}
