use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mediadownloader_core::{
    build_encode_arguments, calculate_encode_plan_for_clip, cleanup_orphaned_temp_dirs,
    effective_duration_seconds, ensure_output_directory, find_tool, is_process_running,
    is_resolution, is_supported_browser, is_supported_url, is_youtube_url,
    parse_download_progress_line, parse_ffmpeg_duration, parse_postprocessor_start,
    summarize_download_failure, validate_time_range, DoctorTool, DoctorTools,
    DownloadProgressSmoother, Event, ExitCode, Options, TimeRange, ToolKind, ToolLookupContext,
};

use crate::args::{
    build_download_arguments, build_ffmpeg_probe_arguments, build_probe_arguments,
    build_update_arguments, parse_ffmpeg_progress_seconds, BEFORE_DL_PREFIX,
};
use crate::paths::{
    default_videos_directory, move_file_to_destination, resolve_final_output_path, TempWorkDir,
};
use crate::process::{ProcessRequest, ProcessRunner, SystemProcessRunner};

/// Consumer of structured [`Event`] values emitted by [`Engine`].
pub trait EventSink {
    fn emit(&mut self, event: Event);
}

impl EventSink for Vec<Event> {
    fn emit(&mut self, event: Event) {
        self.push(event);
    }
}

/// Abstraction for resolving external tools (`yt-dlp`, `ffmpeg`, JS runtime).
pub trait ToolResolver: Send + Sync {
    fn resolve(&self, kind: ToolKind, explicit: Option<&Path>) -> Option<PathBuf>;
}

/// Default [`ToolResolver`] backed by [`mediadownloader_core::find_tool`].
#[derive(Debug, Default, Clone)]
pub struct DefaultToolResolver {
    context: ToolLookupContext,
}

impl DefaultToolResolver {
    #[must_use]
    pub fn new(context: ToolLookupContext) -> Self {
        Self { context }
    }
}

impl ToolResolver for DefaultToolResolver {
    fn resolve(&self, kind: ToolKind, explicit: Option<&Path>) -> Option<PathBuf> {
        find_tool(kind, explicit, &self.context)
    }
}

/// Core MediaDownloader execution engine orchestrating `doctor`, `probe`, `download`, and `update`.
#[derive(Debug)]
pub struct Engine<R = SystemProcessRunner, T = DefaultToolResolver> {
    runner: R,
    resolver: T,
}

impl Engine<SystemProcessRunner, DefaultToolResolver> {
    #[must_use]
    pub fn new(context: ToolLookupContext) -> Self {
        Self {
            runner: SystemProcessRunner,
            resolver: DefaultToolResolver::new(context),
        }
    }
}

impl<R: ProcessRunner, T: ToolResolver> Engine<R, T> {
    #[must_use]
    pub fn with_runner_and_resolver(runner: R, resolver: T) -> Self {
        Self { runner, resolver }
    }

    /// Checks availability and versions of `yt-dlp`, `ffmpeg`, and the JavaScript runtime (`deno`/`node`).
    pub fn doctor(
        &self,
        options: &Options,
        sink: &mut dyn EventSink,
        cancel: &Arc<AtomicBool>,
    ) -> ExitCode {
        let yt_dlp_path = self
            .resolver
            .resolve(ToolKind::YtDlp, options.yt_dlp.as_deref());
        let ffmpeg_path = self
            .resolver
            .resolve(ToolKind::Ffmpeg, options.ffmpeg.as_deref());
        let js_runtime_path = self.resolver.resolve(ToolKind::JavaScriptRuntime, None);

        if let Some(path) = &yt_dlp_path {
            self.log_tool_version("yt-dlp", path, &["--version"], sink, cancel);
        }
        if let Some(path) = &ffmpeg_path {
            self.log_tool_version("ffmpeg", path, &["-version"], sink, cancel);
        }
        if let Some(path) = &js_runtime_path {
            self.log_tool_version("runtime JavaScript", path, &["--version"], sink, cancel);
        }

        let yt_dlp = yt_dlp_path
            .as_deref()
            .map_or_else(DoctorTool::missing, |p| {
                DoctorTool::found(p.to_string_lossy().into_owned())
            });
        let ffmpeg = ffmpeg_path
            .as_deref()
            .map_or_else(DoctorTool::missing, |p| {
                DoctorTool::found(p.to_string_lossy().into_owned())
            });
        let javascript_runtime = js_runtime_path
            .as_deref()
            .map_or_else(DoctorTool::missing, |p| {
                DoctorTool::found(p.to_string_lossy().into_owned())
            });

        let js_required = !options.url.is_empty() && is_youtube_url(&options.url);
        let all_required_found =
            yt_dlp.found && ffmpeg.found && (!js_required || javascript_runtime.found);

        sink.emit(Event::Doctor {
            tools: DoctorTools {
                yt_dlp,
                ffmpeg,
                javascript_runtime,
            },
        });

        if all_required_found {
            ExitCode::Ok
        } else {
            ExitCode::MissingTool
        }
    }

    /// Probes media metadata via `yt-dlp --dump-single-json`.
    pub fn probe(
        &self,
        options: &Options,
        sink: &mut dyn EventSink,
        cancel: &Arc<AtomicBool>,
    ) -> ExitCode {
        if options.url.is_empty() {
            emit_error(sink, "invalid_arguments", "L'option --url est obligatoire.");
            return ExitCode::BadArgs;
        }
        if !is_supported_url(&options.url) {
            emit_error(
                sink,
                "invalid_url",
                "Seules les URL HTTP et HTTPS sont acceptées.",
            );
            return ExitCode::BadArgs;
        }
        if let Some(browser) = &options.cookies_from_browser {
            if !is_supported_browser(browser) {
                emit_error(
                    sink,
                    "invalid_arguments",
                    "Navigateur non pris en charge pour l'authentification.",
                );
                return ExitCode::BadArgs;
            }
        }

        let Some(yt_dlp_path) = self
            .resolver
            .resolve(ToolKind::YtDlp, options.yt_dlp.as_deref())
        else {
            emit_error(sink, "tool_missing", "yt-dlp est introuvable.");
            return ExitCode::MissingTool;
        };
        let js_runtime_path = self.resolver.resolve(ToolKind::JavaScriptRuntime, None);

        let args = build_probe_arguments(
            &options.url,
            options.cookies_from_browser.as_deref(),
            js_runtime_path.as_deref(),
        );
        let request = ProcessRequest::new(yt_dlp_path, args);
        let mut noop = |_line: &str| {};
        let output = match self.runner.run(&request, cancel, &mut noop) {
            Ok(out) => out,
            Err(err) => {
                emit_error(
                    sink,
                    "probe_failed",
                    &format!("Impossible de lancer yt-dlp : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        if output.cancelled || cancel.load(Ordering::Relaxed) {
            emit_error(sink, "cancelled", "Inspection annulée.");
            return ExitCode::Failure;
        }
        if output.exit_code != 0 {
            emit_error(
                sink,
                "probe_failed",
                &summarize_download_failure(&output.output),
            );
            return ExitCode::Failure;
        }

        let Some(data) = parse_json_payload(&output.output) else {
            emit_error(
                sink,
                "probe_failed",
                "La sortie d'inspection de yt-dlp n'est pas un JSON valide.",
            );
            return ExitCode::Failure;
        };

        sink.emit(Event::Probe { data });
        ExitCode::Ok
    }

    /// Runs the full download -> duration probe -> optional two-pass encode -> atomic move pipeline.
    pub fn download(
        &self,
        options: &Options,
        sink: &mut dyn EventSink,
        cancel: &Arc<AtomicBool>,
    ) -> ExitCode {
        let time_range = match validate_download_options(options) {
            Ok(range) => range,
            Err(message) => {
                emit_error(sink, "invalid_arguments", &message);
                return ExitCode::BadArgs;
            }
        };

        let Some(yt_dlp_path) = self
            .resolver
            .resolve(ToolKind::YtDlp, options.yt_dlp.as_deref())
        else {
            emit_error(sink, "tool_missing", "yt-dlp est introuvable.");
            return ExitCode::MissingTool;
        };
        let Some(ffmpeg_path) = self
            .resolver
            .resolve(ToolKind::Ffmpeg, options.ffmpeg.as_deref())
        else {
            emit_error(sink, "tool_missing", "FFmpeg est introuvable.");
            return ExitCode::MissingTool;
        };
        let js_runtime_path = self.resolver.resolve(ToolKind::JavaScriptRuntime, None);
        if js_runtime_path.is_none() && is_youtube_url(&options.url) {
            sink.emit(Event::Log {
                level: "warning".to_string(),
                message: "Aucun runtime JavaScript compatible (Deno ou Node) n'a été détecté pour YouTube."
                    .to_string(),
            });
        }

        let output_dir =
            match resolve_writable_output_dir(options.output_directory.as_deref(), sink) {
                Ok(dir) => dir,
                Err(message) => {
                    emit_error(sink, "invalid_output_directory", &message);
                    return ExitCode::Failure;
                }
            };

        let _ = cleanup_orphaned_temp_dirs(&output_dir, is_process_running);

        let temp_dir = match TempWorkDir::create_in(&output_dir) {
            Ok(dir) => dir,
            Err(err) => {
                emit_error(
                    sink,
                    "invalid_output_directory",
                    &format!("Impossible de créer le dossier temporaire : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        sink.emit(Event::Started {
            output_directory: output_dir.to_string_lossy().into_owned(),
        });
        sink.emit(Event::Phase {
            stage: "inspection".to_string(),
        });

        let download_args = build_download_arguments(
            options,
            temp_dir.path(),
            &ffmpeg_path,
            js_runtime_path.as_deref(),
        );
        let download_req = ProcessRequest::new(yt_dlp_path, download_args)
            .with_working_dir(temp_dir.path().to_path_buf());

        let mut smoother = DownloadProgressSmoother::new();
        let mut download_phase_emitted = false;
        let mut merge_phase_emitted = false;

        let download_res = self.runner.run(&download_req, cancel, &mut |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            if trimmed.starts_with(BEFORE_DL_PREFIX) {
                if !download_phase_emitted {
                    download_phase_emitted = true;
                    sink.emit(Event::Phase {
                        stage: "download".to_string(),
                    });
                }
                return;
            }
            if let Some(progress_line) = parse_download_progress_line(trimmed) {
                if let Some(percent) = smoother.update(&progress_line) {
                    sink.emit(Event::progress("download", percent, None));
                }
                return;
            }
            if let Some(postprocessor) = parse_postprocessor_start(trimmed) {
                if postprocessor == "Merger" && !merge_phase_emitted {
                    merge_phase_emitted = true;
                    sink.emit(Event::Phase {
                        stage: "merge".to_string(),
                    });
                }
                return;
            }
            sink.emit(Event::Log {
                level: "info".to_string(),
                message: trimmed.to_string(),
            });
        });

        let download_output = match download_res {
            Ok(out) => out,
            Err(err) => {
                emit_error(
                    sink,
                    "download_failed",
                    &format!("Impossible de lancer yt-dlp : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        if download_output.cancelled || cancel.load(Ordering::Relaxed) {
            emit_error(sink, "cancelled", "Téléchargement annulé.");
            return ExitCode::Failure;
        }
        if download_output.exit_code != 0 {
            emit_error(
                sink,
                "download_failed",
                &summarize_download_failure(&download_output.output),
            );
            return ExitCode::Failure;
        }

        let Some(downloaded_file) = find_downloaded_media_file(temp_dir.path()) else {
            emit_error(
                sink,
                "download_failed",
                "Aucun fichier vidéo téléchargé n'a été trouvé dans le dossier temporaire.",
            );
            return ExitCode::Failure;
        };

        let downloaded_size = match fs::metadata(&downloaded_file) {
            Ok(meta) if meta.len() > 0 => meta.len(),
            Ok(_) => {
                emit_error(
                    sink,
                    "download_failed",
                    "Le fichier vidéo téléchargé est vide.",
                );
                return ExitCode::Failure;
            }
            Err(err) => {
                emit_error(
                    sink,
                    "download_failed",
                    &format!("Impossible de lire le fichier téléchargé : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        let target_limit_bytes = options
            .max_size_mb
            .map(|mb| (mb * 1024.0 * 1024.0).floor() as u64);

        let (final_source, final_ext, final_stage, final_pass) = if let Some(target_limit_bytes) =
            target_limit_bytes.filter(|&limit| downloaded_size > limit)
        {
            let probe_req = ProcessRequest::new(
                ffmpeg_path.clone(),
                build_ffmpeg_probe_arguments(&downloaded_file),
            );
            let mut noop = |_line: &str| {};
            let probe_res = match self.runner.run(&probe_req, cancel, &mut noop) {
                Ok(out) => out,
                Err(err) => {
                    emit_error(
                        sink,
                        "probe_failed",
                        &format!("Impossible de lancer FFmpeg pour lire la durée : {err}"),
                    );
                    return ExitCode::Failure;
                }
            };

            if probe_res.cancelled || cancel.load(Ordering::Relaxed) {
                emit_error(sink, "cancelled", "Traitement annulé.");
                return ExitCode::Failure;
            }

            let probed_duration = parse_ffmpeg_duration(&probe_res.output);

            let full_duration = match (probed_duration, time_range) {
                (Some(d), _) => d,
                (None, Some(range)) => range.duration_seconds(),
                (None, None) => {
                    emit_error(
                        sink,
                        "duration_unknown",
                        "Impossible de déterminer la durée de la vidéo pour le réencodage.",
                    );
                    return ExitCode::Failure;
                }
            };

            let effective_duration = effective_duration_seconds(full_duration, time_range);
            let Some(plan) =
                calculate_encode_plan_for_clip(full_duration, time_range, options.max_size_mb)
            else {
                emit_error(
                        sink,
                        "encode_plan_impossible",
                        "La durée de la vidéo est trop longue pour respecter la taille maximale demandée.",
                    );
                return ExitCode::Failure;
            };

            sink.emit(Event::EncodingPlan {
                duration_seconds: effective_duration,
                video_kbps: plan.video_kbps,
                audio_kbps: plan.audio_kbps,
            });

            let encoded_path = temp_dir.path().join("encoded.mp4");
            let pass_log = temp_dir.path().join("ffmpeg2pass");

            for pass in [1u8, 2u8] {
                let base_percent = if pass == 1 { 0.0 } else { 50.0 };
                sink.emit(Event::progress("encode", base_percent, Some(pass)));

                let encode_args = build_encode_arguments(
                    &downloaded_file,
                    &encoded_path,
                    &pass_log,
                    plan.video_kbps,
                    plan.audio_kbps,
                    &options.quality,
                    pass,
                    options.low_resources,
                );
                let encode_req = ProcessRequest::new(ffmpeg_path.clone(), encode_args)
                    .with_working_dir(temp_dir.path().to_path_buf())
                    .with_low_priority(options.low_resources);

                let mut last_reported = base_percent;
                let encode_res = self.runner.run(&encode_req, cancel, &mut |line| {
                    if let Some(secs) = parse_ffmpeg_progress_seconds(line) {
                        if effective_duration > 0.0 {
                            let fraction = (secs / effective_duration).clamp(0.0, 1.0);
                            let pct = base_percent + fraction * 50.0;
                            if pct > last_reported {
                                last_reported = pct;
                                sink.emit(Event::progress("encode", pct, Some(pass)));
                            }
                        }
                    }
                });

                let encode_out = match encode_res {
                    Ok(out) => out,
                    Err(err) => {
                        emit_error(
                            sink,
                            "encode_failed",
                            &format!("Impossible de lancer FFmpeg (passe {pass}) : {err}"),
                        );
                        return ExitCode::Failure;
                    }
                };

                if encode_out.cancelled || cancel.load(Ordering::Relaxed) {
                    emit_error(sink, "cancelled", "Réencodage annulé.");
                    return ExitCode::Failure;
                }
                if encode_out.exit_code != 0 {
                    emit_error(
                        sink,
                        "encode_failed",
                        &format!("Le réencodage FFmpeg a échoué lors de la passe {pass}."),
                    );
                    return ExitCode::Failure;
                }
            }

            let encoded_size = match fs::metadata(&encoded_path) {
                Ok(meta) if meta.len() > 0 => meta.len(),
                _ => {
                    emit_error(
                        sink,
                        "encode_failed",
                        "Le fichier réencodé est absent ou vide après FFmpeg.",
                    );
                    return ExitCode::Failure;
                }
            };

            if encoded_size > target_limit_bytes {
                emit_error(
                        sink,
                        "size_exceeded",
                        &format!(
                            "Le fichier réencodé ({:.2} Mo) dépasse la taille maximale demandée ({:.2} Mo).",
                            encoded_size as f64 / (1024.0 * 1024.0),
                            target_limit_bytes as f64 / (1024.0 * 1024.0),
                        ),
                    );
                return ExitCode::Failure;
            }

            (encoded_path, "mp4".to_string(), "encode", Some(2u8))
        } else {
            let ext = downloaded_file
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty())
                .unwrap_or(&options.format)
                .to_string();
            (downloaded_file.clone(), ext, "download", None)
        };

        let stem = if !options.title.trim().is_empty() {
            options.title.trim().to_string()
        } else {
            downloaded_file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string()
        };

        let destination =
            resolve_final_output_path(&output_dir, &stem, &final_ext, options.overwrite);

        if let Err(err) = move_file_to_destination(&final_source, &destination, options.overwrite) {
            emit_error(
                sink,
                "move_failed",
                &format!(
                    "Impossible de déplacer le fichier final vers {} : {err}",
                    destination.display()
                ),
            );
            return ExitCode::Failure;
        }

        let final_bytes = match fs::metadata(&destination) {
            Ok(meta) => meta.len(),
            Err(err) => {
                emit_error(
                    sink,
                    "move_failed",
                    &format!("Impossible de vérifier le fichier final : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        sink.emit(Event::progress(final_stage, 100.0, final_pass));
        sink.emit(Event::Completed {
            path: destination.to_string_lossy().into_owned(),
            bytes: final_bytes,
        });

        ExitCode::Ok
    }

    /// Updates `yt-dlp` in place via `yt-dlp -U`.
    pub fn update(
        &self,
        options: &Options,
        sink: &mut dyn EventSink,
        cancel: &Arc<AtomicBool>,
    ) -> ExitCode {
        let Some(yt_dlp_path) = self
            .resolver
            .resolve(ToolKind::YtDlp, options.yt_dlp.as_deref())
        else {
            emit_error(sink, "tool_missing", "yt-dlp est introuvable.");
            return ExitCode::MissingTool;
        };

        let request = ProcessRequest::new(yt_dlp_path, build_update_arguments());
        let output = match self.runner.run(&request, cancel, &mut |line| {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                sink.emit(Event::Log {
                    level: "info".to_string(),
                    message: trimmed.to_string(),
                });
            }
        }) {
            Ok(out) => out,
            Err(err) => {
                emit_error(
                    sink,
                    "update_failed",
                    &format!("Impossible de lancer la mise à jour de yt-dlp : {err}"),
                );
                return ExitCode::Failure;
            }
        };

        if output.cancelled || cancel.load(Ordering::Relaxed) {
            emit_error(sink, "cancelled", "Mise à jour annulée.");
            return ExitCode::Failure;
        }
        if output.exit_code != 0 {
            emit_error(sink, "update_failed", "La mise à jour de yt-dlp a échoué.");
            return ExitCode::Failure;
        }

        ExitCode::Ok
    }

    fn log_tool_version(
        &self,
        label: &str,
        executable: &Path,
        args: &[&str],
        sink: &mut dyn EventSink,
        cancel: &Arc<AtomicBool>,
    ) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let req = ProcessRequest::new(
            executable.to_path_buf(),
            args.iter().map(|s| (*s).to_string()).collect(),
        );
        let mut noop = |_line: &str| {};
        if let Ok(out) = self.runner.run(&req, cancel, &mut noop) {
            if let Some(first_line) = out.output.lines().map(str::trim).find(|l| !l.is_empty()) {
                sink.emit(Event::Log {
                    level: "info".to_string(),
                    message: format!("{label} détecté : {first_line}"),
                });
            }
        }
    }
}

fn emit_error(sink: &mut dyn EventSink, code: &str, message: &str) {
    sink.emit(Event::Error {
        code: code.to_string(),
        message: message.to_string(),
    });
}

fn validate_download_options(options: &Options) -> Result<Option<TimeRange>, String> {
    if options.url.is_empty() {
        return Err("L'option --url est obligatoire.".to_string());
    }
    if !is_supported_url(&options.url) {
        return Err("Seules les URL HTTP et HTTPS sont acceptées.".to_string());
    }
    if options.quality != "best" && !is_resolution(&options.quality) {
        return Err("La qualité doit être best ou une hauteur telle que 720 ou 1080.".to_string());
    }
    if !matches!(options.format.as_str(), "mp4" | "mkv" | "webm") {
        return Err("Le format doit être mp4, mkv ou webm.".to_string());
    }
    if let Some(max_mb) = options.max_size_mb {
        if !max_mb.is_finite() || max_mb <= 0.0 {
            return Err("La taille maximale doit être un nombre strictement positif.".to_string());
        }
        if options.format != "mp4" {
            return Err("La limitation de taille produit actuellement un fichier MP4.".to_string());
        }
    }
    if options.title.chars().count() > 180 {
        return Err("Le titre personnalisé est limité à 180 caractères.".to_string());
    }
    if let Some(browser) = &options.cookies_from_browser {
        if !is_supported_browser(browser) {
            return Err("Navigateur non pris en charge pour l'authentification.".to_string());
        }
    }
    validate_time_range(options.start_time_seconds, options.end_time_seconds)
}

fn resolve_writable_output_dir(
    requested: Option<&Path>,
    sink: &mut dyn EventSink,
) -> Result<PathBuf, String> {
    if let Some(dir) = requested {
        match ensure_output_directory(dir) {
            Ok(resolved) => return Ok(resolved),
            Err(_) => {
                let fallback = default_videos_directory();
                match ensure_output_directory(&fallback) {
                    Ok(resolved_fallback) => {
                        sink.emit(Event::Log {
                            level: "warning".to_string(),
                            message: format!(
                                "Dossier de sortie inutilisable ({}), enregistrement dans le dossier Vidéos : {}",
                                dir.display(),
                                resolved_fallback.display()
                            ),
                        });
                        return Ok(resolved_fallback);
                    }
                    Err(err) => {
                        return Err(format!(
                            "Dossier Vidéos inutilisable ({}) : {err}",
                            fallback.display()
                        ));
                    }
                }
            }
        }
    }

    let default_dir = default_videos_directory();
    ensure_output_directory(&default_dir).map_err(|err| {
        format!(
            "Dossier Vidéos inutilisable ({}) : {err}",
            default_dir.display()
        )
    })
}

fn parse_json_payload(output: &str) -> Option<serde_json::Value> {
    let trimmed = output.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(val);
    }
    for line in trimmed.lines().rev() {
        let candidate = line.trim();
        if candidate.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate) {
                return Some(val);
            }
        }
    }
    None
}

fn find_downloaded_media_file(temp_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(temp_dir).ok()?;
    let mut best: Option<(u64, PathBuf)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "part" | "ytdl" | "log" | "mbtree" | "tmp") {
            continue;
        }
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if best.as_ref().is_none_or(|(best_len, _)| len > *best_len) {
            best = Some((len, path));
        }
    }

    best.map(|(_, path)| path)
}
