const PROGRESS_PREFIX: &str = "__MD_PROGRESS__:";
const POSTPROCESS_PREFIX: &str = "__MD_POST__:";

/// One yt-dlp line produced by the `--progress-template` passed by the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadProgressLine {
    pub status: String,
    pub downloaded_bytes: Option<f64>,
    pub total_bytes: Option<f64>,
    pub fragment_index: Option<f64>,
    pub fragment_count: Option<f64>,
    pub format_id: String,
}

fn parse_optional_non_negative(text: &str) -> Option<f64> {
    if text.is_empty() || text == "NA" {
        return None;
    }
    let parsed = text.parse::<f64>().ok()?;
    if !parsed.is_finite() || parsed < 0.0 {
        return None;
    }
    Some(parsed)
}

/// Parses a `__MD_PROGRESS__:<status>|<downloaded>|<total>|<estimate>|<frag_idx>|<frag_cnt>|<fmt>` line.
#[must_use]
pub fn parse_download_progress_line(line: &str) -> Option<DownloadProgressLine> {
    let payload = line.strip_prefix(PROGRESS_PREFIX)?;
    let fields: Vec<&str> = payload.split('|').collect();
    if fields.len() != 7 || fields[0].is_empty() {
        return None;
    }

    let total_bytes =
        parse_optional_non_negative(fields[2]).or_else(|| parse_optional_non_negative(fields[3]));
    let format_id = if fields[6] == "NA" {
        String::new()
    } else {
        fields[6].to_string()
    };

    Some(DownloadProgressLine {
        status: fields[0].to_string(),
        downloaded_bytes: parse_optional_non_negative(fields[1]),
        total_bytes,
        fragment_index: parse_optional_non_negative(fields[4]),
        fragment_count: parse_optional_non_negative(fields[5]),
        format_id,
    })
}

/// Parses `"__MD_POST__:started|Merger"` into `Some("Merger")`.
#[must_use]
pub fn parse_postprocessor_start(line: &str) -> Option<String> {
    let payload = line.strip_prefix(POSTPROCESS_PREFIX)?;
    let fields: Vec<&str> = payload.split('|').collect();
    if fields.len() != 2 || fields[0] != "started" || fields[1].is_empty() {
        return None;
    }
    Some(fields[1].to_string())
}

/// Turns per-stream yt-dlp progress into one monotonic `0..=100` download percentage.
///
/// The first stream (video) covers `0..=85`, and subsequent streams (audio) cover `85..=100`.
#[derive(Debug, Default, Clone)]
pub struct DownloadProgressSmoother {
    format_id: String,
    started: bool,
    stream: u32,
    last: f64,
}

impl DownloadProgressSmoother {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, line: &DownloadProgressLine) -> Option<f64> {
        if self.started && line.format_id != self.format_id {
            self.stream += 1;
        }
        self.started = true;
        self.format_id.clone_from(&line.format_id);

        let fraction = if line.status == "finished" {
            Some(1.0)
        } else if let (Some(downloaded), Some(total)) = (line.downloaded_bytes, line.total_bytes) {
            if total > 0.0 {
                Some(downloaded / total)
            } else {
                None
            }
        } else if let (Some(idx), Some(count)) = (line.fragment_index, line.fragment_count) {
            if count > 0.0 {
                Some(idx / count)
            } else {
                None
            }
        } else {
            None
        }?;

        let within = fraction.clamp(0.0, 1.0);
        let percent = if self.stream == 0 {
            within * 85.0
        } else {
            85.0 + within * 15.0
        };
        self.last = self.last.max(percent);
        Some(self.last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_and_postprocessor_lines() {
        let line =
            parse_download_progress_line("__MD_PROGRESS__:downloading|1024|2048|NA|NA|NA|137")
                .unwrap();
        assert_eq!(line.status, "downloading");
        assert_eq!(line.downloaded_bytes, Some(1024.0));
        assert_eq!(line.total_bytes, Some(2048.0));
        assert_eq!(line.fragment_index, None);
        assert_eq!(line.fragment_count, None);
        assert_eq!(line.format_id, "137");

        let estimate =
            parse_download_progress_line("__MD_PROGRESS__:downloading|10.5|NA|400|NA|NA|NA")
                .unwrap();
        assert_eq!(estimate.total_bytes, Some(400.0));
        assert!(estimate.format_id.is_empty());

        let fragments =
            parse_download_progress_line("__MD_PROGRESS__:downloading|10|NA|NA|3|12|251").unwrap();
        assert_eq!(fragments.fragment_index, Some(3.0));
        assert_eq!(fragments.fragment_count, Some(12.0));
        assert_eq!(fragments.total_bytes, None);

        assert!(parse_download_progress_line("[download]  42.0% of 1.00MiB").is_none());
        assert!(parse_download_progress_line("__MD_PROGRESS__:downloading|1|2").is_none());
        assert!(parse_download_progress_line("__MD_PROGRESS__:|1|2|3|4|5|6").is_none());

        let garbage =
            parse_download_progress_line("__MD_PROGRESS__:downloading|abc|-5|NA|x|NA|18").unwrap();
        assert_eq!(garbage.downloaded_bytes, None);
        assert_eq!(garbage.total_bytes, None);
        assert_eq!(garbage.fragment_index, None);

        assert_eq!(
            parse_postprocessor_start("__MD_POST__:started|Merger"),
            Some("Merger".to_string())
        );
        assert!(parse_postprocessor_start("__MD_POST__:finished|Merger").is_none());
        assert!(parse_postprocessor_start("[Merger] Merging formats").is_none());
    }

    #[test]
    fn smooths_multi_stream_progress_monotonically() {
        let mut smoother = DownloadProgressSmoother::new();
        let mut at = |text: &str| smoother.update(&parse_download_progress_line(text).unwrap());

        assert_eq!(
            at("__MD_PROGRESS__:downloading|0|1000|NA|NA|NA|137"),
            Some(0.0)
        );
        assert_eq!(
            at("__MD_PROGRESS__:downloading|500|1000|NA|NA|NA|137"),
            Some(42.5)
        );
        assert_eq!(
            at("__MD_PROGRESS__:finished|1000|1000|NA|NA|NA|137"),
            Some(85.0)
        );
        assert_eq!(
            at("__MD_PROGRESS__:downloading|0|100|NA|NA|NA|140"),
            Some(85.0)
        );
        assert_eq!(
            at("__MD_PROGRESS__:downloading|50|100|NA|NA|NA|140"),
            Some(92.5)
        );
        assert_eq!(at("__MD_PROGRESS__:downloading|50|NA|NA|NA|NA|140"), None);
        assert_eq!(
            at("__MD_PROGRESS__:finished|100|100|NA|NA|NA|140"),
            Some(100.0)
        );
    }
}
