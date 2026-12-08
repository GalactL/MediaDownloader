pub mod encoding;
pub mod events;
pub mod progress;
pub mod sanitize;
pub mod temp_files;
pub mod tools;
pub mod validation;

pub use encoding::{
    build_encode_arguments, calculate_encode_plan, calculate_encode_plan_for_clip,
    effective_duration_seconds, EncodePlan, CONTAINER_OVERHEAD_FACTOR,
    DEFAULT_DISCORD_MAX_SIZE_BYTES, DEFAULT_DISCORD_MAX_SIZE_MB, MINIMUM_VIDEO_KBPS,
};
pub use events::{DoctorTool, DoctorTools, Event, ExitCode};
pub use progress::{
    parse_download_progress_line, parse_postprocessor_start, DownloadProgressLine,
    DownloadProgressSmoother,
};
pub use sanitize::sanitize_file_name;
pub use temp_files::{
    cleanup_orphaned_temp_dirs, format_temp_dir_name, is_process_running, try_parse_temp_dir_name,
    TempCleanupResult, TEMP_DIR_PREFIX,
};
pub use tools::{find_tool, resolve_tool, ToolKind, ToolLookupContext, ENV_FFMPEG, ENV_YTDLP};
pub use validation::{
    build_download_section, build_format_selector, build_native_manifest, ensure_output_directory,
    is_native_host_launch, is_resolution, is_supported_browser, is_supported_url, is_youtube_url,
    native_manifest_path, parse_arguments, parse_ffmpeg_duration, summarize_download_failure,
    validate_time_range, Command, HostPlatform, Options, TimeRange,
};
