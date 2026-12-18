use c2_config::RelayTlsTrust;

pub fn client_builder() -> reqwest::ClientBuilder {
    let tls = c2_http::relay_tls_config(&RelayTlsTrust::SystemDefault).unwrap();
    reqwest::Client::builder().tls_backend_preconfigured(tls)
}
