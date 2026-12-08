const MAX_FILENAME_CHARS: usize = 140;
const FALLBACK_FILENAME: &str = "video";

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Sanitizes a filename stem for safe cross-platform filesystem usage (Windows & POSIX).
///
/// - Truncates to at most 140 Unicode scalar values.
/// - Replaces control characters (`< 0x20` or `0x7F`) and reserved characters (`< > : " / \ | ? *`) with `_`.
/// - Trims leading and trailing spaces and dots.
/// - Falls back to `"video"` if empty after cleaning.
/// - Prefixes `_` when the base name (before the first `.`) matches a Windows reserved device name.
#[must_use]
pub fn sanitize_file_name(value: &str) -> String {
    let mut result = String::with_capacity(value.len().min(MAX_FILENAME_CHARS));
    for ch in value.chars().take(MAX_FILENAME_CHARS) {
        let invalid = (ch as u32) < 32
            || ch == '\x7f'
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        result.push(if invalid { '_' } else { ch });
    }

    let trimmed = result.trim_matches(|c| c == ' ' || c == '.');
    let mut cleaned = if trimmed.is_empty() {
        FALLBACK_FILENAME.to_string()
    } else {
        trimmed.to_string()
    };

    let upper = cleaned.to_ascii_uppercase();
    let base = upper.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED_NAMES.contains(&base) {
        cleaned.insert(0, '_');
    }

    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_invalid_windows_and_posix_characters() {
        assert_eq!(sanitize_file_name(" Mon titre: test? "), "Mon titre_ test_");
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e/f\\g|h?i*j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(
            sanitize_file_name("line1\nline2\t\x00end"),
            "line1_line2__end"
        );
    }

    #[test]
    fn trims_dots_and_spaces_and_uses_fallback() {
        assert_eq!(sanitize_file_name("... "), "video");
        assert_eq!(sanitize_file_name(""), "video");
        assert_eq!(sanitize_file_name("  ..hello..  "), "hello");
    }

    #[test]
    fn prefixes_windows_reserved_device_names() {
        assert_eq!(sanitize_file_name("CON"), "_CON");
        assert_eq!(sanitize_file_name("con"), "_con");
        assert_eq!(sanitize_file_name("Prn.txt"), "_Prn.txt");
        assert_eq!(sanitize_file_name("AUX"), "_AUX");
        assert_eq!(sanitize_file_name("NUL"), "_NUL");
        assert_eq!(sanitize_file_name("COM1"), "_COM1");
        assert_eq!(sanitize_file_name("LPT9.mp4"), "_LPT9.mp4");
        assert_eq!(sanitize_file_name("CONSOLE"), "CONSOLE");
    }

    #[test]
    fn truncates_to_140_characters() {
        let long_name = "é".repeat(200);
        let sanitized = sanitize_file_name(&long_name);
        assert_eq!(sanitized.chars().count(), 140);
    }
}
