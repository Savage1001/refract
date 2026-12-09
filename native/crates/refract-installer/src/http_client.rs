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
