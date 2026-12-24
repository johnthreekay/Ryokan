//! Mock helpers: per-method XML-RPC responses on `POST /RPC2`, matched by
//! `<methodName>`. Each helper returns a complete document.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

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

/// A `d.multicall2` row that is only a hash.
pub(super) fn hash_row(hash: &str) -> String {
    format!(
        "<array><data><value><string>{}</string></value></data></array>",
        hash.to_ascii_uppercase()
    )
}

/// The row the look before an add gets for a torrent rtorrent holds, not
/// running, under `label`. `chunks` is whether every chunk is there, then
/// the wanted and the completed ones.
pub(super) fn held_row(hash: &str, chunks: (bool, i64, i64), label: &str) -> String {
    let (complete, wanted, completed) = chunks;
    let partially_done = !complete && wanted == 0 && completed > 0;
    format!(
        "<array><data>\
            <value><string>{}</string></value>\
            <value><i8>{}</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>{}</i8></value>\
            <value><i8>{wanted}</i8></value>\
            <value><i8>{completed}</i8></value>\
            <value><string>{label}</string></value>\
        </data></array>",
        hash.to_ascii_uppercase(),
        i64::from(complete),
        i64::from(partially_done),
    )
}

/// An rtorrent that lists nothing until `load_method` is called, and
/// `rows` from then on.
pub(super) async fn install_load(server: &MockServer, load_method: &str, rows: Vec<String>) {
    let loaded = Arc::new(AtomicBool::new(false));
    let seen = loaded.clone();
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(format!(
            "<methodName>{load_method}</methodName>"
        )))
        .respond_with(move |_: &Request| {
            seen.store(true, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_string(int_response(0))
        })
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(move |_: &Request| {
            let listed: &[String] = if loaded.load(Ordering::SeqCst) {
                &rows
            } else {
                &[]
            };
            ResponseTemplate::new(200).set_body_string(array_response(listed))
        })
        .mount(server)
        .await;
}

/// An rtorrent that lists the torrents whose files `load_method` was given.
pub(super) async fn install_file_loads(server: &MockServer, load_method: &str) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let loaded: Arc<Mutex<Vec<String>>> = Arc::default();
    let given = loaded.clone();
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(format!(
            "<methodName>{load_method}</methodName>"
        )))
        .respond_with(move |request: &Request| {
            let body = String::from_utf8_lossy(&request.body);
            let hash = body
                .split_once("<base64>")
                .and_then(|(_, rest)| rest.split_once("</base64>"))
                .and_then(|(file, _)| STANDARD.decode(file).ok())
                .and_then(|file| crate::services::torrent_file::torrent_info_hash(&file));
            given.lock().unwrap().extend(hash);
            ResponseTemplate::new(200).set_body_string(int_response(0))
        })
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(move |_: &Request| {
            let rows: Vec<String> = loaded.lock().unwrap().iter().map(|h| hash_row(h)).collect();
            ResponseTemplate::new(200).set_body_string(array_response(&rows))
        })
        .mount(server)
        .await;
}

/// A server whose every link is answered with `response`.
pub(super) async fn link_server(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

/// A `.torrent` file and its info-hash.
pub(super) fn torrent_file(name: &str) -> (Vec<u8>, String) {
    let file = format!(
        "d4:infod6:lengthi5e4:name{}:{name}12:piece lengthi16384e6:pieces0:ee",
        name.len()
    )
    .into_bytes();
    let hash = crate::services::torrent_file::torrent_info_hash(&file).expect("a torrent");
    (file, hash)
}

/// The XML-RPC bodies `server` got for `method_name`.
pub(super) async fn calls(server: &MockServer, method_name: &str) -> Vec<String> {
    let tag = format!("<methodName>{method_name}</methodName>");
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|body| body.contains(&tag))
        .collect()
}

/// The names of the XML-RPC methods `server` was called with, in order.
pub(super) async fn methods(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| {
            let body = String::from_utf8_lossy(&r.body).into_owned();
            let (_, rest) = body.split_once("<methodName>")?;
            Some(rest.split_once("</methodName>")?.0.to_string())
        })
        .collect()
}
