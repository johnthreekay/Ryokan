//! Mock helpers: per-method XML-RPC responses on `POST /RPC2`, matched by
//! `<methodName>`. Each helper returns a complete document.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::services::download_client::rtorrent::RtorrentClient;

/// Wrap a `<value>…</value>` inside an XML-RPC `<methodResponse>`.
pub(super) fn method_response(inner_value_xml: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?>\
         <methodResponse>\
         <params><param>{inner_value_xml}</param></params>\
         </methodResponse>"
    )
}

/// A single `<i4>`, what `load.start_verbose`, `d.pause` and `d.erase`
/// return.
pub(super) fn int_response(n: i64) -> String {
    method_response(&format!("<value><i4>{n}</i4></value>"))
}

/// An array of rows, the `d.multicall2` / `f.multicall` shape. Each row is
/// already `<array><data>…</data></array>` text.
pub(super) fn array_response(rows: &[String]) -> String {
    let data: String = rows.iter().map(|r| format!("<value>{r}</value>")).collect();
    method_response(&format!(
        "<value><array><data>{data}</data></array></value>"
    ))
}

/// Answer every call of `method_name` with `body`.
pub(super) async fn install_xmlrpc(server: &MockServer, method_name: &str, body: String) {
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(format!(
            "<methodName>{method_name}</methodName>"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

/// A mock server and a client on it. rtorrent has no session handshake.
pub(super) async fn new_fixture() -> (MockServer, RtorrentClient) {
    let server = MockServer::start().await;
    let client = RtorrentClient::new(&server.uri(), "", "", "ryokan-test");
    (server, client)
}
