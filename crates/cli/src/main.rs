use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mediadownloader_core::{
    default_app_data_bin_dir, parse_arguments, Command, Event, ExitCode, Options,
    ToolLookupContext, DEFAULT_DISCORD_MAX_SIZE_MB,
};
use mediadownloader_engine::{Engine, EventSink};
use mediadownloader_installer::{
    install as run_installer, uninstall as run_uninstaller, BrowserOpenStatus, InstallOptions,
};
use mediadownloader_server::{bind_server, resolve_and_load_token, ServerConfig, DEFAULT_PORT};

const ENV_SERVER_PORT: &str = "MEDIADOWNLOADER_PORT";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServeOptions {
    port: u16,
    token_file: Option<PathBuf>,
}

fn parse_serve_arguments(args: &[String], env_port: Option<&str>) -> Result<ServeOptions, String> {
    let mut port = match env_port.map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw) => raw.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| {
            format!("La variable {ENV_SERVER_PORT} doit être un numéro de port valide (1-65535).")
        })?,
        None => DEFAULT_PORT,
    };
    let mut token_file = None;

    let mut index = 1;
    while index < args.len() {
        let name = &args[index];
        if index + 1 >= args.len() {
            return Err(format!("Valeur manquante après {name}"));
        }
        let value = &args[index + 1];
        index += 2;

        match name.as_str() {
            "--port" => {
                port = value
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| {
                        "L'option --port doit être un numéro de port valide (1-65535).".to_string()
                    })?;
            }
            "--token-file" => {
                if value.trim().is_empty() {
                    return Err("Le chemin du fichier de jeton ne peut pas être vide.".to_string());
                }
                token_file = Some(PathBuf::from(value));
            }
            _ => return Err(format!("Option inconnue pour serve : {name}")),
        }
    }

    Ok(ServeOptions { port, token_file })
}

fn run_serve(args: &[String], sink: &mut dyn EventSink) -> ExitCode {
    let env_port = env::var(ENV_SERVER_PORT).ok();
    let serve_opts = match parse_serve_arguments(args, env_port.as_deref()) {
        Ok(opts) => opts,
        Err(message) => {
            sink.emit(Event::Error {
                code: ExitCode::BadArgs.code().to_string(),
                message,
            });
            return ExitCode::BadArgs;
        }
    };

    let resolved = match resolve_and_load_token(serve_opts.token_file) {
        Ok(resolved) => resolved,
        Err(err) => {
            sink.emit(Event::Error {
                code: ExitCode::Failure.code().to_string(),
                message: format!("Impossible d'initialiser le jeton local : {err}"),
            });
            return ExitCode::Failure;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            sink.emit(Event::Error {
                code: ExitCode::Failure.code().to_string(),
                message: format!("Impossible de démarrer le moteur asynchrone : {err}"),
            });
            return ExitCode::Failure;
        }
    };

    let engine = Arc::new(Engine::new(build_tool_lookup_context()));
    let config = ServerConfig::new(serve_opts.port, resolved.token);
    let token_path = resolved.path;

    runtime.block_on(async move {
        let bound = match bind_server(config, engine).await {
            Ok(bound) => bound,
            Err(err) => {
                sink.emit(Event::Error {
                    code: ExitCode::Failure.code().to_string(),
                    message: format!("Impossible d'ouvrir le serveur local sur 127.0.0.1 : {err}"),
                });
                return ExitCode::Failure;
            }
        };

        let addr = bound.local_addr();
        let _ = writeln!(
            io::stderr(),
            "Démon MediaDownloader en écoute sur http://{addr} (jeton : {})",
            token_path.display()
        );

        match bound.serve().await {
            Ok(()) => ExitCode::Ok,
            Err(err) => {
                sink.emit(Event::Error {
                    code: ExitCode::Failure.code().to_string(),
                    message: format!("Erreur du démon HTTP/WebSocket : {err}"),
                });
                ExitCode::Failure
            }
        }
    })
}

/// Emits each protocol [`Event`] as a single JSON line on `stdout` and flushes immediately.
struct StdoutEventSink {
    stdout: io::Stdout,
}

impl StdoutEventSink {
    fn new() -> Self {
        Self {
            stdout: io::stdout(),
        }
    }
}

impl EventSink for StdoutEventSink {
    fn emit(&mut self, event: Event) {
        if let Ok(line) = serde_json::to_string(&event) {
            let mut handle = self.stdout.lock();
            let _ = writeln!(handle, "{line}");
            let _ = handle.flush();
        }
    }
}

/// Normalizes CLI-friendly flags (`--discord`, `--output-dir`, positional `<url>`)
/// into the canonical flag format expected by [`mediadownloader_core::parse_arguments`].
fn normalize_arguments(raw_args: &[String]) -> Vec<String> {
    if raw_args.is_empty() {
        return Vec::new();
    }

    let mut normalized = Vec::with_capacity(raw_args.len() + 2);
    let subcommand = raw_args[0].as_str();
    normalized.push(raw_args[0].clone());

    let expects_url = matches!(
        subcommand.to_ascii_lowercase().as_str(),
        "probe" | "download"
    );
    let mut has_url_flag = raw_args.iter().any(|arg| arg == "--url");
    let mut index = 1;

    while index < raw_args.len() {
        let arg = &raw_args[index];
        match arg.as_str() {
            "--discord" => {
                normalized.push("--max-size-mb".to_string());
                normalized.push(DEFAULT_DISCORD_MAX_SIZE_MB.to_string());
                index += 1;
            }
            "--output-dir" => {
                normalized.push("--output".to_string());
                if let Some(value) = raw_args.get(index + 1) {
                    normalized.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "--overwrite" | "--low-resources" => {
                normalized.push(arg.clone());
                index += 1;
            }
            _ if arg.starts_with("--") => {
                normalized.push(arg.clone());
                if let Some(value) = raw_args.get(index + 1) {
                    normalized.push(value.clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            _ if expects_url && !has_url_flag => {
                normalized.push("--url".to_string());
                normalized.push(arg.clone());
                has_url_flag = true;
                index += 1;
            }
            _ => {
                normalized.push(arg.clone());
                index += 1;
            }
        }
    }

    normalized
}

fn parse_cli_arguments(raw_args: &[String]) -> Result<Options, String> {
    let normalized = normalize_arguments(raw_args);
    parse_arguments(&normalized)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallCliOptions {
    xpi: Option<String>,
    no_browser: bool,
}

fn parse_install_arguments(args: &[String]) -> Result<InstallCliOptions, String> {
    let mut xpi = None;
    let mut no_browser = false;
    let mut index = 1;

    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--no-browser" => {
                no_browser = true;
                index += 1;
            }
            "--xpi" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("Valeur manquante après --xpi".to_string());
                };
                if value.trim().is_empty() {
                    return Err("Le chemin ou l'URL après --xpi ne peut pas être vide.".to_string());
                }
                xpi = Some(value.clone());
                index += 2;
            }
            _ => return Err(format!("Option inconnue pour install : {arg}")),
        }
    }

    Ok(InstallCliOptions { xpi, no_browser })
}

fn parse_uninstall_arguments(args: &[String]) -> Result<(), String> {
    if args.len() > 1 {
        return Err(format!("Option inconnue pour uninstall : {}", args[1]));
    }
    Ok(())
}

fn run_install(args: &[String]) -> ExitCode {
    let cli_opts = match parse_install_arguments(args) {
        Ok(opts) => opts,
        Err(message) => {
            let _ = writeln!(io::stderr(), "Erreur : {message}");
            return ExitCode::BadArgs;
        }
    };

    let options = match InstallOptions::from_current_env(cli_opts.xpi, cli_opts.no_browser) {
        Ok(options) => options,
        Err(err) => {
            let _ = writeln!(io::stderr(), "Erreur d'installation : {err}");
            return ExitCode::Failure;
        }
    };

    let report = match run_installer(&options, &mut |message| {
        let _ = writeln!(io::stdout(), "{message}");
    }) {
        Ok(report) => report,
        Err(err) => {
            let _ = writeln!(io::stderr(), "Échec de l'installation : {err}");
            return ExitCode::Failure;
        }
    };

    let _ = writeln!(
        io::stdout(),
        "Jeton local prêt : {}",
        report.token_path.display()
    );
    let _ = writeln!(
        io::stdout(),
        "Démarrage automatique configuré : {}",
        report.autostart_target
    );
    match report.browser_status {
        BrowserOpenStatus::Opened { target } => {
            let _ = writeln!(io::stdout(), "Extension Firefox ouverte : {target}");
        }
        BrowserOpenStatus::ManualFallback { note, .. } => {
            let _ = writeln!(io::stdout(), "Note : {note}");
        }
        BrowserOpenStatus::SkippedNoBrowser | BrowserOpenStatus::SkippedNotFound => {}
    }
    let _ = writeln!(io::stdout(), "Installation de MediaDownloader terminée.");
    ExitCode::Ok
}

fn run_uninstall(args: &[String]) -> ExitCode {
    if let Err(message) = parse_uninstall_arguments(args) {
        let _ = writeln!(io::stderr(), "Erreur : {message}");
        return ExitCode::BadArgs;
    }

    match run_uninstaller() {
        Ok(report) => {
            if report.autostart_removed {
                let _ = writeln!(
                    io::stdout(),
                    "Démarrage automatique de MediaDownloader supprimé."
                );
            } else {
                let _ = writeln!(
                    io::stdout(),
                    "Aucune entrée de démarrage automatique à supprimer."
                );
            }
            ExitCode::Ok
        }
        Err(err) => {
            let _ = writeln!(io::stderr(), "Échec de la désinstallation : {err}");
            ExitCode::Failure
        }
    }
}

fn build_tool_lookup_context() -> ToolLookupContext {
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from));
    let project_dir = env::current_dir().ok();
    let app_data_bin_dir = default_app_data_bin_dir();
    ToolLookupContext {
        exe_dir,
        project_dir,
        app_data_bin_dir,
    }
}

fn install_cancel_handler(cancel: Arc<AtomicBool>) {
    let _ = ctrlc::set_handler(move || {
        cancel.store(true, Ordering::SeqCst);
    });
}

fn print_help_to_stderr() {
    let help = "\
MediaDownloader — Téléchargeur vidéo/audio (protocole JSON sur stdout)

Utilisation :
  mediadownloader <commande> [options]

Commandes :
  doctor                  Vérifie la disponibilité de yt-dlp, ffmpeg et du runtime JS
  probe <url>             Récupère les métadonnées d'une vidéo
  download <url>          Télécharge (et ré-encode si nécessaire) une vidéo
  update                  Met à jour yt-dlp
  serve                   Démarre le démon local HTTP/WebSocket sur 127.0.0.1
  install                 Installe les dépendances, le jeton local et le démarrage automatique
  uninstall               Supprime le démarrage automatique de MediaDownloader
  help                    Affiche cette aide

Options principales :
  --url <url>             URL de la vidéo (ou argument positionnel pour probe/download)
  --output-dir <dossier>  Dossier de destination (alias : --output)
  --quality <qualité>     Qualité : best ou hauteur (ex. 720, 1080)
  --format <format>       Conteneur : mp4, mkv ou webm
  --title <titre>         Titre personnalisé (max 180 caractères)
  --start-time <sec>      Début de l'extrait en secondes
  --end-time <sec>        Fin de l'extrait en secondes
  --max-size-mb <mo>      Taille maximale cible en Mo (MP4)
  --discord               Préréglage Discord (20 Mo max, MP4)
  --cookies-from-browser  Navigateur pour les cookies (auto, chrome, firefox, ...)
  --overwrite             Écrase le fichier de destination s'il existe
  --low-resources         Réduit l'utilisation CPU/mémoire
  --yt-dlp <chemin>       Chemin explicite vers yt-dlp
  --ffmpeg <chemin>       Chemin explicite vers ffmpeg
  --ffprobe <chemin>      Chemin explicite vers ffprobe
  --port <port>           Port local pour serve (défaut : 48791 ou MEDIADOWNLOADER_PORT)
  --token-file <chemin>   Fichier du jeton d'authentification pour serve
  --xpi <chemin|url>      Fichier .xpi ou URL AMO à ouvrir dans Firefox lors de install
  --no-browser            N'ouvre pas Firefox lors de install
";
    let _ = io::stderr().write_all(help.as_bytes());
}

fn run(raw_args: &[String], sink: &mut dyn EventSink, cancel: &Arc<AtomicBool>) -> ExitCode {
    let options = match parse_cli_arguments(raw_args) {
        Ok(options) => options,
        Err(message) => {
            sink.emit(Event::Error {
                code: ExitCode::BadArgs.code().to_string(),
                message,
            });
            return ExitCode::BadArgs;
        }
    };

    if options.command == Command::Help {
        print_help_to_stderr();
        return ExitCode::Ok;
    }

    let engine = Engine::new(build_tool_lookup_context());
    match options.command {
        Command::Help => ExitCode::Ok,
        Command::Doctor => engine.doctor(&options, sink, cancel),
        Command::Probe => engine.probe(&options, sink, cancel),
        Command::Download => engine.download(&options, sink, cancel),
        Command::Update => engine.update(&options, sink, cancel),
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut sink = StdoutEventSink::new();

    if let Some(cmd) = args.first() {
        if cmd.eq_ignore_ascii_case("serve") {
            let exit_code = run_serve(&args, &mut sink);
            return std::process::ExitCode::from(exit_code);
        }
        if cmd.eq_ignore_ascii_case("install") {
            let exit_code = run_install(&args);
            return std::process::ExitCode::from(exit_code);
        }
        if cmd.eq_ignore_ascii_case("uninstall") {
            let exit_code = run_uninstall(&args);
            return std::process::ExitCode::from(exit_code);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    install_cancel_handler(Arc::clone(&cancel));

    let exit_code = run(&args, &mut sink, &cancel);
    std::process::ExitCode::from(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn discord_preset_sets_20_mb() {
        let opts = parse_cli_arguments(&s(&["download", "https://example.com/v", "--discord"]))
            .expect("discord preset should parse");
        assert_eq!(opts.command, Command::Download);
        assert_eq!(opts.url, "https://example.com/v");
        assert_eq!(opts.max_size_mb, Some(20.0));
    }

    #[test]
    fn output_dir_alias_maps_to_output_directory() {
        let opts = parse_cli_arguments(&s(&[
            "download",
            "https://example.com/v",
            "--output-dir",
            "./videos",
        ]))
        .expect("output-dir should parse");
        assert_eq!(opts.output_directory, Some(PathBuf::from("./videos")));
    }

    #[test]
    fn start_and_end_time_validation() {
        let valid = parse_cli_arguments(&s(&[
            "download",
            "https://example.com/v",
            "--start-time",
            "10",
            "--end-time",
            "25.5",
        ]))
        .expect("valid time range should parse");
        assert_eq!(valid.start_time_seconds, Some(10.0));
        assert_eq!(valid.end_time_seconds, Some(25.5));

        let invalid = parse_cli_arguments(&s(&[
            "download",
            "https://example.com/v",
            "--start-time",
            "30",
            "--end-time",
            "10",
        ]));
        assert!(invalid.is_err());
    }

    #[test]
    fn invalid_args_return_bad_args_exit_code() {
        let mut events = Vec::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let code = run(&s(&["unknown-cmd"]), &mut events, &cancel);
        assert_eq!(code, ExitCode::BadArgs);
        assert_eq!(code.code(), 2);
        assert!(matches!(events.first(), Some(Event::Error { .. })));
    }

    #[test]
    fn serve_arguments_parse_port_env_and_token_file() {
        let default_opts = parse_serve_arguments(&s(&["serve"]), None).unwrap();
        assert_eq!(default_opts.port, DEFAULT_PORT);
        assert_eq!(default_opts.token_file, None);

        let env_opts = parse_serve_arguments(&s(&["serve"]), Some("49000")).unwrap();
        assert_eq!(env_opts.port, 49000);

        let cli_opts = parse_serve_arguments(
            &s(&["serve", "--port", "50123", "--token-file", "/tmp/tok"]),
            Some("49000"),
        )
        .unwrap();
        assert_eq!(cli_opts.port, 50123);
        assert_eq!(cli_opts.token_file, Some(PathBuf::from("/tmp/tok")));

        assert!(parse_serve_arguments(&s(&["serve", "--port", "0"]), None).is_err());
        assert!(parse_serve_arguments(&s(&["serve", "--port", "abc"]), None).is_err());
        assert!(parse_serve_arguments(&s(&["serve", "--unknown", "1"]), None).is_err());
    }

    #[test]
    fn install_and_uninstall_arguments_parse_correctly() {
        let default_install = parse_install_arguments(&s(&["install"])).unwrap();
        assert_eq!(default_install.xpi, None);
        assert!(!default_install.no_browser);

        let full_install = parse_install_arguments(&s(&[
            "install",
            "--xpi",
            "./mediadownloader.xpi",
            "--no-browser",
        ]))
        .unwrap();
        assert_eq!(full_install.xpi.as_deref(), Some("./mediadownloader.xpi"));
        assert!(full_install.no_browser);

        assert!(parse_install_arguments(&s(&["install", "--xpi"])).is_err());
        assert!(parse_install_arguments(&s(&["install", "--unknown"])).is_err());

        assert!(parse_uninstall_arguments(&s(&["uninstall"])).is_ok());
        assert!(parse_uninstall_arguments(&s(&["uninstall", "--extra"])).is_err());
    }
}
