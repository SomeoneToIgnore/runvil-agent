//! Stamp the shared host once so the CLI and daemon report the same UTC minute.
//!
//! ## Invariants
//! - A cached build keeps its original timestamp. No Git checkout is required.

fn main() {
    for path in ["..", "../../Cargo.toml", "../../Cargo.lock", "../../docs"] {
        println!("cargo:rerun-if-changed={path}");
    }
    let now = time::OffsetDateTime::now_utc();
    println!(
        "cargo:rustc-env=RUNVIL_BUILT_AT={} {:02}:{:02} UTC",
        now.date(),
        now.hour(),
        now.minute()
    );
}
