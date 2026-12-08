use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use mediadownloader_core::{parse_ffmpeg_duration, DoctorTool, Event, ExitCode, Options, ToolKind};
use mediadownloader_engine::{
    build_download_arguments, build_probe_arguments, parse_ffmpeg_progress_seconds,
    resolve_cookies_browser, resolve_final_output_path, Engine, ProcessOutput, ProcessRequest,
    ProcessRunner, SystemProcessRunner, TempWorkDir, ToolResolver,
};

type ScriptAction = Box<
    dyn Fn(
            &ProcessRequest,
            &Arc<AtomicBool>,
            &mut dyn FnMut(&str),
        ) -> std::io::Result<ProcessOutput>
        + Send
        + Sync,
>;

struct MockRunner {
    recorded: Arc<Mutex<Vec<ProcessRequest>>>,
    actions: Mutex<VecDeque<ScriptAction>>,
}

impl MockRunner {
    fn new(actions: Vec<ScriptAction>) -> Self {
        Self {
            recorded: Arc::new(Mutex::new(Vec::new())),
            actions: Mutex::new(VecDeque::from(actions)),
        }
    }
}

impl ProcessRunner for MockRunner {
    fn run(
        &self,
        request: &ProcessRequest,
        cancel: &Arc<AtomicBool>,
        on_line: &mut dyn FnMut(&str),
    ) -> std::io::Result<ProcessOutput> {
        self.recorded.lock().unwrap().push(request.clone());
        let action = self
            .actions
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected process invocation in MockRunner");
        action(request, cancel, on_line)
    }
}

struct MockResolver {
    yt_dlp: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    js_runtime: Option<PathBuf>,
}

impl MockResolver {
    fn all_present() -> Self {
        Self {
            yt_dlp: Some(PathBuf::from("/mock/bin/yt-dlp")),
            ffmpeg: Some(PathBuf::from("/mock/bin/ffmpeg")),
            js_runtime: Some(PathBuf::from("/mock/bin/deno")),
        }
    }
}

impl ToolResolver for MockResolver {
    fn resolve(&self, kind: ToolKind, _explicit: Option<&Path>) -> Option<PathBuf> {
        match kind {
            ToolKind::YtDlp => self.yt_dlp.clone(),
            ToolKind::Ffmpeg => self.ffmpeg.clone(),
            ToolKind::JavaScriptRuntime => self.js_runtime.clone(),
        }
    }
}

fn unique_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mediadownloader-engine-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn script_ok(lines: &'static [&'static str]) -> ScriptAction {
    Box::new(move |_req, _cancel, on_line| {
        for line in lines {
            on_line(line);
        }
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: lines.join("\n"),
        })
    })
}

#[test]
fn parses_ffmpeg_duration_and_progress_lines() {
    let sample = "Input #0, mov,mp4, from 'video.mp4':\n  Duration: 00:02:15.50, start: 0.000000, bitrate: 2400 kb/s\n";
    assert_eq!(parse_ffmpeg_duration(sample), Some(135.5));
    assert_eq!(parse_ffmpeg_duration("  Duration: N/A"), None);

    assert_eq!(
        parse_ffmpeg_progress_seconds("out_time_us=15500000"),
        Some(15.5)
    );
    assert_eq!(
        parse_ffmpeg_progress_seconds("out_time_ms=30000000"),
        Some(30.0)
    );
    assert_eq!(
        parse_ffmpeg_progress_seconds("out_time=00:01:02.250000"),
        Some(62.25)
    );
    assert_eq!(parse_ffmpeg_progress_seconds("out_time_us=-5"), None);
    assert_eq!(parse_ffmpeg_progress_seconds("frame=120"), None);
}

#[test]
fn yt_dlp_arguments_place_double_dash_before_url_and_scope_auto_cookies_to_youtube() {
    let deno = Path::new("/tools/deno");

    // YouTube URL with auto cookies -> includes --cookies-from-browser firefox
    let yt_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let yt_probe = build_probe_arguments(yt_url, Some("auto"), Some(deno));
    assert_eq!(yt_probe[yt_probe.len() - 2], "--");
    assert_eq!(yt_probe[yt_probe.len() - 1], yt_url);
    assert!(yt_probe
        .windows(2)
        .any(|w| w == ["--cookies-from-browser", "firefox"]));
    assert!(yt_probe
        .windows(2)
        .any(|w| w == ["--js-runtimes", "deno:/tools/deno"]));

    // Non-YouTube URL and look-alike host with auto cookies -> NO --cookies-from-browser
    for non_yt in [
        "https://vimeo.com/123456",
        "https://notyoutube.com/watch?v=1",
        "https://youtube.com.evil.com/watch?v=1",
    ] {
        let args = build_probe_arguments(non_yt, Some("auto"), Some(deno));
        assert_eq!(args[args.len() - 2], "--");
        assert_eq!(args[args.len() - 1], non_yt);
        assert!(!args.iter().any(|a| a == "--cookies-from-browser"));
        assert_eq!(resolve_cookies_browser(Some("auto"), non_yt), None);
    }

    // Download arguments with time range
    let opts = Options {
        url: yt_url.to_string(),
        quality: "720".to_string(),
        format: "mp4".to_string(),
        cookies_from_browser: Some("auto".to_string()),
        start_time_seconds: Some(10.0),
        end_time_seconds: Some(40.0),
        ..Options::default()
    };
    let dl_args = build_download_arguments(
        &opts,
        Path::new("/tmp/work"),
        Path::new("/tools/ffmpeg"),
        Some(deno),
    );
    assert_eq!(dl_args[dl_args.len() - 2], "--");
    assert_eq!(dl_args[dl_args.len() - 1], yt_url);
    assert!(dl_args
        .windows(2)
        .any(|w| w == ["--cookies-from-browser", "firefox"]));
    assert!(dl_args
        .windows(2)
        .any(|w| w == ["--download-sections", "*10-40"]));
    assert!(dl_args.iter().any(|a| a == "--force-keyframes-at-cuts"));
    assert!(!dl_args
        .iter()
        .any(|a| a == "cmd" || a == "/C" || a == "sh" || a == "-c"));
}

#[test]
fn doctor_reports_tools_versions_and_exit_codes() {
    let runner = MockRunner::new(vec![
        script_ok(&["2026.01.01"]),
        script_ok(&["ffmpeg version 7.1 Copyright (c) 2000-2025"]),
        script_ok(&["deno 2.3.0"]),
    ]);
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let code = engine.doctor(&Options::default(), &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Doctor { tools }
            if tools.yt_dlp == DoctorTool::found("/mock/bin/yt-dlp")
                && tools.ffmpeg == DoctorTool::found("/mock/bin/ffmpeg")
                && tools.javascript_runtime == DoctorTool::found("/mock/bin/deno")
    )));

    // Missing ffmpeg -> ExitCode::MissingTool (3)
    let runner_missing = MockRunner::new(vec![script_ok(&["2026.01.01"])]);
    let resolver_missing = MockResolver {
        yt_dlp: Some(PathBuf::from("/mock/bin/yt-dlp")),
        ffmpeg: None,
        js_runtime: None,
    };
    let engine_missing = Engine::with_runner_and_resolver(runner_missing, resolver_missing);
    let mut events_missing = Vec::new();
    let code_missing = engine_missing.doctor(&Options::default(), &mut events_missing, &cancel);
    assert_eq!(code_missing, ExitCode::MissingTool);
}

#[test]
fn probe_returns_parsed_json_and_validates_url() {
    let runner = MockRunner::new(vec![script_ok(&[
        r#"{"id":"abc123","title":"Ma vidéo","duration":42}"#,
    ])]);
    let recorded = runner.recorded.clone();
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let opts = Options {
        url: "https://www.youtube.com/watch?v=abc123".to_string(),
        ..Options::default()
    };
    let code = engine.probe(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Probe { data } if data["id"] == "abc123" && data["duration"] == 42
    )));

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].executable, PathBuf::from("/mock/bin/yt-dlp"));
    assert_eq!(reqs[0].args[reqs[0].args.len() - 2], "--");

    // Invalid URL rejected with BadArgs
    let mut bad_events = Vec::new();
    let bad_opts = Options {
        url: "file:///etc/passwd".to_string(),
        ..Options::default()
    };
    assert_eq!(
        engine.probe(&bad_opts, &mut bad_events, &cancel),
        ExitCode::BadArgs
    );
    assert!(bad_events.iter().any(|e| matches!(e, Event::Error { .. })));
}

#[test]
fn download_pipeline_without_reencode_streams_progress_and_cleans_temp_dir() {
    let out_dir = unique_test_dir("dl-direct");
    let orphan = out_dir.join(".mediadownloader-999999-1");
    fs::create_dir_all(&orphan).unwrap();

    let download_action: ScriptAction = Box::new(|req, _cancel, on_line| {
        let work_dir = req.working_dir.as_ref().expect("working_dir must be set");
        on_line("__MD_DL__:abc123");
        on_line("__MD_PROGRESS__:downloading|500|1000|NA|NA|NA|137");
        on_line("__MD_PROGRESS__:finished|1000|1000|NA|NA|NA|137");
        on_line("__MD_POST__:started|Merger");
        fs::write(work_dir.join("source.mp4"), vec![b'x'; 2048]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let runner = MockRunner::new(vec![download_action]);
    let recorded = runner.recorded.clone();
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let opts = Options {
        url: "https://example.test/video".to_string(),
        output_directory: Some(out_dir.clone()),
        title: "Clip: Test?".to_string(),
        ..Options::default()
    };

    let code = engine.download(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok, "events: {events:?}");
    assert!(!orphan.exists(), "orphaned temp dir should be cleaned");

    // Verify no temp dirs remain
    let temp_dirs_left = fs::read_dir(&out_dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".mediadownloader-")
        })
        .count();
    assert_eq!(temp_dirs_left, 0);

    // Verify sanitized output file exists and Completed event emitted
    let expected_file = out_dir.join("Clip_ Test_.mp4");
    assert!(expected_file.is_file());
    assert_eq!(fs::metadata(&expected_file).unwrap().len(), 2048);

    assert!(events.iter().any(|e| matches!(e, Event::Started { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Phase { stage } if stage == "inspection")));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Phase { stage } if stage == "download")));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Phase { stage } if stage == "merge")));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Progress { stage, percent, .. } if stage == "download" && (*percent - 42.5).abs() < 0.01)));
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::EncodingPlan { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Completed { bytes, .. } if *bytes == 2048)));
    assert_eq!(
        recorded.lock().unwrap().len(),
        1,
        "ffmpeg must not be invoked when max_size_mb is None"
    );

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn download_over_20_mib_without_max_size_mb_skips_ffmpeg_and_keeps_non_mp4_untouched() {
    let out_dir = unique_test_dir("dl-large-unlimited");
    let large_size = 21 * 1024 * 1024; // > 20 MiB

    let download_action: ScriptAction = Box::new(move |req, _cancel, on_line| {
        let work_dir = req.working_dir.as_ref().expect("working_dir must be set");
        on_line("__MD_DL__:large123");
        fs::write(work_dir.join("source.mkv"), vec![0xABu8; large_size]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let runner = MockRunner::new(vec![download_action]);
    let recorded = runner.recorded.clone();
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let opts = Options {
        url: "https://example.test/large-video".to_string(),
        output_directory: Some(out_dir.clone()),
        title: "Grande Video".to_string(),
        format: "mkv".to_string(),
        max_size_mb: None,
        ..Options::default()
    };

    let code = engine.download(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok, "events: {events:?}");

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 1, "only yt-dlp should be invoked");
    assert_eq!(reqs[0].executable, PathBuf::from("/mock/bin/yt-dlp"));

    let expected_file = out_dir.join("Grande Video.mkv");
    assert!(expected_file.is_file());
    assert_eq!(
        fs::metadata(&expected_file).unwrap().len(),
        large_size as u64
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::EncodingPlan { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Completed { bytes, .. } if *bytes == large_size as u64)));

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn download_pipeline_rejects_oversized_reencoded_file_with_size_exceeded() {
    let out_dir = unique_test_dir("dl-size-exceeded");

    let download_action: ScriptAction = Box::new(|req, _cancel, on_line| {
        let work_dir = req.working_dir.as_ref().unwrap();
        on_line("__MD_DL__:oversized");
        fs::write(work_dir.join("source.mp4"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let probe_duration_action: ScriptAction = Box::new(|_req, _cancel, _on_line| {
        Ok(ProcessOutput {
            exit_code: 1,
            cancelled: false,
            output: "  Duration: 00:00:20.00, start: 0.000000".to_string(),
        })
    });

    let pass1_action: ScriptAction = Box::new(|_req, _cancel, _on_line| {
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let pass2_action: ScriptAction = Box::new(|req, _cancel, _on_line| {
        let dest = PathBuf::from(req.args.last().unwrap());
        // Write 1.5 MiB (> 1.0 MiB limit)
        fs::write(&dest, vec![1u8; 1536 * 1024]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let runner = MockRunner::new(vec![
        download_action,
        probe_duration_action,
        pass1_action,
        pass2_action,
    ]);
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let opts = Options {
        url: "https://example.test/oversized".to_string(),
        output_directory: Some(out_dir.clone()),
        title: "Trop Gros".to_string(),
        max_size_mb: Some(1.0),
        ..Options::default()
    };

    let code = engine.download(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Failure);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Error { code, .. } if code == "size_exceeded")),
        "expected size_exceeded error event, got: {events:?}"
    );
    assert!(!events.iter().any(|e| matches!(e, Event::Completed { .. })));
    assert!(!out_dir.join("Trop Gros.mp4").exists());
    assert_eq!(
        fs::read_dir(&out_dir).unwrap().count(),
        0,
        "output dir should have no moved file or leftover temp dir"
    );

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn download_pipeline_reencodes_two_pass_when_exceeding_target_size_using_clip_duration() {
    let out_dir = unique_test_dir("dl-encode");
    // Pre-create a file to verify non-clobbering naming
    fs::write(out_dir.join("Mon Clip.mp4"), b"existing").unwrap();

    let download_action: ScriptAction = Box::new(|req, _cancel, on_line| {
        let work_dir = req.working_dir.as_ref().unwrap();
        on_line("__MD_DL__:xyz");
        // Write 2 MiB file (> 1.0 MiB max_size_mb)
        fs::write(work_dir.join("source.mp4"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let probe_duration_action: ScriptAction = Box::new(|_req, _cancel, _on_line| {
        // Full video is 3600s, which would be impossible for 1 MiB,
        // but clip is 20s (10..30), which succeeds!
        Ok(ProcessOutput {
            exit_code: 1,
            cancelled: false,
            output: "  Duration: 01:00:00.00, start: 0.000000".to_string(),
        })
    });

    let pass1_action: ScriptAction = Box::new(|req, _cancel, on_line| {
        assert!(req.low_priority);
        assert!(req.args.windows(2).any(|w| w == ["-pass", "1"]));
        assert!(req.args.windows(2).any(|w| w == ["-threads", "2"]));
        on_line("out_time_us=10000000");
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let pass2_action: ScriptAction = Box::new(|req, _cancel, on_line| {
        assert!(req.low_priority);
        assert!(req.args.windows(2).any(|w| w == ["-pass", "2"]));
        let dest = PathBuf::from(req.args.last().unwrap());
        on_line("out_time_us=10000000");
        fs::write(&dest, vec![1u8; 512 * 1024]).unwrap();
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: String::new(),
        })
    });

    let runner = MockRunner::new(vec![
        download_action,
        probe_duration_action,
        pass1_action,
        pass2_action,
    ]);
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let opts = Options {
        url: "https://www.youtube.com/watch?v=clip123".to_string(),
        output_directory: Some(out_dir.clone()),
        title: "Mon Clip".to_string(),
        max_size_mb: Some(1.0),
        start_time_seconds: Some(10.0),
        end_time_seconds: Some(30.0),
        low_resources: true,
        overwrite: false,
        ..Options::default()
    };

    let code = engine.download(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok);

    // Original file untouched; new file written as "Mon Clip (1).mp4"
    assert_eq!(fs::read(out_dir.join("Mon Clip.mp4")).unwrap(), b"existing");
    let final_file = out_dir.join("Mon Clip (1).mp4");
    assert!(final_file.is_file());
    assert_eq!(fs::metadata(&final_file).unwrap().len(), 512 * 1024);

    assert!(events.iter().any(|e| matches!(
        e,
        Event::EncodingPlan { duration_seconds, .. } if (*duration_seconds - 20.0).abs() < 0.01
    )));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Progress { stage, pass: Some(1), percent } if stage == "encode" && *percent >= 25.0)));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Progress { stage, pass: Some(2), percent } if stage == "encode" && *percent >= 75.0)));

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn download_cancellation_cleans_up_temp_dir_and_emits_cancelled_error() {
    let out_dir = unique_test_dir("dl-cancel");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancel.clone();

    let cancelled_action: ScriptAction = Box::new(move |req, _cancel, _on_line| {
        let work_dir = req.working_dir.as_ref().unwrap();
        fs::write(work_dir.join("partial.part"), b"partial").unwrap();
        cancel_trigger.store(true, Ordering::Relaxed);
        Ok(ProcessOutput {
            exit_code: -1,
            cancelled: true,
            output: String::new(),
        })
    });

    let runner = MockRunner::new(vec![cancelled_action]);
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let mut events = Vec::new();

    let opts = Options {
        url: "https://example.test/video".to_string(),
        output_directory: Some(out_dir.clone()),
        ..Options::default()
    };

    let code = engine.download(&opts, &mut events, &cancel);
    assert_eq!(code, ExitCode::Failure);
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Error { code, .. } if code == "cancelled")));

    // Temp dir must be removed on drop
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 0);

    let _ = fs::remove_dir_all(&out_dir);
}

#[test]
fn update_runs_yt_dlp_u_and_streams_logs() {
    let runner = MockRunner::new(vec![script_ok(&[
        "Current version: stable@2026.01.01",
        "yt-dlp is up to date",
    ])]);
    let recorded = runner.recorded.clone();
    let engine = Engine::with_runner_and_resolver(runner, MockResolver::all_present());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();

    let code = engine.update(&Options::default(), &mut events, &cancel);
    assert_eq!(code, ExitCode::Ok);
    assert_eq!(recorded.lock().unwrap()[0].args, vec!["-U"]);
    assert_eq!(events.len(), 2);
}

#[test]
fn system_process_runner_respects_pre_cancellation_and_temp_dir_raii() {
    let out_dir = unique_test_dir("raii");
    let temp_path = {
        let guard = TempWorkDir::create_in(&out_dir).unwrap();
        assert!(guard.path().is_dir());
        guard.path().to_path_buf()
    };
    assert!(!temp_path.exists());

    let p1 = resolve_final_output_path(&out_dir, "CON", ".mp4", false);
    assert_eq!(p1.file_name().unwrap(), "_CON.mp4");

    let runner = SystemProcessRunner;
    let cancel = Arc::new(AtomicBool::new(true));
    let req = ProcessRequest::new("nonexistent-binary-never-spawned", vec![]);
    let mut noop = |_line: &str| {};
    let out = runner.run(&req, &cancel, &mut noop).unwrap();
    assert!(out.cancelled);

    let _ = fs::remove_dir_all(&out_dir);
}
