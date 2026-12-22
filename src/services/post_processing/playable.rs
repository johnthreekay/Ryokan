//! Whether a download's video can be the episode it is named as, by its own
//! probe. Asked before the file is placed and before anything it would
//! replace is retired: a release's name says nothing about what its file
//! holds, and a broken file or a clip would pass for the best release there
//! is.
//!
//! Only what ffprobe found counts. With no answer from it (not installed,
//! out of time) the file is taken as before.

use crate::services::source_ffprobe::Probe;

/// More bits a second than a clip is given. A file that short and that big
/// is a whole episode whose header has a wrong length.
const MAX_CLIP_BITRATE: f64 = 25e6;

/// Why the file is not taken, or `None`. `runtime` is an episode's, in
/// minutes. A release a person picked from a list (`picked`) may be as
/// short as they like: a recap, a cut they want.
pub(super) fn refusal(
    probe: &Probe,
    size: i64,
    runtime: Option<i32>,
    picked: bool,
) -> Option<String> {
    let json = match probe {
        Probe::Unknown => return None,
        Probe::NoVideo => {
            return Some("There is no video in it that ffprobe can read. The file is broken or is not a video.".to_string());
        }
        Probe::Video(json) => json,
    };
    let runtime = runtime.filter(|minutes| *minutes > 0)?;
    let seconds = json.seconds()?;
    let wrong_length = size as f64 * 8.0 / seconds > MAX_CLIP_BITRATE;
    (!picked && !wrong_length && seconds < shortest_episode(runtime)).then(|| {
        format!(
            "It plays for {}, and an episode of this series runs {runtime} minutes.",
            length(seconds)
        )
    })
}

/// The seconds below which a video is a sample or a clip and not an
/// episode, by the series' runtime. Sonarr's numbers (`DetectSample`): far
/// below the runtime, which is an average and rounded.
fn shortest_episode(runtime_minutes: i32) -> f64 {
    match runtime_minutes {
        ..=3 => 15.0,
        4..=10 => 90.0,
        11..=30 => 300.0,
        _ => 600.0,
    }
}

fn length(seconds: f64) -> String {
    let seconds = seconds.round() as i64;
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source_ffprobe::ProbeJson;

    const MB: i64 = 1_000_000;

    fn lasting(seconds: &str) -> Probe {
        Probe::Video(ProbeJson::for_tests(&format!(
            r#"{{"streams": [{{"codec_type": "video"}}], "format": {{"duration": "{seconds}"}}}}"#
        )))
    }

    fn taken(seconds: &str, size: i64, runtime: Option<i32>) -> bool {
        refusal(&lasting(seconds), size, runtime, false).is_none()
    }

    #[test]
    fn a_clip_is_no_episode() {
        for (runtime, clip, episode) in [
            (2, "10.0", "15.0"),
            (5, "60.0", "91.5"),
            (24, "30.026", "300.0"),
            (24, "299.0", "1420.006000"),
            (110, "540.0", "6600.0"),
        ] {
            assert!(!taken(clip, MB, Some(runtime)), "{clip} s of {runtime} min");
            assert!(
                taken(episode, MB, Some(runtime)),
                "{episode} s of {runtime} min"
            );
        }
        assert!(refusal(&lasting("30.0"), MB, Some(24), true).is_none());
        assert_eq!(
            refusal(&lasting("90.2"), MB, Some(24), false).unwrap(),
            "It plays for 1 min 30 s, and an episode of this series runs 24 minutes."
        );
    }

    /// No length to compare, on either side, and one its size belies.
    #[test]
    fn a_length_that_says_nothing_refuses_nothing() {
        assert!(taken("30.0", MB, None));
        assert!(taken("30.0", MB, Some(0)));
        for seconds in ["", "N/A", "0.000000", "-5.0", "nan", "inf"] {
            assert!(taken(seconds, MB, Some(24)), "{seconds}");
        }
        assert!(taken("30.0", 1_400 * MB, Some(24)));
    }

    #[test]
    fn a_file_with_no_video_is_refused_whoever_picked_it() {
        for picked in [false, true] {
            assert!(refusal(&Probe::NoVideo, MB, None, picked).is_some());
            assert!(refusal(&Probe::Unknown, MB, Some(24), picked).is_none());
        }
    }
}
