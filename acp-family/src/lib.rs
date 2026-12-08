//! Steery's drivers for the harnesses that speak the Agent Client Protocol (ACP).
//!
//! One library, one binary per harness. [`Harness`] names each one; each harness's driver
//! lives in its own module and answers the program protocol for it alone. What two of them
//! share, such as reading ACP's `session/update` records, is a module of its own.

mod antigravity;
mod gemini;
mod harness;
mod jsonc;
mod listing;
mod turn;

pub use harness::Harness;

/// Serve the driver for `harness` on standard input and output. Each binary is also the
/// turn mode that its `start` plans: `<binary> turn ...`.
pub async fn serve(harness: Harness) -> std::io::Result<()> {
    match harness {
        Harness::Gemini => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(gemini::drive::Turns::new(), std::env::args().skip(2)).await,
            _ => steery_sdk::serve(|_notifier| gemini::Driver::default()).await,
        },
        Harness::Antigravity => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(antigravity::drive::Turns, std::env::args().skip(2)).await,
            _ => steery_sdk::serve(antigravity::Driver::new).await,
        },
    }
}
