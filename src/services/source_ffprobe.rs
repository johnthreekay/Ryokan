//! Layer 5: ffprobe stream analysis, the strongest post-download signal.
//!
//! Runs `ffprobe` for the stream fields the scanner reads (`SHOW_ENTRIES`)
//! and looks for fingerprints of one source type: FLAC audio and PGS
//! subtitles mean BluRay, AAC as the only audio means Web, native DVD
//! dimensions mean DVD.
//!
//! | Signal                                                  | Confidence |
//! |---------------------------------------------------------|------------|
//! | FLAC / TrueHD / DTS-HD MA / PCM audio                   | 0.90       |
//! | PGS (S_HDMV/PGS) subtitle track                         | 0.90       |
//! | Native DVD dimensions (720×480 / 704×480 / 720×576)     | 0.90       |
//! | Commentary audio track (detected via stream title)      | 0.90       |
//! | HEVC + FLAC + 10-bit fingerprint                        | 0.90       |
//! | AAC as the sole audio codec                             | 0.85       |
//! | H.264 + AAC + 8-bit fingerprint                         | 0.85       |
//! | E-AC-3 / DD+ audio                                      | 0.80       |
//!
//! Deliberately no evidence from Opus, AV1, HEVC alone, AC-3 alone or the
//! track count: they appear in both BluRay and Web releases.
//!
//! Probes are cached by `(path, mtime, size)`. Any failure yields no
//! evidence. Evidence is folded into a verdict by
//! [`crate::services::source::aggregate`].

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::SystemTime;

use serde_json::Value;
use sqlx::SqlitePool;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::models::media_probe_cache;
use crate::services::source::{Origin, Resolution, Source, SourceEvidence};

const ORIGIN: Origin = Origin::Ffprobe;

/// Public output of Layer 5.
#[derive(Debug, Clone, Default)]
pub struct FfprobeClassification {
    pub evidence: Vec<SourceEvidence>,
    /// Observed resolution of the video stream. Wins over the file name's.
    pub resolution: Option<Resolution>,
}

/// Probe `path` (or read the cache) and emit Layer 5 evidence. Any failure
/// is logged as a warn and yields an empty classification.
pub async fn classify_ffprobe(db: &SqlitePool, path: &Path) -> FfprobeClassification {
    classify_ffprobe_with(db, path, None).await
}

/// [`classify_ffprobe`] with a probe of the same bytes already in hand
/// ([`probe_uncached`] run on a download's source before it landed at
/// `path`): the probe is cached under `path` and scanned, and ffprobe
/// runs only when there is none.
pub async fn classify_ffprobe_with(
    db: &SqlitePool,
    path: &Path,
    probed: Option<ProbeJson>,
) -> FfprobeClassification {
    // A `.strm` stub is a text file holding a URL. Following it is the
    // media server's business, never Ryokan's.
    if is_stub(path) {
        return FfprobeClassification::default();
    }
    let Some(path_str) = path.to_str() else {
        tracing::warn!(
            target: "ryokan::source::ffprobe",
            ?path,
            "ffprobe: path contains non-UTF8 bytes; skipping probe"
        );
        return FfprobeClassification::default();
    };

    // mtime and size key the cache, so a new file at the same path misses.
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(
                target: "ryokan::source::ffprobe",
                path = path_str,
                %err,
                "ffprobe: stat failed; skipping probe"
            );
            return FfprobeClassification::default();
        }
    };
    let size = meta.len() as i64;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let (cache_hit, probe_json) = if let Some(ProbeJson(j)) = probed {
        media_probe_cache::upsert(db, path_str, mtime, size, &j).await;
        (false, j)
    } else if let Some(j) = media_probe_cache::get(db, path_str, mtime, size).await {
        (true, j)
    } else {
        match run_ffprobe(path).await {
            Run::Json(j) => {
                media_probe_cache::upsert(db, path_str, mtime, size, &j).await;
                (false, j)
            }
            Run::NotMedia | Run::Failed => return FfprobeClassification::default(),
        }
    };
    tracing::debug!(
        target: "ryokan::source::ffprobe",
        path = path_str,
        cache_hit,
        size,
        mtime,
        "ffprobe probe ready"
    );

    scan_ffprobe_json_logged(path_str, &probe_json)
}

fn is_stub(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(crate::services::media::is_stream_stub)
}

/// Raw ffprobe output for one file, from [`probe_uncached`].
#[derive(Clone)]
pub struct ProbeJson(String);

impl ProbeJson {
    /// How long the file plays, as its container says. `None` where it
    /// doesn't say.
    pub fn seconds(&self) -> Option<f64> {
        let root: Value = serde_json::from_str(&self.0).ok()?;
        let seconds: f64 = root
            .get("format")?
            .get("duration")?
            .as_str()?
            .parse()
            .ok()?;
        (seconds.is_finite() && seconds > 0.0).then_some(seconds)
    }

    #[cfg(test)]
    pub(crate) fn for_tests(json: &str) -> Self {
        Self(json.to_string())
    }
}

/// What ffprobe says of a file.
#[derive(Clone)]
pub enum Probe {
    /// A video.
    Video(ProbeJson),
    /// ffprobe read the file and there is no video in it: junk, or a
    /// download that was never whole.
    NoVideo,
    /// No answer: ffprobe is not installed, ran out of time or could not
    /// open the file. It says nothing about the file.
    Unknown,
}

impl Probe {
    /// The probe to classify the file by.
    pub fn json(self) -> Option<ProbeJson> {
        match self {
            Probe::Video(json) => Some(json),
            Probe::NoVideo | Probe::Unknown => None,
        }
    }
}

/// Run ffprobe on `path` with no cache read or write: for a download's
/// source, whose path is gone or useless once the file has landed.
/// `Unknown` for a `.strm` stub.
pub async fn probe_uncached(path: &Path) -> Probe {
    if is_stub(path) {
        return Probe::Unknown;
    }
    match run_ffprobe(path).await {
        Run::Json(json) if holds_video(&json) => Probe::Video(ProbeJson(json)),
        Run::Json(json) if lists_streams(&json) => Probe::NoVideo,
        Run::NotMedia => Probe::NoVideo,
        // Not ffprobe's output at all, so not its answer either.
        Run::Json(_) | Run::Failed => Probe::Unknown,
    }
}

/// How many ffprobe runs may be alive at once, process-wide: the
/// machine's parallelism, at most 4. Callers that probe many files size
/// their own concurrency with it.
pub fn parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(4)
}

/// Shared by Library Import, post-processing and the classify sweep, so
/// running them together never starts more than [`parallelism`] probes.
/// Fixed size, never closed.
static FFPROBE_PERMITS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(parallelism()));

/// Every permit: no probe starts until it is dropped.
#[cfg(test)]
pub(crate) async fn hold_every_probe() -> tokio::sync::SemaphorePermit<'static> {
    FFPROBE_PERMITS
        .acquire_many(parallelism() as u32)
        .await
        .expect("never closed")
}

/// The stream fields [`scan_ffprobe_json_with_facts`] reads and the length
/// [`ProbeJson::seconds`] does, and no others. The keys match full
/// `-show_streams` output, so older cached rows still scan the same.
const SHOW_ENTRIES: &str = "stream=codec_type,codec_name,width,height,pix_fmt,bits_per_raw_sample:stream_disposition=attached_pic:stream_tags=title:format=duration";

/// Analyze window, in microseconds, for containers whose header carries
/// each stream's codec setup. ffprobe's default is 5 s of packets.
const SHORT_ANALYZE_US: &str = "100000";

/// Matroska / WebM and MP4 keep the codec setup (dimensions, pixel
/// format) in the header, so a 0.1 s analyze window gives the same facts
/// as the default; measured identical on real web and BD episodes, at
/// about 40% of the time. MPEG-TS, M2TS, AVI and the rest find it in the
/// packets and keep the default window.
fn header_describes_streams(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["mkv", "mp4", "m4v", "webm"]
            .iter()
            .any(|x| e.eq_ignore_ascii_case(x))
    })
}

/// A real (not cover-art) video stream the short window could not fill
/// in: no width, or no pixel format. A transport stream cut mid-GOP
/// reads like this until a keyframe arrives; such a probe is run again
/// with the default window.
fn has_incomplete_video(json: &str) -> bool {
    videos_in(json).iter().any(|s| {
        let width = s.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let pix_fmt = s.get("pix_fmt").and_then(|v| v.as_str()).unwrap_or("");
        width == 0 || pix_fmt.is_empty() || pix_fmt == "unknown"
    })
}

fn holds_video(json: &str) -> bool {
    !videos_in(json).is_empty()
}

/// ffprobe writes the list for a file with no stream in it too.
fn lists_streams(json: &str) -> bool {
    serde_json::from_str::<Value>(json).is_ok_and(|root| root["streams"].is_array())
}

/// The video streams of a probe, cover art left out.
fn videos_in(json: &str) -> Vec<Value> {
    let mut root = serde_json::from_str::<Value>(json).unwrap_or_default();
    let streams = match root.get_mut("streams").map(Value::take) {
        Some(Value::Array(streams)) => streams,
        _ => Vec::new(),
    };
    let is_video = |s: &Value| {
        let attached_pic = s
            .get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            != 0;
        s.get("codec_type").and_then(|v| v.as_str()) == Some("video") && !attached_pic
    };
    streams.into_iter().filter(is_video).collect()
}

/// Largest ffprobe stdout kept; a probe over it is dropped. A real episode
/// prints well under 100 KB, a crafted file can print tens of MB.
const FFPROBE_STDOUT_CAP: usize = 4 << 20;
/// stderr only feeds the non-zero-exit warn line.
const FFPROBE_STDERR_CAP: usize = 64 << 10;

/// How one ffprobe run ended.
#[derive(Debug, PartialEq, Eq)]
enum Run {
    Json(String),
    /// It opened the file and found no container it knows.
    NotMedia,
    /// Everything else, logged where it happened.
    Failed,
}

/// ffprobe's last words on a file it could read and not make sense of
/// (`AVERROR_INVALIDDATA`). A file it may not or can't read ends in the
/// system's own error.
const NOT_MEDIA: &str = "Invalid data found when processing input";

/// Probe `path` with the `ffprobe` on PATH, holding one of the
/// [`FFPROBE_PERMITS`] for the whole run.
async fn run_ffprobe(path: &Path) -> Run {
    #[cfg(test)]
    if let Ok(program) = TEST_PROGRAM.try_with(Clone::clone) {
        return run_ffprobe_program(&program, path).await;
    }
    // The tests' videos are text files, and whether an ffprobe is installed
    // must not decide them. Starting one for each is also slow. A test of
    // its answer runs its own (`with_test_program`).
    if cfg!(any(test, feature = "test-support")) {
        let _permit = FFPROBE_PERMITS.acquire().await;
        return Run::Failed;
    }
    run_ffprobe_program(OsStr::new("ffprobe"), path).await
}

#[cfg(test)]
tokio::task_local! {
    /// The ffprobe [`run_ffprobe`] runs inside [`with_test_program`].
    static TEST_PROGRAM: std::ffi::OsString;
}

/// Run `fut` with `program` standing in for ffprobe wherever it probes
/// without spawning a task (an import pass, not the classify sweep), so
/// a test can count the runs without touching PATH.
#[cfg(test)]
pub(crate) async fn with_test_program<F: std::future::Future>(program: &Path, fut: F) -> F::Output {
    TEST_PROGRAM
        .scope(program.as_os_str().to_owned(), fut)
        .await
}

/// A stand-in for ffprobe to which every file is a video that plays `seconds`.
#[cfg(test)]
pub(crate) fn program_saying(dir: &Path, seconds: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-ffprobe");
    let stream = r#"{"codec_type": "video", "width": 1920, "height": 1080, "pix_fmt": "yuv420p"}"#;
    let json = format!(r#"{{"streams": [{stream}], "format": {{"duration": "{seconds}"}}}}"#);
    std::fs::write(&script, format!("#!/bin/sh\necho '{json}'\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// [`run_ffprobe`] with the program named: the seam tests use to run a
/// fake ffprobe without touching PATH.
async fn run_ffprobe_program(program: &OsStr, path: &Path) -> Run {
    // Never closed, so the acquire cannot fail.
    let Ok(_permit) = FFPROBE_PERMITS.acquire().await else {
        return Run::Failed;
    };
    if header_describes_streams(path) {
        match run_ffprobe_once(program, path, Some(SHORT_ANALYZE_US)).await {
            Run::Json(json) if holds_video(&json) && !has_incomplete_video(&json) => {
                return Run::Json(json);
            }
            Run::Failed => return Run::Failed,
            // Nor is a file without a video taken at the short window's
            // word: the extension can be another container's.
            Run::Json(_) | Run::NotMedia => {}
        }
        tracing::debug!(
            target: "ryokan::source::ffprobe",
            path = %path.display(),
            "ffprobe: no whole video stream in the short analyze window; probing again"
        );
    }
    run_ffprobe_once(program, path, None).await
}

/// Whether there is an ffprobe to run.
pub async fn is_installed() -> bool {
    #[cfg(test)]
    if let Ok(program) = TEST_PROGRAM.try_with(Clone::clone) {
        return is_there(&program).await;
    }
    // Nor does the machine's decide the tests here (`run_ffprobe`).
    if cfg!(any(test, feature = "test-support")) {
        return true;
    }
    is_there(OsStr::new("ffprobe")).await
}

async fn is_there(program: &OsStr) -> bool {
    let run = Command::new(program)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    !run.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Spawn `ffprobe` once and capture its JSON output. Every other end is
/// logged with its own warn.
async fn run_ffprobe_once(program: &OsStr, path: &Path, analyze_us: Option<&str>) -> Run {
    // kill_on_drop: a timeout must not leave ffprobe spinning on a corrupt
    // container.
    let mut command = Command::new(program);
    command.arg("-v").arg("error");
    if let Some(us) = analyze_us {
        command.arg("-analyzeduration").arg(us);
    }
    let spawned = command
        .arg("-show_entries")
        .arg(SHOW_ENTRIES)
        .arg("-of")
        .arg("json")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(
                target: "ryokan::source::ffprobe",
                path = %path.display(),
                %err,
                "ffprobe spawn failed — is the `ffprobe` binary installed and on PATH?"
            );
            return Run::Failed;
        }
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let probe = async {
        let (out, err) = tokio::join!(
            read_capped(stdout, FFPROBE_STDOUT_CAP),
            read_capped(stderr, FFPROBE_STDERR_CAP),
        );
        (out, err, child.wait().await)
    };

    // A corrupt container or an .m2ts with a broken index can make ffprobe
    // spin forever, and post-processing holds POST_PROC_LOCK meanwhile.
    // Healthy files take milliseconds.
    const FFPROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
    let (stdout, stderr, status) = match tokio::time::timeout(FFPROBE_TIMEOUT, probe).await {
        Ok((Ok(out), Ok(err), Ok(status))) => (out, err, status),
        Ok((out, err, status)) => {
            let err = [out.err(), err.err(), status.err()]
                .into_iter()
                .flatten()
                .next()
                .map(|e| e.to_string())
                .unwrap_or_default();
            tracing::warn!(
                target: "ryokan::source::ffprobe",
                path = %path.display(),
                %err,
                "ffprobe output read failed"
            );
            return Run::Failed;
        }
        Err(_) => {
            tracing::warn!(
                target: "ryokan::source::ffprobe",
                path = %path.display(),
                timeout_secs = FFPROBE_TIMEOUT.as_secs(),
                "ffprobe timed out — file likely has a corrupt container or partial download"
            );
            return Run::Failed;
        }
    };
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr.kept);
        tracing::warn!(
            target: "ryokan::source::ffprobe",
            path = %path.display(),
            code = ?status.code(),
            stderr = stderr.trim(),
            "ffprobe exited non-zero"
        );
        return if stderr.trim_end().ends_with(NOT_MEDIA) {
            Run::NotMedia
        } else {
            Run::Failed
        };
    }
    if stdout.truncated {
        tracing::warn!(
            target: "ryokan::source::ffprobe",
            path = %path.display(),
            cap_mb = FFPROBE_STDOUT_CAP >> 20,
            "ffprobe output exceeded the size cap; skipping probe"
        );
        return Run::Failed;
    }
    match String::from_utf8(stdout.kept) {
        Ok(s) => Run::Json(s),
        Err(err) => {
            tracing::warn!(
                target: "ryokan::source::ffprobe",
                path = %path.display(),
                %err,
                "ffprobe stdout was not valid UTF-8"
            );
            Run::Failed
        }
    }
}

/// What [`read_capped`] kept of a pipe.
struct CappedRead {
    kept: Vec<u8>,
    /// More than `cap` bytes arrived; `kept` holds the first `cap`.
    truncated: bool,
}

/// Read `pipe` to EOF keeping at most `cap` bytes. It drains past the
/// cap rather than stopping there: a full pipe would block ffprobe
/// until the timeout. A missing pipe reads as empty.
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    cap: usize,
) -> std::io::Result<CappedRead> {
    use tokio::io::AsyncReadExt;

    let mut out = CappedRead {
        kept: Vec::new(),
        truncated: false,
    };
    let Some(mut pipe) = pipe else {
        return Ok(out);
    };
    let mut chunk = vec![0_u8; 64 << 10];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            return Ok(out);
        }
        let room = cap.saturating_sub(out.kept.len());
        out.truncated |= n > room;
        out.kept.extend_from_slice(&chunk[..n.min(room)]);
    }
}

/// The scanner plus logging by path.
fn scan_ffprobe_json_logged(path: &str, json: &str) -> FfprobeClassification {
    if serde_json::from_str::<Value>(json).is_err() {
        tracing::warn!(
            target: "ryokan::source::ffprobe",
            path,
            "ffprobe JSON parse failed; skipping probe"
        );
        return FfprobeClassification::default();
    }
    let (facts, out) = scan_ffprobe_json_with_facts(json);
    log_ffprobe_summary(path, &facts, &out);
    if out.evidence.is_empty() && out.resolution.is_none() {
        tracing::debug!(
            target: "ryokan::source::ffprobe",
            path,
            "ffprobe: no video stream present, no evidence emitted"
        );
    }
    out
}

/// One debug line per probe with the facts read and the evidence produced,
/// so a probe that produced no evidence still shows what it saw.
fn log_ffprobe_summary(path: &str, facts: &ProbeFacts, out: &FfprobeClassification) {
    if !facts.has_video {
        return;
    }
    let resolution_label = out
        .resolution
        .map(|r| r.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let audio_codecs = if facts.audio_codecs.is_empty() {
        "(none)".to_string()
    } else {
        facts.audio_codecs.join(",")
    };
    let evidence_summary = if out.evidence.is_empty() {
        "(none)".to_string()
    } else {
        out.evidence
            .iter()
            .map(|e| format!("{}:{:.2} \"{}\"", e.source.as_str(), e.confidence, e.detail))
            .collect::<Vec<_>>()
            .join(", ")
    };
    tracing::debug!(
        target: "ryokan::source::ffprobe",
        path,
        width = facts.width,
        height = facts.height,
        resolution = %resolution_label,
        video_codec = %facts.video_codec,
        bit_depth = facts.bit_depth,
        audio_codecs = %audio_codecs,
        has_pgs_subs = facts.has_pgs_subs,
        has_commentary = facts.has_commentary,
        evidence = %evidence_summary,
        "ffprobe scan"
    );
}

/// Pure scanner over an ffprobe JSON document.
#[cfg_attr(not(test), allow(dead_code))]
pub fn scan_ffprobe_json(json: &str) -> FfprobeClassification {
    scan_ffprobe_json_with_facts(json).1
}

/// [`scan_ffprobe_json`] that also returns the [`ProbeFacts`] it read.
fn scan_ffprobe_json_with_facts(json: &str) -> (ProbeFacts, FfprobeClassification) {
    let Ok(root) = serde_json::from_str::<Value>(json) else {
        return (ProbeFacts::default(), FfprobeClassification::default());
    };
    let Some(streams) = root.get("streams").and_then(|s| s.as_array()) else {
        return (ProbeFacts::default(), FfprobeClassification::default());
    };

    // First pass: collect the facts we need for the rule evaluation.
    let mut facts = ProbeFacts::default();
    for s in streams {
        let codec_type = s
            .get("codec_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let codec_name = s
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        match codec_type.as_str() {
            "video" => {
                // Skip attached pictures (cover art): ffprobe reports them as
                // video, and their dimensions would overwrite the real
                // track's.
                let attached_pic = s
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    != 0;
                if attached_pic {
                    continue;
                }
                facts.has_video = true;
                facts.video_codec = codec_name.clone();
                facts.width = s.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                facts.height = s.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                // Bit depth from pix_fmt (yuv420p10le is 10-bit), overridden
                // by bits_per_raw_sample when present.
                let pix_fmt = s
                    .get("pix_fmt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if pix_fmt.contains("10") {
                    facts.bit_depth = 10;
                } else if pix_fmt.contains("12") {
                    facts.bit_depth = 12;
                } else if !pix_fmt.is_empty() {
                    facts.bit_depth = 8;
                }
                if let Some(bps) = s.get("bits_per_raw_sample").and_then(|v| v.as_str())
                    && let Ok(n) = bps.parse::<u8>()
                    && n > 0
                {
                    facts.bit_depth = n;
                }
            }
            "audio" => {
                facts.audio_codecs.push(codec_name.clone());
                let title = s
                    .get("tags")
                    .and_then(|t| t.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !title.is_empty()
                    && (title.contains("commentary")
                        || title.contains("audio commentary")
                        || title.contains("director"))
                {
                    facts.has_commentary = true;
                }
            }
            // PGS (Blu-ray) subtitles: `hdmv_pgs_subtitle`.
            "subtitle" if codec_name.contains("pgs") || codec_name.contains("hdmv_pgs") => {
                facts.has_pgs_subs = true;
            }
            _ => {}
        }
    }

    let mut out = FfprobeClassification::default();
    if !facts.has_video {
        return (facts, out);
    }

    // Set even when no source evidence fires.
    if facts.width > 0 && facts.height > 0 {
        let res = Resolution::from_dimensions(facts.width, facts.height);
        if res != Resolution::Unknown {
            out.resolution = Some(res);
        }
    }

    // Rule: DVD-native dimensions (NTSC 720x480 / 704x480, PAL 720x576),
    // whatever the codec.
    if matches!(
        (facts.width, facts.height),
        (720, 480) | (704, 480) | (720, 576)
    ) {
        out.evidence.push(SourceEvidence::new(
            Source::Dvd,
            0.90,
            ORIGIN,
            format!("native DVD dimensions {}x{}", facts.width, facts.height),
        ));
    }

    // Rule: PGS subtitles, the retail Blu-ray bitmap format. Web never has it.
    if facts.has_pgs_subs {
        out.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.90,
            ORIGIN,
            "PGS subtitle track present",
        ));
    }

    // Rule: a commentary track. Only retail BD ships them.
    if facts.has_commentary {
        out.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.90,
            ORIGIN,
            "commentary audio track",
        ));
    }

    // Rule: lossless audio (FLAC, TrueHD, DTS-HD, PCM), which streaming
    // services don't ship.
    let has_flac = facts.audio_codecs.iter().any(|c| c == "flac");
    let has_truehd = facts.audio_codecs.iter().any(|c| c == "truehd");
    // Exact codec ids, not a loose "dts" + "hd" substring match.
    let has_dts_hd = facts
        .audio_codecs
        .iter()
        .any(|c| c == "dts_hd_ma" || c == "dts_hd_hra");
    let has_pcm = facts.audio_codecs.iter().any(|c| c.starts_with("pcm_"));
    if has_flac || has_truehd || has_dts_hd || has_pcm {
        let codec = if has_flac {
            "FLAC"
        } else if has_truehd {
            "TrueHD"
        } else if has_dts_hd {
            "DTS-HD MA"
        } else {
            "PCM"
        };
        out.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.90,
            ORIGIN,
            format!("{} audio codec", codec),
        ));
    }

    // Rule: E-AC-3 / DD+, the streaming services' standard. Leans Web.
    let has_ddp = facts
        .audio_codecs
        .iter()
        .any(|c| c == "eac3" || c == "ec-3" || c == "e-ac-3");
    if has_ddp {
        out.evidence.push(SourceEvidence::new(
            Source::Web,
            0.80,
            ORIGIN,
            "E-AC-3 / DD+ audio codec",
        ));
    }

    // Rule: AAC with no lossless track, almost always a streaming rip.
    let has_aac = facts.audio_codecs.iter().any(|c| c == "aac");
    if has_aac && !has_flac && !has_truehd && !has_dts_hd && !has_pcm {
        out.evidence.push(SourceEvidence::new(
            Source::Web,
            0.85,
            ORIGIN,
            "AAC audio without lossless track",
        ));
    }

    // Combo: H.264 + AAC + 8-bit, the typical streaming profile.
    let is_h264 = facts.video_codec == "h264" || facts.video_codec == "avc1";
    if is_h264 && has_aac && facts.bit_depth == 8 && !has_flac && !has_truehd && !has_dts_hd {
        out.evidence.push(SourceEvidence::new(
            Source::Web,
            0.85,
            ORIGIN,
            "H.264 + AAC + 8-bit streaming fingerprint",
        ));
    }

    // Combo: HEVC + FLAC + 10-bit, the community BD re-encode profile.
    let is_hevc = facts.video_codec == "hevc" || facts.video_codec == "h265";
    if is_hevc && has_flac && facts.bit_depth == 10 {
        out.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.90,
            ORIGIN,
            "HEVC + FLAC + 10-bit BD encode fingerprint",
        ));
    }

    (facts, out)
}

#[derive(Default)]
struct ProbeFacts {
    has_video: bool,
    video_codec: String,
    width: u32,
    height: u32,
    bit_depth: u8,
    audio_codecs: Vec<String>,
    has_pgs_subs: bool,
    has_commentary: bool,
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal ffprobe-shaped JSON around `streams`.
    fn probe_json(streams: Vec<Value>) -> String {
        serde_json::to_string(&serde_json::json!({
            "streams": streams,
            "format": {},
        }))
        .unwrap()
    }

    fn video_stream(codec: &str, width: u32, height: u32, pix_fmt: &str) -> Value {
        serde_json::json!({
            "codec_type": "video",
            "codec_name": codec,
            "width": width,
            "height": height,
            "pix_fmt": pix_fmt,
        })
    }

    fn audio_stream(codec: &str) -> Value {
        serde_json::json!({
            "codec_type": "audio",
            "codec_name": codec,
        })
    }

    /// An embedded cover-art stream: `codec_type = "video"` with
    /// `disposition.attached_pic = 1`.
    fn attached_pic_stream(codec: &str, width: u32, height: u32) -> Value {
        serde_json::json!({
            "codec_type": "video",
            "codec_name": codec,
            "width": width,
            "height": height,
            "disposition": { "attached_pic": 1 },
        })
    }

    fn audio_stream_with_title(codec: &str, title: &str) -> Value {
        serde_json::json!({
            "codec_type": "audio",
            "codec_name": codec,
            "tags": { "title": title },
        })
    }

    fn subtitle_stream(codec: &str) -> Value {
        serde_json::json!({
            "codec_type": "subtitle",
            "codec_name": codec,
        })
    }

    #[test]
    fn malformed_json_is_empty() {
        let out = scan_ffprobe_json("not json");
        assert!(out.evidence.is_empty());
        assert!(out.resolution.is_none());
    }

    #[test]
    fn empty_streams_is_empty() {
        let out = scan_ffprobe_json(&probe_json(vec![]));
        assert!(out.evidence.is_empty());
        assert!(out.resolution.is_none());
    }

    #[test]
    fn video_only_sets_resolution() {
        let out = scan_ffprobe_json(&probe_json(vec![video_stream(
            "h264", 1920, 1080, "yuv420p",
        )]));
        assert_eq!(out.resolution, Some(Resolution::R1080p));
    }

    /// Cover art after the main video must not replace its dimensions (a
    /// short thumbnail fell below `Resolution::from_dimensions`' floor and
    /// left episodes with no resolution).
    #[test]
    fn attached_pic_after_main_video_does_not_overwrite_resolution() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("h264", 1920, 1080, "yuv420p"),
            attached_pic_stream("mjpeg", 500, 150),
            audio_stream("eac3"),
        ]));
        assert_eq!(out.resolution, Some(Resolution::R1080p));
    }

    /// The same with the cover art first.
    #[test]
    fn attached_pic_before_main_video_does_not_overwrite_resolution() {
        let out = scan_ffprobe_json(&probe_json(vec![
            attached_pic_stream("mjpeg", 500, 150),
            video_stream("h264", 1920, 1080, "yuv420p"),
            audio_stream("eac3"),
        ]));
        assert_eq!(out.resolution, Some(Resolution::R1080p));
    }

    #[test]
    fn dvd_dimensions_fire_dvd_rule() {
        let out = scan_ffprobe_json(&probe_json(vec![video_stream(
            "mpeg2video",
            720,
            480,
            "yuv420p",
        )]));
        assert!(out.evidence.iter().any(|e| e.source == Source::Dvd));
        assert_eq!(out.resolution, Some(Resolution::R480p));
    }

    #[test]
    fn pal_dvd_dimensions_also_fire() {
        let out = scan_ffprobe_json(&probe_json(vec![video_stream(
            "mpeg2video",
            720,
            576,
            "yuv420p",
        )]));
        assert!(out.evidence.iter().any(|e| e.source == Source::Dvd));
    }

    #[test]
    fn flac_audio_is_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p10le"),
            audio_stream("flac"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn hevc_flac_10bit_combo_fires_bd_encode_rule() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p10le"),
            audio_stream("flac"),
        ]));
        // The FLAC rule and the combo fingerprint.
        let bd_count = out
            .evidence
            .iter()
            .filter(|e| e.source == Source::BluRay)
            .count();
        assert!(bd_count >= 2);
    }

    #[test]
    fn truehd_audio_is_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            audio_stream("truehd"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn dts_hd_ma_is_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            audio_stream("dts"),
        ]));
        // Plain DTS doesn't fire: only the `dts_hd_*` codec ids do.
        assert!(
            !out.evidence
                .iter()
                .any(|e| { e.source == Source::BluRay && e.detail.contains("DTS") })
        );
        let out2 = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            audio_stream("dts_hd_ma"),
        ]));
        assert!(out2.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn pcm_audio_is_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("mpeg2video", 1920, 1080, "yuv420p"),
            audio_stream("pcm_s16le"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn aac_only_is_web() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("h264", 1920, 1080, "yuv420p"),
            audio_stream("aac"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::Web));
    }

    #[test]
    fn aac_with_flac_is_not_web() {
        // An AAC downmix beside a FLAC master: FLAC wins.
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p10le"),
            audio_stream("aac"),
            audio_stream("flac"),
        ]));
        assert!(!out.evidence.iter().any(|e| e.source == Source::Web));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn h264_aac_8bit_fires_streaming_fingerprint() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("h264", 1920, 1080, "yuv420p"),
            audio_stream("aac"),
        ]));
        // The AAC rule and the combo fingerprint.
        let web_count = out
            .evidence
            .iter()
            .filter(|e| e.source == Source::Web)
            .count();
        assert!(web_count >= 2);
    }

    #[test]
    fn eac3_is_web() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            audio_stream("eac3"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::Web));
    }

    #[test]
    fn pgs_subtitles_are_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            subtitle_stream("hdmv_pgs_subtitle"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn commentary_track_is_bluray() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("hevc", 1920, 1080, "yuv420p"),
            audio_stream_with_title("ac3", "Director Commentary"),
        ]));
        assert!(out.evidence.iter().any(|e| e.source == Source::BluRay));
    }

    #[test]
    fn opus_audio_produces_no_evidence() {
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("av1", 1920, 1080, "yuv420p"),
            audio_stream("opus"),
        ]));
        assert!(out.evidence.is_empty());
    }

    #[test]
    fn bare_ac3_produces_no_evidence() {
        // Both BD and Web ship AC-3 for compatibility tracks.
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("h264", 1920, 1080, "yuv420p"),
            audio_stream("ac3"),
        ]));
        assert!(out.evidence.is_empty());
    }

    #[test]
    fn hevc_alone_produces_no_evidence() {
        let out = scan_ffprobe_json(&probe_json(vec![video_stream(
            "hevc", 1920, 1080, "yuv420p",
        )]));
        assert!(out.evidence.is_empty());
    }

    #[test]
    fn resolution_set_even_when_no_source_evidence() {
        // No evidence, but the resolution is still known.
        let out = scan_ffprobe_json(&probe_json(vec![
            video_stream("av1", 1920, 1080, "yuv420p"),
            audio_stream("opus"),
        ]));
        assert_eq!(out.resolution, Some(Resolution::R1080p));
    }

    #[test]
    fn missing_video_stream_emits_nothing() {
        let out = scan_ffprobe_json(&probe_json(vec![audio_stream("flac")]));
        assert!(out.evidence.is_empty());
        assert!(out.resolution.is_none());
    }

    #[tokio::test]
    async fn a_strm_stub_is_never_probed() {
        // A cached probe is seeded for both files: the `.mkv` reads it back
        // and the `.strm` does not.
        let db = crate::test_support::in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let json = probe_json(vec![video_stream("hevc", 1920, 1080, "yuv420p10le")]);
        let mut results = Vec::new();
        for name in ["Show - S01E06.mkv", "Show - S01E06.strm"] {
            let path = tmp.path().join(name);
            std::fs::write(&path, b"https://example.com/6").unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mtime = meta
                .modified()
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            media_probe_cache::upsert(&db, path.to_str().unwrap(), mtime, meta.len() as i64, &json)
                .await;
            results.push(classify_ffprobe(&db, &path).await);
        }
        assert_eq!(results[0].resolution, Some(Resolution::R1080p));
        assert!(results[1].evidence.is_empty());
        assert!(results[1].resolution.is_none());
    }

    /// Full `-show_streams -show_format -show_chapters` output (what older
    /// cached rows hold), trimmed: a BD-style mkv with a cover-art poster
    /// after the real video and a commentary-titled FLAC track.
    const FULL_PROBE: &str = r#"{
        "streams": [
            {"index": 0, "codec_name": "hevc", "profile": "Main 10", "codec_type": "video",
             "width": 1920, "height": 1080, "coded_width": 1920, "coded_height": 1088,
             "pix_fmt": "yuv420p10le", "r_frame_rate": "24000/1001",
             "disposition": {"default": 1, "forced": 0, "attached_pic": 0, "still_image": 0},
             "tags": {"ENCODER": "Lavc63.24.100 libx265", "DURATION": "00:23:40.006000000"}},
            {"index": 1, "codec_name": "flac", "codec_type": "audio", "sample_rate": "48000",
             "channels": 2, "bits_per_raw_sample": "24",
             "disposition": {"default": 1, "attached_pic": 0},
             "tags": {"language": "jpn", "title": "Audio Commentary", "DURATION": "00:23:40.000000000"}},
            {"index": 2, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 900,
             "pix_fmt": "yuvj420p", "bits_per_raw_sample": "8",
             "disposition": {"default": 0, "attached_pic": 1},
             "tags": {"filename": "cover.jpg", "mimetype": "image/jpeg"}}
        ],
        "chapters": [
            {"id": 1, "time_base": "1/1000000000", "start": 0, "end": 90000000000,
             "tags": {"title": "Opening"}}
        ],
        "format": {"filename": "Show - 01.mkv", "nb_streams": 3, "format_name": "matroska,webm",
                   "duration": "1420.006000", "size": "1400000000", "probe_score": 100}
    }"#;

    /// The same file under `SHOW_ENTRIES`.
    const SLIM_PROBE: &str = r#"{
        "streams": [
            {"codec_name": "hevc", "codec_type": "video", "width": 1920, "height": 1080,
             "pix_fmt": "yuv420p10le", "disposition": {"attached_pic": 0}, "tags": {}},
            {"codec_name": "flac", "codec_type": "audio", "bits_per_raw_sample": "24",
             "disposition": {"attached_pic": 0}, "tags": {"title": "Audio Commentary"}},
            {"codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 900,
             "pix_fmt": "yuvj420p", "bits_per_raw_sample": "8",
             "disposition": {"attached_pic": 1}, "tags": {}}
        ]
    }"#;

    #[test]
    fn the_slim_probe_classifies_like_the_full_probe() {
        let full = scan_ffprobe_json(FULL_PROBE);
        let slim = scan_ffprobe_json(SLIM_PROBE);
        assert_eq!(format!("{full:?}"), format!("{slim:?}"));
        assert_eq!(slim.resolution, Some(Resolution::R1080p));
        let details: Vec<&str> = slim.evidence.iter().map(|e| e.detail.as_str()).collect();
        assert!(details.contains(&"commentary audio track"), "{details:?}");
        assert!(
            details.contains(&"HEVC + FLAC + 10-bit BD encode fingerprint"),
            "{details:?}"
        );
    }

    /// `-analyzeduration 100000` on a transport stream cut mid-GOP
    /// (`cut_midgop.ts`, measured with ffprobe 9.1): the H.264 stream is
    /// listed with no dimensions and no pixel format.
    const MIDGOP_CUT_SHORT_WINDOW: &str = r#"{
        "streams": [
            {"codec_name": "h264", "codec_type": "video", "width": 0, "height": 0,
             "disposition": {"attached_pic": 0}},
            {"codec_name": "aac", "codec_type": "audio", "disposition": {"attached_pic": 0}}
        ]
    }"#;

    #[test]
    fn an_incomplete_video_stream_is_probed_again() {
        let no_pix_fmt = serde_json::json!({
            "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
        });
        let empty_cover = serde_json::json!({
            "codec_type": "video", "codec_name": "mjpeg", "width": 0,
            "disposition": {"attached_pic": 1},
        });
        let with = |stream: Value| has_incomplete_video(&probe_json(vec![stream]));
        assert!(has_incomplete_video(MIDGOP_CUT_SHORT_WINDOW));
        assert!(with(video_stream("h264", 0, 0, "yuv420p")), "no width");
        assert!(with(video_stream("h264", 1920, 1080, "unknown")), "unknown");
        assert!(with(no_pix_fmt), "no pix_fmt");
        assert!(!with(video_stream("h264", 1920, 1080, "yuv420p")), "whole");
        assert!(!has_incomplete_video(SLIM_PROBE), "with a poster");
        assert!(!with(empty_cover), "cover art is not the video");
        assert!(!with(audio_stream("flac")), "no video at all");
        assert!(!has_incomplete_video("not json"));
    }

    #[test]
    fn only_header_described_containers_get_the_short_window() {
        for name in ["a.mkv", "a.MKV", "a.mp4", "a.m4v", "a.WebM"] {
            assert!(header_describes_streams(Path::new(name)), "{name}");
        }
        for name in ["a.ts", "a.m2ts", "a.avi", "a.wmv", "a", "mkv"] {
            assert!(!header_describes_streams(Path::new(name)), "{name}");
        }
    }

    /// A stand-in ffprobe: it records its arguments and how long it ran,
    /// then prints the probed file itself as its JSON, or the file's
    /// `.full` sibling when run without `-analyzeduration`.
    fn fake_ffprobe(dir: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-ffprobe");
        let log = dir.join("runs.log");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
for last; do :; done
echo "start $(date +%s%N) $*" >> '{log}'
sleep 0.3
case " $* " in
  *" -analyzeduration "*) cat "$last" ;;
  *) cat "$last.full" ;;
esac
echo "end $(date +%s%N)" >> '{log}'
"#,
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn fake_runs(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("runs.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn probes_beyond_the_permits_wait_their_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = fake_ffprobe(tmp.path());
        let whole = probe_json(vec![video_stream("h264", 1920, 1080, "yuv420p")]);
        let files: Vec<std::path::PathBuf> = (1..=8)
            .map(|n| {
                let path = tmp.path().join(format!("Show - {n:02}.mkv"));
                std::fs::write(&path, &whole).unwrap();
                path
            })
            .collect();
        let outs = futures_util::future::join_all(
            files
                .iter()
                .map(|f| run_ffprobe_program(fake.as_os_str(), f)),
        )
        .await;
        assert!(outs.iter().all(|o| *o == Run::Json(whole.clone())));

        // Replay the start / end stamps to find the most runs alive at once.
        let mut events: Vec<(u128, i32)> = fake_runs(tmp.path())
            .iter()
            .map(|line| {
                let mut parts = line.split(' ');
                let kind = parts.next().unwrap();
                let at: u128 = parts.next().unwrap().parse().unwrap();
                (at, if kind == "start" { 1 } else { -1 })
            })
            .collect();
        assert_eq!(events.len(), 16, "eight runs, one each");
        events.sort();
        let (mut alive, mut most) = (0, 0);
        for (_, step) in events {
            alive += step;
            most = most.max(alive);
        }
        let limit = parallelism() as i32;
        assert!(
            most <= limit,
            "{most} probes alive at once; the limit is {limit}"
        );
        if limit > 1 {
            assert!(most > 1, "the probes ran one at a time");
        }
    }

    #[tokio::test]
    async fn a_short_window_probe_missing_the_video_runs_again_in_full() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = fake_ffprobe(tmp.path());
        let whole = probe_json(vec![video_stream("h264", 1920, 1080, "yuv420p10le")]);
        let cut = tmp.path().join("cut.mkv");
        std::fs::write(&cut, MIDGOP_CUT_SHORT_WINDOW).unwrap();
        std::fs::write(tmp.path().join("cut.mkv.full"), &whole).unwrap();
        let fine = tmp.path().join("fine.mkv");
        std::fs::write(&fine, &whole).unwrap();
        let ts = tmp.path().join("stream.ts");
        std::fs::write(tmp.path().join("stream.ts.full"), &whole).unwrap();
        std::fs::write(&ts, b"").unwrap();

        for path in [&cut, &fine, &ts] {
            let out = run_ffprobe_program(fake.as_os_str(), path).await;
            assert_eq!(out, Run::Json(whole.clone()), "{}", path.display());
        }
        let starts: Vec<String> = fake_runs(tmp.path())
            .into_iter()
            .filter(|l| l.starts_with("start "))
            .collect();
        let short = |l: &String| l.contains(" -analyzeduration 100000 ");
        let named = |l: &String, name: &str| l.ends_with(name);
        assert_eq!(starts.len(), 4, "{starts:#?}");
        assert!(
            starts.iter().all(|l| l.contains(SHOW_ENTRIES)),
            "{starts:#?}"
        );
        // The cut: a short run, then a full one. The whole mkv: one short
        // run. The transport stream: one full run.
        assert!(short(&starts[0]) && named(&starts[0], "cut.mkv"));
        assert!(!short(&starts[1]) && named(&starts[1], "cut.mkv"));
        assert!(short(&starts[2]) && named(&starts[2], "fine.mkv"));
        assert!(!short(&starts[3]) && named(&starts[3], "stream.ts"));
    }

    /// A stand-in ffprobe that says `stdout` and `stderr` and exits so.
    fn answering(dir: &Path, stdout: &str, stderr: &str, code: i32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("answering-ffprobe");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho '{stdout}'\necho '{stderr}' >&2\nexit {code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// What ffprobe 7.1 prints for a file of random bytes, one it may not
    /// read, one that is gone, and one with only a sound track.
    #[tokio::test]
    async fn only_a_file_it_could_read_has_no_video() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("Show - 01.mkv");
        std::fs::write(&file, "x").unwrap();
        let audio = r#"{"streams": [{"codec_type": "audio"}], "format": {}}"#;
        for (stdout, stderr, code, no_video) in [
            (
                "{\n\n}",
                "Show - 01.mkv: Invalid data found when processing input",
                1,
                true,
            ),
            (audio, "", 0, true),
            (r#"{"streams": []}"#, "", 0, true),
            ("{\n\n}", "Show - 01.mkv: Permission denied", 1, false),
            ("{\n\n}", "Show - 01.mkv: Input/output error", 1, false),
            ("", "", 0, false),
        ] {
            let program = answering(tmp.path(), stdout, stderr, code);
            let probe = with_test_program(&program, probe_uncached(&file)).await;
            let answer = matches!(probe, Probe::NoVideo);
            assert_eq!(answer, no_video, "{stdout} {stderr}");
            assert!(probe.json().is_none());
        }
        let gone = with_test_program(&tmp.path().join("no-ffprobe"), probe_uncached(&file)).await;
        assert!(matches!(gone, Probe::Unknown), "not installed");
    }

    #[tokio::test]
    async fn read_capped_keeps_a_pipe_under_the_cap_whole() {
        let out = read_capped(Some(&b"{\"streams\":[]}"[..]), 64)
            .await
            .unwrap();
        assert_eq!(out.kept, b"{\"streams\":[]}");
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn read_capped_at_exactly_the_cap_is_not_truncated() {
        let out = read_capped(Some(&[7_u8; 10][..]), 10).await.unwrap();
        assert_eq!(out.kept.len(), 10);
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn read_capped_keeps_the_prefix_and_drains_the_rest() {
        // Larger than one 64 KiB read, so the cap lands mid-stream and
        // later reads still have to be drained.
        let body: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        let mut reader = &body[..];
        let out = read_capped(Some(&mut reader), 100_000).await.unwrap();
        assert_eq!(out.kept, &body[..100_000]);
        assert!(out.truncated);
        assert!(reader.is_empty(), "the pipe was drained to EOF");
    }

    #[tokio::test]
    async fn read_capped_reads_a_missing_pipe_as_empty() {
        let out = read_capped(None::<&[u8]>, 10).await.unwrap();
        assert!(out.kept.is_empty());
        assert!(!out.truncated);
    }
}
