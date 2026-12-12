//! Bootstrap a Codex subscription call without routing it through an API-key provider.
//! Protocol adapted from MIT-licensed omp-superagent (dbc-hbin, 2026), revision `9b831e8`.

use cataly_voice::CodexConnection;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn connect(
    _offer: &str,
    _voice: &str,
    _instructions: &str,
) -> std::future::Ready<Result<CodexConnection, String>> {
    std::future::ready(Err(
        "Codex subscription voice is available only on Linux, macOS and Windows".into(),
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod account;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod broker;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod transport;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) async fn connect(
    offer: &str,
    voice: &str,
    instructions: &str,
) -> Result<CodexConnection, String> {
    transport::validate_offer(offer, voice)?;
    let login = broker::read_login().await?;
    transport::connect(offer, voice, instructions, login).await
}
