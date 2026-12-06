use std::time::Duration;

/// Builder for outbound HTTPS calls: HTTPS only, connect/total timeouts as
/// given, default proxy and redirect policy unchanged from a plain builder.
pub(crate) fn https_builder(
    connect_timeout: Duration,
    timeout: Duration,
) -> zed_reqwest::blocking::ClientBuilder {
    zed_reqwest::blocking::Client::builder()
        .https_only(true)
        .connect_timeout(connect_timeout)
        .timeout(timeout)
}

/// Builder for credentials-bearing loopback calls (for example the local
/// OpenCode catalog server): never use a proxy and never follow redirects,
/// so a stray environment proxy or redirect cannot divert the request.
#[cfg(feature = "desktop")]
pub(crate) fn loopback_builder(connect_timeout: Duration) -> zed_reqwest::blocking::ClientBuilder {
    zed_reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(zed_reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
}
