//! Response compression and the cache policy of `/static`, built here
//! rather than inline in `main.rs` so tests can reach them.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::future::BoxFuture;
use tower::layer::util::Stack;
use tower::{Layer, Service};
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};

/// The files under `/static`, with no answer of its own for a folder.
///
/// `ServeDir` sends a folder asked for without its slash (`/static/css`)
/// to the address with one, and builds that `Location` from the
/// request's own address with an `unwrap`. Since `http` 1.6 text
/// holding a non-ASCII character is not a header value, so
/// `/static/css?é` with the bytes sent raw (as curl sends them)
/// panicked the connection's task, on a route that needs no session.
/// No folder under `static/` has an `index.html`, so that redirect only
/// ever led to a 404. A folder is now a 404 at once.
pub fn static_files(dir: impl AsRef<std::path::Path>) -> tower_http::services::ServeDir {
    tower_http::services::ServeDir::new(dir).append_index_html_on_directories(false)
}

/// Brotli/gzip compression for every response. The series page and the
/// stylesheets are highly compressible and ship on every navigation;
/// a client that doesn't advertise support gets the body unchanged.
///
/// Two layers. [`TextCompressLayer`] takes a whole page, JSON body,
/// stylesheet or script and compresses it off the async workers,
/// reusing the bytes when the same body comes again. Everything it
/// leaves alone (other types, bodies of unknown size, ranges) reaches
/// tower-http's streaming layer outside it, which passes on what the
/// inner layer already encoded.
pub fn compression() -> Stack<TextCompressLayer, CompressionLayer<impl Predicate>> {
    Stack::new(TextCompressLayer::new(), streaming_compression())
}

/// tower-http's streaming compression, for what [`TextCompressLayer`]
/// leaves alone.
///
/// Archives are already gzip: re-encoding them wastes CPU on the slowest
/// responses the app serves and, until the download stream was fused,
/// tripped the layer's end-of-body re-poll into a panic. `font/woff2` is
/// compressed already too, and compressing it again also drops its
/// Content-Length. The predicate keeps the defaults (size floor, images,
/// SSE) and adds those two.
fn streaming_compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new()
        .br(true)
        .gzip(true)
        // One quality for every algorithm: brotli 5 is about 18% smaller
        // than the default 4 on the One Piece page for ~10 ms more, and
        // gzip moves from 6 to 5, which matters little as browsers ask for br.
        .quality(CompressionLevel::Precise(5))
        .compress_when(
            DefaultPredicate::new()
                .and(NotForContentType::new("application/gzip"))
                .and(NotForContentType::new("font/woff2")),
        )
}

/// The types [`TextCompressLayer`] compresses whole.
const TEXT_TYPES: [&str; 5] = [
    "text/html",
    "application/json",
    "text/css",
    "text/javascript",
    "application/javascript",
];
/// tower-http's own floor. Above it its streaming brotli took a fresh
/// 1.2 MB of buffers for every response, a 947-byte stylesheet included.
const MIN_TEXT: usize = 32;
/// The largest body collected whole (One Piece's page is about 3.4 MB).
const MAX_TEXT: usize = 8 << 20;
/// Brotli quality and gzip level, the same as `streaming_compression`.
const LEVEL: u32 = 5;

/// The codings [`TextCompressLayer`] produces, in tower-http's order of
/// preference at equal q (identity, then gzip, then brotli).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Coding {
    Identity,
    Gzip,
    Br,
}

impl Coding {
    fn header_value(self) -> HeaderValue {
        HeaderValue::from_static(match self {
            Coding::Identity => "identity",
            Coding::Gzip => "gzip",
            Coding::Br => "br",
        })
    }
}

/// A q-value in thousandths, or `None` for one tower-http rejects.
fn q_value(param: Option<&str>) -> Option<u16> {
    let Some(param) = param else {
        return Some(1000);
    };
    let rest = param.trim().strip_prefix(['q', 'Q'])?.strip_prefix('=')?;
    let (whole, fraction) = rest.split_once('.').unwrap_or((rest, ""));
    let whole = match whole {
        "0" => 0,
        "1" => 1000,
        _ => return None,
    };
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let fraction = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(digit, scale)| u16::from(digit - b'0') * scale)
        .sum::<u16>();
    (whole + fraction <= 1000).then_some(whole + fraction)
}

/// The coding tower-http's layer would pick for this request (br and
/// gzip enabled, the `*` wildcard and q=0 honored), so the two layers
/// never disagree. `None` is tower-http's 406.
fn negotiate(headers: &HeaderMap) -> Option<Coding> {
    let items = || {
        headers
            .get_all(header::ACCEPT_ENCODING)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(|item| {
                let mut parts = item.splitn(2, ';');
                (parts.next().unwrap_or_default().trim(), parts.next())
            })
    };
    let explicit: Vec<(Coding, u16)> = items()
        .filter_map(|(name, param)| {
            let coding = if name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip")
            {
                Coding::Gzip
            } else if name.eq_ignore_ascii_case("br") {
                Coding::Br
            } else if name.eq_ignore_ascii_case("identity") {
                Coding::Identity
            } else {
                return None;
            };
            Some((coding, q_value(param)?))
        })
        .collect();
    let best = |candidates: &mut dyn Iterator<Item = (Coding, u16)>| {
        candidates
            .filter(|&(_, q)| q > 0)
            .max_by_key(|&(coding, q)| (q, coding))
            .map(|(coding, _)| coding)
    };
    match items().find_map(|(name, param)| (name == "*").then(|| q_value(param)).flatten()) {
        None => {
            let identity_refused = explicit.contains(&(Coding::Identity, 0));
            best(&mut explicit.iter().copied()).or((!identity_refused).then_some(Coding::Identity))
        }
        Some(wildcard) => best(
            &mut [Coding::Identity, Coding::Gzip, Coding::Br]
                .into_iter()
                .map(|coding| {
                    let q = explicit.iter().find(|(c, _)| *c == coding).map(|&(_, q)| q);
                    (coding, q.unwrap_or(wildcard))
                }),
        ),
    }
}

/// Compresses a whole text body (a page, JSON, a stylesheet, a script)
/// in one go and keeps the result for the next identical body.
///
/// tower-http's streaming brotli zero-filled about 200 MB of growing
/// buffers for One Piece's page and ran 25 to 35 ms on a Tokio worker on
/// every view; static files were brotli-encoded again on every request
/// and left their buffers in the allocator. Here the encoder is sized to
/// the body (window, size hint) and runs on a thread of its own
/// ([`Encoder`]), and a body rendered byte for byte again (a page viewed
/// twice, every stylesheet) is answered from [`TextCache`]. The page is
/// still rendered for every request, so a kept entry is never stale.
///
/// Acts on GET 200 responses with no Content-Encoding or Content-Range,
/// one of [`TEXT_TYPES`], a known size from 32 bytes to 8 MiB, and a
/// request whose Accept-Encoding takes br or gzip. Anything else passes
/// through untouched.
#[derive(Clone)]
pub struct TextCompressLayer {
    cache: Arc<TextCache>,
    encoder: Encoder,
}

impl TextCompressLayer {
    fn new() -> Self {
        let cache = Arc::new(TextCache::new());
        Self {
            encoder: Encoder::start(cache.clone()),
            cache,
        }
    }
}

impl<S> Layer<S> for TextCompressLayer {
    type Service = TextCompress<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TextCompress {
            inner,
            layer: self.clone(),
        }
    }
}

/// The service [`TextCompressLayer`] builds.
#[derive(Clone)]
pub struct TextCompress<S> {
    inner: S,
    layer: TextCompressLayer,
}

impl<S, ReqBody, ResBody> Service<axum::http::Request<ReqBody>> for TextCompress<S>
where
    S: Service<axum::http::Request<ReqBody>, Response = axum::http::Response<ResBody>>,
    S::Future: Send + 'static,
    ResBody: HttpBody<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<axum::BoxError>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: axum::http::Request<ReqBody>) -> Self::Future {
        let coding = if req.method() == Method::GET {
            negotiate(req.headers()).filter(|&coding| coding != Coding::Identity)
        } else {
            None
        };
        let response = self.inner.call(req);
        let Some(coding) = coding else {
            return Box::pin(async move { Ok(response.await?.map(Body::new)) });
        };
        let layer = self.layer.clone();
        Box::pin(async move {
            let response = response.await?.map(Body::new);
            Ok(compress_whole(response, coding, &layer).await)
        })
    }
}

/// Whether the response is one [`TextCompressLayer`] takes.
fn takes_whole(response: &Response) -> bool {
    let headers = response.headers();
    let essence = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    let size = response.body().size_hint().exact().or_else(|| {
        headers
            .get(header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    });
    response.status() == StatusCode::OK
        && !headers.contains_key(header::CONTENT_ENCODING)
        && !headers.contains_key(header::CONTENT_RANGE)
        && essence.is_some_and(|essence| TEXT_TYPES.iter().any(|t| essence.eq_ignore_ascii_case(t)))
        && size.is_some_and(|size| (MIN_TEXT as u64..=MAX_TEXT as u64).contains(&size))
}

async fn compress_whole(response: Response, coding: Coding, layer: &TextCompressLayer) -> Response {
    if !takes_whole(&response) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // Hashed as it arrives and kept in its pieces (a file comes in 64 KiB
    // reads): joined only on a miss, so a hit copies nothing.
    let mut pieces = Vec::new();
    let mut hasher = layer.cache.keys.build_hasher();
    let mut len = 0;
    let mut stream = body.into_data_stream();
    while let Some(piece) = futures_util::StreamExt::next(&mut stream).await {
        let piece = piece.and_then(|piece| {
            len += piece.len();
            (len <= MAX_TEXT)
                .then_some(piece)
                .ok_or_else(|| axum::Error::new("body longer than it said"))
        });
        match piece {
            Ok(piece) => {
                hasher.write(&piece);
                pieces.push(piece);
            }
            Err(error) => {
                // The body failed part way (a file read error): the
                // client sees the failure, as it would have without this
                // layer.
                parts.headers.remove(header::CONTENT_LENGTH);
                let failed = futures_util::stream::once(std::future::ready(Err::<Bytes, _>(error)));
                return Response::from_parts(parts, Body::from_stream(failed));
            }
        }
    }
    let key = Key {
        hash: hasher.finish(),
        len,
        coding,
    };
    let raw = || match &pieces[..] {
        [one] => one.clone(),
        many => Bytes::from(many.concat()),
    };
    let found = match layer.cache.get(&key) {
        Some(hit) => Some(hit),
        None => layer.encoder.encode(key, raw()).await,
    };
    let Some(encoded) = found else {
        // The encoder failed: send the body as it came, and tower-http's
        // layer compresses it as before.
        return Response::from_parts(parts, Body::from(raw()));
    };
    // What tower-http does to a response it compresses, except that the
    // length is known here.
    let headers = &mut parts.headers;
    headers.insert(header::CONTENT_ENCODING, coding.header_value());
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(encoded.len()));
    headers.remove(header::ACCEPT_RANGES);
    let varies = headers.get_all(header::VARY).iter().any(|value| {
        value
            .as_bytes()
            .windows(b"accept-encoding".len())
            .any(|w| w.eq_ignore_ascii_case(b"accept-encoding"))
    });
    if !varies {
        headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    Response::from_parts(parts, Body::from(encoded))
}

/// The thread every [`TextCompressLayer`] miss is encoded on, one body at
/// a time. On `spawn_blocking` the encoders' buffers landed in the
/// allocator arenas of whichever blocking threads ran them, and stayed
/// there: a first load of the stylesheets over six connections kept
/// 17 to 28 MB. One thread keeps that to one encoder's worth. A miss is
/// rare (once per stylesheet, once per change of a page), so queueing
/// costs little.
#[derive(Clone)]
struct Encoder {
    jobs: tokio::sync::mpsc::Sender<Job>,
}

struct Job {
    key: Key,
    raw: Bytes,
    done: tokio::sync::oneshot::Sender<Option<Bytes>>,
}

impl Encoder {
    /// Starts the thread, which ends when the last clone is dropped. If
    /// it cannot start, every miss is left to tower-http's layer.
    fn start(cache: Arc<TextCache>) -> Self {
        let (jobs, mut queue) = tokio::sync::mpsc::channel::<Job>(64);
        let _ = std::thread::Builder::new()
            .name("ryokan-compress".into())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    // A body queued twice (two views at once) is encoded once.
                    let encoded = cache.get(&job.key).or_else(|| {
                        let raw = &job.raw;
                        let encoded = std::panic::catch_unwind(|| encode(raw, job.key.coding));
                        let encoded = encoded.ok().flatten()?;
                        cache.put(job.key, encoded.clone());
                        Some(encoded)
                    });
                    let _ = job.done.send(encoded);
                }
            });
        Self { jobs }
    }

    /// The body encoded, and kept in the cache, or `None` if that failed.
    async fn encode(&self, key: Key, raw: Bytes) -> Option<Bytes> {
        let (done, encoded) = tokio::sync::oneshot::channel();
        self.jobs.send(Job { key, raw, done }).await.ok()?;
        encoded.await.ok().flatten()
    }
}

/// The smallest brotli window that holds the whole body (a window is
/// `2^bits - 16` bytes), at most 22 (4 MiB, brotli's default). At least
/// 17: at 16 or below brotli switches to a hasher whose tables take
/// 34 MB, for a body of a few kilobytes.
fn window_bits(len: usize) -> i32 {
    (17..22)
        .find(|bits| (1usize << bits) - 16 >= len)
        .unwrap_or(22)
}

/// A body longer than this goes to brotli in pieces of this size, with a
/// flush after each. The encoder sizes its per-metablock buffers to the
/// input it holds and regrows them for every 64 KiB it is given, so the
/// One Piece page (3.4 MB, one metablock) allocated 200 MB in growing
/// buffers. Ending a metablock every 512 KiB keeps that to about 20 MB,
/// for about 0.4% more output.
const BROTLI_PIECE: usize = 512 << 10;

/// The body encoded at [`LEVEL`]. Blocking: [`Encoder`]'s thread runs it.
fn encode(raw: &[u8], coding: Coding) -> Option<Bytes> {
    let mut out = Vec::with_capacity(raw.len() / 4 + 64);
    match coding {
        Coding::Br => {
            let pieces = raw.len() > BROTLI_PIECE;
            let params = brotli::enc::BrotliEncoderParams {
                quality: LEVEL as i32,
                lgwin: window_bits(raw.len()),
                // An input block the size of a piece; 0 is brotli's
                // default (64 KiB).
                lgblock: if pieces {
                    BROTLI_PIECE.ilog2() as i32
                } else {
                    0
                },
                size_hint: raw.len(),
                mode: brotli::enc::backward_references::BrotliEncoderMode::BROTLI_MODE_TEXT,
                ..Default::default()
            };
            let mut writer = brotli::CompressorWriter::with_params(out, 32 << 10, &params);
            let mut rest = raw.chunks(BROTLI_PIECE).peekable();
            while let Some(piece) = rest.next() {
                writer.write_all(piece).ok()?;
                if rest.peek().is_some() {
                    writer.flush().ok()?;
                }
            }
            out = writer.finish().ok()?;
        }
        Coding::Gzip => {
            let mut encoder = flate2::write::GzEncoder::new(out, flate2::Compression::new(LEVEL));
            encoder.write_all(raw).ok()?;
            out = encoder.finish().ok()?;
        }
        Coding::Identity => return None,
    }
    out.shrink_to_fit();
    Some(Bytes::from(out))
}

/// Encoded bodies kept for reuse, keyed by the raw body's SipHash (keys
/// drawn at random per process, so nobody can aim a collision), its
/// length and the coding.
///
/// Bounded at [`TextCache::MAX_ENTRIES`] entries and
/// [`TextCache::MAX_BYTES`] of encoded bytes, an entry larger than
/// [`TextCache::MAX_ENTRY`] is not kept, and past a bound the least
/// recently used entry is dropped. A body under
/// [`TextCache::MIN_KEPT`] is encoded again each time, which is quick:
/// kept, a polled fragment that changes would push out entries worth
/// keeping. One per [`TextCompressLayer`], which
/// `main.rs` builds once, so one for the process.
struct TextCache {
    keys: RandomState,
    entries: Mutex<Entries>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    hash: u64,
    len: usize,
    coding: Coding,
}

#[derive(Default)]
struct Entries {
    map: HashMap<Key, (Bytes, u64)>,
    bytes: usize,
    clock: u64,
    #[cfg(test)]
    hits: u64,
}

impl TextCache {
    const MAX_ENTRIES: usize = 64;
    const MAX_ENTRY: usize = 1 << 20;
    const MAX_BYTES: usize = 8 << 20;
    const MIN_KEPT: usize = 1024;

    fn new() -> Self {
        Self {
            keys: RandomState::new(),
            entries: Mutex::new(Entries::default()),
        }
    }

    fn get(&self, key: &Key) -> Option<Bytes> {
        let mut entries = self.entries.lock().unwrap();
        entries.clock += 1;
        let now = entries.clock;
        let (bytes, used) = entries.map.get_mut(key)?;
        *used = now;
        let bytes = bytes.clone();
        #[cfg(test)]
        {
            entries.hits += 1;
        }
        Some(bytes)
    }

    fn put(&self, key: Key, encoded: Bytes) {
        if key.len < Self::MIN_KEPT || encoded.len() > Self::MAX_ENTRY {
            return;
        }
        let mut entries = self.entries.lock().unwrap();
        entries.clock += 1;
        let now = entries.clock;
        entries.bytes += encoded.len();
        if let Some((old, _)) = entries.map.insert(key, (encoded, now)) {
            entries.bytes -= old.len();
        }
        while entries.map.len() > Self::MAX_ENTRIES || entries.bytes > Self::MAX_BYTES {
            let Some(oldest) = entries
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some((gone, _)) = entries.map.remove(&oldest) {
                entries.bytes -= gone.len();
            }
        }
    }
}

const STAMPED: &str = "public, max-age=31536000, immutable";
const UNSTAMPED: &str = "public, max-age=3600";

/// The `Cache-Control` a `/static` response gets. The templates stamp
/// every script and stylesheet URL with `?v=<asset_version>`, drawn once
/// per process, so a URL with the current stamp never changes content
/// and is cached for a year. Anything else (fonts and license files
/// referenced from CSS, a stamp from before a restart) keeps an hour.
pub fn static_cache_control(query: Option<&str>, status: StatusCode) -> HeaderValue {
    let stamped = query.is_some_and(|q| {
        q.split('&')
            .any(|pair| pair.strip_prefix("v=") == Some(crate::asset_version()))
    });
    if stamped && (status.is_success() || status == StatusCode::NOT_MODIFIED) {
        HeaderValue::from_static(STAMPED)
    } else {
        HeaderValue::from_static(UNSTAMPED)
    }
}

/// `axum::middleware::from_fn` handler for `/static`: sets
/// [`static_cache_control`] unless the response carries its own.
pub async fn apply_static_cache_control(req: Request, next: Next) -> Response {
    let query = req.uri().query().map(str::to_owned);
    let mut response = next.run(req).await;
    let value = static_cache_control(query.as_deref(), response.status());
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(value);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    fn static_app(dir: &std::path::Path) -> Router {
        Router::new().nest_service(
            "/static",
            tower::ServiceBuilder::new()
                .layer(axum::middleware::from_fn(apply_static_cache_control))
                .service(static_files(dir)),
        )
    }

    #[tokio::test]
    async fn a_folder_is_a_404_whatever_its_query_holds() {
        // With `ServeDir`'s own redirect for a folder, the third of
        // these panicked under `http` 1.6 (see `static_files`).
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("css")).unwrap();
        std::fs::write(dir.path().join("css/app.css"), "a{}").unwrap();
        let app = static_app(dir.path());
        let status = |uri: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };
        for uri in [
            "/static/css",
            "/static/css?x=1",
            "/static/css?é",
            "/static/css/",
        ] {
            assert_eq!(status(uri).await, StatusCode::NOT_FOUND, "{uri}");
        }
        // A file in the folder is served, raw query bytes or not.
        assert_eq!(status("/static/css/app.css?é").await, StatusCode::OK);
    }

    async fn cache_control_for(app: &Router, uri: &str) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let value = response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_string();
        (response.status(), value)
    }

    #[tokio::test]
    async fn only_the_current_stamp_is_cached_for_a_year() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), "console.log(1);").unwrap();
        let app = static_app(dir.path());
        let stamp = crate::asset_version();

        let stamped = cache_control_for(&app, &format!("/static/app.js?v={stamp}")).await;
        assert_eq!(stamped, (StatusCode::OK, STAMPED.to_string()));
        let among_others = cache_control_for(&app, &format!("/static/app.js?x=1&v={stamp}")).await;
        assert_eq!(among_others.1, STAMPED);

        for uri in [
            "/static/app.js".to_string(),
            "/static/app.js?v=000000000000".to_string(),
            format!("/static/app.js?v={stamp}0"),
            format!("/static/app.js?w={stamp}"),
        ] {
            assert_eq!(
                cache_control_for(&app, &uri).await,
                (StatusCode::OK, UNSTAMPED.to_string()),
                "{uri}"
            );
        }

        let missing = cache_control_for(&app, &format!("/static/gone.js?v={stamp}")).await;
        assert_eq!(missing, (StatusCode::NOT_FOUND, UNSTAMPED.to_string()));
    }

    async fn encoding_for(content_type: &'static str) -> Option<String> {
        let body = "x".repeat(4096);
        let app = Router::new()
            .route(
                "/",
                get(move || async move { ([(header::CONTENT_TYPE, content_type)], body) }),
            )
            .layer(compression());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ACCEPT_ENCODING, "br, gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn pages_are_compressed_and_fonts_and_archives_are_not() {
        assert_eq!(
            encoding_for("text/html; charset=utf-8").await.as_deref(),
            Some("br")
        );
        assert_eq!(encoding_for("font/woff2").await, None);
        assert_eq!(encoding_for("application/gzip").await, None);
    }

    /// About 1.5 MB of rows that differ, so the body goes to brotli in
    /// pieces ([`BROTLI_PIECE`]).
    fn big_page() -> String {
        (0..40_000)
            .map(|i| {
                format!(
                    "<tr><td>{i}</td><td>Episode {}</td></tr>\n",
                    i * 7919 % 10007
                )
            })
            .collect()
    }

    fn text_app(text: &TextCompressLayer, content_type: &'static str, body: String) -> Router {
        Router::new()
            .route(
                "/",
                get(move || async move { ([(header::CONTENT_TYPE, content_type)], body) }),
            )
            .layer(Stack::new(text.clone(), streaming_compression()))
    }

    async fn fetch(app: &Router, accept: &str) -> (axum::http::response::Parts, Bytes) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ACCEPT_ENCODING, accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        (parts, axum::body::to_bytes(body, usize::MAX).await.unwrap())
    }

    fn decode(coding: &str, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        match coding {
            "br" => brotli::BrotliDecompress(&mut &body[..], &mut out).unwrap(),
            "gzip" => {
                std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(body), &mut out)
                    .unwrap();
            }
            other => panic!("{other}"),
        }
        out
    }

    fn header_str(parts: &axum::http::response::Parts, name: header::HeaderName) -> &str {
        parts
            .headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }

    fn cached(text: &TextCompressLayer) -> (usize, u64) {
        let entries = text.cache.entries.lock().unwrap();
        (entries.map.len(), entries.hits)
    }

    #[tokio::test]
    async fn a_whole_page_is_compressed_with_its_length_and_decodes_to_itself() {
        let page = big_page();
        assert!(page.len() > 2 * BROTLI_PIECE);
        for coding in ["br", "gzip"] {
            let text = TextCompressLayer::new();
            let app = text_app(&text, "text/html; charset=utf-8", page.clone());
            let (parts, body) = fetch(&app, coding).await;
            assert_eq!(parts.status, StatusCode::OK);
            assert_eq!(header_str(&parts, header::CONTENT_ENCODING), coding);
            assert_eq!(header_str(&parts, header::VARY), "accept-encoding");
            assert_eq!(
                header_str(&parts, header::CONTENT_LENGTH),
                body.len().to_string()
            );
            assert!(body.len() < page.len() / 4, "{coding}: {}", body.len());
            assert_eq!(decode(coding, &body), page.as_bytes(), "{coding}");
            assert_eq!(cached(&text), (1, 0), "{coding}");
        }
    }

    #[tokio::test]
    async fn the_same_body_again_is_answered_from_the_cache() {
        let text = TextCompressLayer::new();
        let page = big_page();
        let app = text_app(&text, "text/html; charset=utf-8", page.clone());
        let (_, first) = fetch(&app, "gzip, deflate, br").await;
        assert_eq!(cached(&text), (1, 0));
        let (parts, second) = fetch(&app, "gzip, deflate, br").await;
        assert_eq!(cached(&text), (1, 1));
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "br");
        assert_eq!(first, second);
        // The other coding is an entry of its own.
        let (parts, body) = fetch(&app, "gzip").await;
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "gzip");
        assert_eq!(decode("gzip", &body), page.as_bytes());
        assert_eq!(cached(&text), (2, 1));
    }

    #[tokio::test]
    async fn a_static_file_read_in_pieces_is_compressed_and_kept() {
        // `ServeDir` reads 64 KiB at a time and sends the length ahead.
        let dir = tempfile::tempdir().unwrap();
        let script = big_page().replace("tr>", "script>");
        std::fs::write(dir.path().join("app.js"), &script).unwrap();
        let text = TextCompressLayer::new();
        let app = Router::new()
            .nest_service("/static", static_files(dir.path()))
            .layer(Stack::new(text.clone(), streaming_compression()));
        for hits in [0, 1] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/static/app.js")
                        .header(header::ACCEPT_ENCODING, "br")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.headers()[header::CONTENT_ENCODING], "br");
            assert!(!response.headers().contains_key(header::ACCEPT_RANGES));
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(decode("br", &body), script.as_bytes());
            assert_eq!(cached(&text), (1, hits));
        }
    }

    #[tokio::test]
    async fn a_small_body_is_compressed_each_time_and_not_kept() {
        let text = TextCompressLayer::new();
        let css = "a { color: red; }\n".repeat(30);
        let app = text_app(&text, "text/css", css.clone());
        for coding in ["br", "br", "gzip"] {
            let (parts, body) = fetch(&app, coding).await;
            assert_eq!(header_str(&parts, header::CONTENT_ENCODING), coding);
            assert_eq!(
                header_str(&parts, header::CONTENT_LENGTH),
                body.len().to_string()
            );
            assert_eq!(decode(coding, &body), css.as_bytes());
        }
        assert_eq!(cached(&text), (0, 0));
    }

    #[tokio::test]
    async fn q_zero_and_identity_are_honored() {
        let text = TextCompressLayer::new();
        let page = big_page();
        let app = text_app(&text, "application/json", page.clone());
        let (parts, body) = fetch(&app, "br;q=0, gzip").await;
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "gzip");
        assert_eq!(decode("gzip", &body), page.as_bytes());

        let text = TextCompressLayer::new();
        let app = text_app(&text, "application/json", page.clone());
        let (parts, body) = fetch(&app, "identity").await;
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "");
        assert_eq!(body, page.as_bytes());
        assert_eq!(cached(&text), (0, 0));
    }

    #[tokio::test]
    async fn negotiation_agrees_with_tower_http() {
        let app = Router::new()
            .route(
                "/",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], "x".repeat(4096)) }),
            )
            .layer(streaming_compression());
        for accept in [
            "br, gzip",
            "gzip, br",
            "gzip, deflate, br, zstd",
            "gzip, deflate",
            "br;q=0, gzip",
            "gzip;q=0.5, br;q=0.4",
            "gzip;q=0.5, br;q=0.5",
            "br;q=0.001",
            "identity",
            "identity;q=1, br;q=0.5",
            "identity;q=0",
            "identity;q=0, gzip;q=0",
            "*",
            "*;q=0",
            "*;q=0, gzip",
            "*;q=0.5, br;q=0",
            "gzip;q=1.5, br;q=0.9",
            "GZIP, BR;Q=0.2",
            "x-gzip",
            "deflate",
            "br;q=.5, gzip;q=0.25",
            "",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/")
                        .header(header::ACCEPT_ENCODING, accept)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let theirs = if response.status() == StatusCode::NOT_ACCEPTABLE {
                None
            } else {
                Some(match response.headers().get(header::CONTENT_ENCODING) {
                    None => Coding::Identity,
                    Some(v) if v == "br" => Coding::Br,
                    Some(v) if v == "gzip" => Coding::Gzip,
                    Some(v) => panic!("{v:?}"),
                })
            };
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(accept));
            assert_eq!(negotiate(&headers), theirs, "{accept:?}");
        }
        assert_eq!(negotiate(&HeaderMap::new()), Some(Coding::Identity));
    }

    #[tokio::test]
    async fn streams_and_archives_are_left_to_tower_http() {
        let text = TextCompressLayer::new();
        let page = big_page();
        let stream_page = page.clone();
        let app = Router::new()
            .route(
                "/stream",
                get(move || async move {
                    let chunks = vec![Ok::<_, std::convert::Infallible>(stream_page)];
                    (
                        [(header::CONTENT_TYPE, "text/html")],
                        Body::from_stream(futures_util::stream::iter(chunks)),
                    )
                }),
            )
            .route(
                "/archive",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/gzip")],
                        vec![7u8; 8192],
                    )
                }),
            )
            .layer(Stack::new(text.clone(), streaming_compression()));
        let get = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::ACCEPT_ENCODING, "br, gzip")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let (parts, body) = response.into_parts();
                (parts, axum::body::to_bytes(body, usize::MAX).await.unwrap())
            }
        };
        // tower-http streams it: brotli, with no length.
        let (parts, body) = get("/stream").await;
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "br");
        assert_eq!(header_str(&parts, header::CONTENT_LENGTH), "");
        assert_eq!(decode("br", &body), page.as_bytes());
        let (parts, body) = get("/archive").await;
        assert_eq!(header_str(&parts, header::CONTENT_ENCODING), "");
        assert_eq!(body, vec![7u8; 8192]);
        assert_eq!(cached(&text), (0, 0));
    }

    #[tokio::test]
    async fn not_modified_ranges_and_head_pass_through() {
        let text = TextCompressLayer::new();
        let page = "x".repeat(8192);
        let (p1, p2) = (page.clone(), page.clone());
        // The inner layer alone, so nothing else could hide what it did.
        let app = Router::new()
            .route(
                "/304",
                get(move || async move {
                    (
                        StatusCode::NOT_MODIFIED,
                        [(header::CONTENT_TYPE, "text/html")],
                        p1,
                    )
                }),
            )
            .route(
                "/206",
                get(move || async move {
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (header::CONTENT_TYPE, "text/css"),
                            (header::CONTENT_RANGE, "bytes 0-8191/20000"),
                        ],
                        p2,
                    )
                }),
            )
            .route(
                "/page",
                get(move || async move { ([(header::CONTENT_TYPE, "text/html")], page) }),
            )
            .layer(text.clone());
        for (method, uri, status) in [
            (Method::GET, "/304", StatusCode::NOT_MODIFIED),
            (Method::GET, "/206", StatusCode::PARTIAL_CONTENT),
            (Method::HEAD, "/page", StatusCode::OK),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::ACCEPT_ENCODING, "br, gzip")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{uri}");
            assert!(
                !response.headers().contains_key(header::CONTENT_ENCODING),
                "{uri}"
            );
            assert!(!response.headers().contains_key(header::VARY), "{uri}");
        }
        assert_eq!(cached(&text), (0, 0));
    }

    #[test]
    fn the_cache_keeps_to_its_bounds_and_drops_the_least_recently_used() {
        let cache = TextCache::new();
        let key = |i: u64| Key {
            hash: i,
            len: 4096,
            coding: Coding::Br,
        };
        let check = |cache: &TextCache| {
            let entries = cache.entries.lock().unwrap();
            assert!(entries.map.len() <= TextCache::MAX_ENTRIES);
            assert!(entries.bytes <= TextCache::MAX_BYTES);
            assert_eq!(
                entries.bytes,
                entries.map.values().map(|(b, _)| b.len()).sum::<usize>()
            );
        };
        // Too large for one entry, or from too small a body: not kept.
        cache.put(key(0), Bytes::from(vec![0; TextCache::MAX_ENTRY + 1]));
        assert!(cache.get(&key(0)).is_none());
        let small = Key {
            len: TextCache::MIN_KEPT - 1,
            ..key(0)
        };
        cache.put(small, Bytes::from_static(b"small"));
        assert!(cache.get(&small).is_none());
        // Many small entries: the count bound.
        for i in 1..=100 {
            cache.put(key(i), Bytes::from_static(b"small"));
            check(&cache);
        }
        assert_eq!(
            cache.entries.lock().unwrap().map.len(),
            TextCache::MAX_ENTRIES
        );
        // Large entries: the byte bound, with a recently read one kept.
        cache.put(key(1000), Bytes::from(vec![1; 900 << 10]));
        for i in 1001..1100 {
            assert!(cache.get(&key(1000)).is_some(), "{i}");
            cache.put(key(i), Bytes::from(vec![2; 900 << 10]));
            check(&cache);
        }
        assert!(cache.get(&key(1000)).is_some());
        assert!(cache.get(&key(1001)).is_none());
        assert!(cache.get(&key(1099)).is_some());
        // The same key again replaces its entry and its bytes.
        cache.put(key(1099), Bytes::from_static(b"again"));
        check(&cache);
        assert_eq!(cache.get(&key(1099)).unwrap(), Bytes::from_static(b"again"));
    }
}
