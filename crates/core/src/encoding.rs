use std::path::Path;

use crate::validation::TimeRange;

/// Default Discord target size limit in MiB (20 MiB).
pub const DEFAULT_DISCORD_MAX_SIZE_MB: f64 = 20.0;

/// Default Discord target size limit in bytes (20 MiB = 20 * 1024 * 1024).
pub const DEFAULT_DISCORD_MAX_SIZE_BYTES: u64 = 20 * 1024 * 1024;

/// Safety factor reserving 3% of the target size for container overhead.
pub const CONTAINER_OVERHEAD_FACTOR: f64 = 0.97;

/// Minimum acceptable video bitrate in kbps before rejecting a target as unrealistic.
pub const MINIMUM_VIDEO_KBPS: u32 = 80;

/// Two-pass x264/AAC encoding parameters calculated to fit a target size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodePlan {
    pub target_bytes: u64,
    pub audio_kbps: u32,
    pub video_kbps: u32,
}

/// Computes the effective duration in seconds to use for bitrate calculations.
///
/// When a clip `time_range` (`start_time`..`end_time`) is present, uses `end - start`
/// instead of the full video duration.
#[must_use]
pub fn effective_duration_seconds(
    full_duration_seconds: f64,
    time_range: Option<TimeRange>,
) -> f64 {
    match time_range {
        Some(range) => range.duration_seconds(),
        None => full_duration_seconds,
    }
}

/// Calculates a two-pass encoding plan for the given duration (in seconds) and target size (in MiB).
///
/// Uses MiB (`1024 * 1024` bytes) with a 3% container overhead margin, selects audio bitrate
/// based on total available bitrate (`128`, `96`, or `48` kbps), and returns `None` if the
/// resulting video bitrate would not exceed [`MINIMUM_VIDEO_KBPS`].
#[must_use]
pub fn calculate_encode_plan(duration_seconds: f64, max_size_mb: f64) -> Option<EncodePlan> {
    if !duration_seconds.is_finite()
        || !max_size_mb.is_finite()
        || duration_seconds <= 0.0
        || max_size_mb <= 0.0
    {
        return None;
    }

    let target_bytes_f64 = max_size_mb * 1024.0 * 1024.0 * CONTAINER_OVERHEAD_FACTOR;
    if !target_bytes_f64.is_finite() || target_bytes_f64 > u64::MAX as f64 {
        return None;
    }

    let total_kbps = target_bytes_f64 * 8.0 / duration_seconds / 1000.0;
    let audio_kbps: u32 = if total_kbps >= 320.0 {
        128
    } else if total_kbps >= 200.0 {
        96
    } else {
        48
    };

    if total_kbps <= f64::from(audio_kbps + MINIMUM_VIDEO_KBPS) {
        return None;
    }

    let video_kbps = (total_kbps - f64::from(audio_kbps)).floor();
    if video_kbps > f64::from(u32::MAX) {
        return None;
    }

    Some(EncodePlan {
        target_bytes: target_bytes_f64.floor() as u64,
        audio_kbps,
        video_kbps: video_kbps as u32,
    })
}

/// Calculates an encoding plan using the clip duration when `time_range` is provided,
/// and [`DEFAULT_DISCORD_MAX_SIZE_MB`] (20 MiB) when `max_size_mb` is `None`.
#[must_use]
pub fn calculate_encode_plan_for_clip(
    full_duration_seconds: f64,
    time_range: Option<TimeRange>,
    max_size_mb: Option<f64>,
) -> Option<EncodePlan> {
    let duration = effective_duration_seconds(full_duration_seconds, time_range);
    let limit_mb = max_size_mb.unwrap_or(DEFAULT_DISCORD_MAX_SIZE_MB);
    calculate_encode_plan(duration, limit_mb)
}

/// Builds FFmpeg CLI arguments for one pass (`1` or `2`) of x264 two-pass encoding.
///
/// `low_resources` only appends `-threads 2`; OS process priority is the caller's responsibility.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_encode_arguments(
    source: &Path,
    destination: &Path,
    pass_log: &Path,
    video_kbps: u32,
    audio_kbps: u32,
    quality: &str,
    pass: u8,
    low_resources: bool,
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-i".to_string(),
        source.to_string_lossy().into_owned(),
        "-map".to_string(),
        "0:v:0".to_string(),
    ];

    if quality != "best" {
        args.push("-vf".to_string());
        args.push(format!("scale=-2:min(ih\\,{quality})"));
    }

    args.extend([
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        "medium".to_string(),
        "-b:v".to_string(),
        format!("{video_kbps}k"),
        "-pass".to_string(),
        pass.to_string(),
        "-passlogfile".to_string(),
        pass_log.to_string_lossy().into_owned(),
    ]);

    if low_resources {
        args.extend(["-threads".to_string(), "2".to_string()]);
    }

    args.extend([
        "-progress".to_string(),
        "pipe:1".to_string(),
        "-nostats".to_string(),
    ]);

    if pass == 1 {
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        args.extend([
            "-an".to_string(),
            "-f".to_string(),
            "null".to_string(),
            null_sink.to_string(),
        ]);
    } else {
        args.extend([
            "-map".to_string(),
            "0:a:0?".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            format!("{audio_kbps}k"),
            "-movflags".to_string(),
            "+faststart".to_string(),
            destination.to_string_lossy().into_owned(),
        ]);
    }

    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_default_is_20_mib() {
        assert_eq!(DEFAULT_DISCORD_MAX_SIZE_MB, 20.0);
        assert_eq!(DEFAULT_DISCORD_MAX_SIZE_BYTES, 20 * 1024 * 1024);

        let plan = calculate_encode_plan_for_clip(60.0, None, None).unwrap();
        let expected_target = (20.0 * 1024.0 * 1024.0 * 0.97_f64).floor() as u64;
        assert_eq!(plan.target_bytes, expected_target);
        assert!(plan.target_bytes < DEFAULT_DISCORD_MAX_SIZE_BYTES);
        assert_eq!(plan.audio_kbps, 128);
        assert!(plan.video_kbps > 2500);
    }

    #[test]
    fn clip_duration_overrides_full_duration() {
        let full_duration = 3600.0; // 1 hour video
        let clip = TimeRange {
            start_seconds: 100.0,
            end_seconds: 160.0, // 60s clip
        };
        let clip_plan = calculate_encode_plan_for_clip(full_duration, Some(clip), None).unwrap();
        let direct_plan = calculate_encode_plan(60.0, DEFAULT_DISCORD_MAX_SIZE_MB).unwrap();
        assert_eq!(clip_plan, direct_plan);

        let full_plan = calculate_encode_plan(full_duration, DEFAULT_DISCORD_MAX_SIZE_MB);
        assert!(full_plan.is_none());
    }

    #[test]
    fn calculates_bitrate_tiers_and_rejects_unrealistic_targets() {
        let high = calculate_encode_plan(60.0, 10.0).unwrap();
        assert!(high.target_bytes < 10 * 1024 * 1024);
        assert_eq!(high.audio_kbps, 128);
        assert!(high.video_kbps > 1000);

        // ~260 kbps total -> 96 kbps audio tier
        let mid = calculate_encode_plan(310.0, 10.0).unwrap();
        assert_eq!(mid.audio_kbps, 96);

        // ~160 kbps total -> 48 kbps audio tier
        let low = calculate_encode_plan(500.0, 10.0).unwrap();
        assert_eq!(low.audio_kbps, 48);

        assert!(calculate_encode_plan(7200.0, 1.0).is_none());
        assert!(calculate_encode_plan(0.0, 10.0).is_none());
        assert!(calculate_encode_plan(-5.0, 10.0).is_none());
        assert!(calculate_encode_plan(60.0, 0.0).is_none());
        assert!(calculate_encode_plan(f64::NAN, 10.0).is_none());
        assert!(calculate_encode_plan(60.0, f64::INFINITY).is_none());
    }

    #[test]
    fn builds_ffmpeg_two_pass_arguments() {
        let src = Path::new("/t/in.mp4");
        let dst = Path::new("/t/out.mp4");
        let log = Path::new("/t/pass");

        let pass1 = build_encode_arguments(src, dst, log, 800, 96, "best", 1, false);
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        assert_eq!(
            pass1,
            vec![
                "-y",
                "-i",
                "/t/in.mp4",
                "-map",
                "0:v:0",
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-b:v",
                "800k",
                "-pass",
                "1",
                "-passlogfile",
                "/t/pass",
                "-progress",
                "pipe:1",
                "-nostats",
                "-an",
                "-f",
                "null",
                null_sink
            ]
        );

        let pass2 = build_encode_arguments(src, dst, log, 800, 96, "720", 2, false);
        assert_eq!(
            pass2,
            vec![
                "-y",
                "-i",
                "/t/in.mp4",
                "-map",
                "0:v:0",
                "-vf",
                "scale=-2:min(ih\\,720)",
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-b:v",
                "800k",
                "-pass",
                "2",
                "-passlogfile",
                "/t/pass",
                "-progress",
                "pipe:1",
                "-nostats",
                "-map",
                "0:a:0?",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-movflags",
                "+faststart",
                "/t/out.mp4"
            ]
        );

        let low_pass1 = build_encode_arguments(src, dst, log, 800, 96, "best", 1, true);
        let mut expected_low = pass1;
        expected_low.splice(15..15, ["-threads".to_string(), "2".to_string()]);
        assert_eq!(low_pass1, expected_low);
    }
}
