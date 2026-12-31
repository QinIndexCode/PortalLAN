use std::path::{Component, Path, PathBuf};
use thiserror::Error;

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
    "LPT9",
];

const MAX_RELATIVE_PATH_CHARS: usize = 180;
const MAX_SEGMENT_CHARS: usize = 200;
/// NTFS caps a filename segment at 255 UTF-16 code units; reserve 15 units for collision suffixes.
const MAX_SEGMENT_UTF16_UNITS: usize = 240;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path contains null byte")]
    NullByte,
    #[error("absolute path or drive prefix is forbidden: {0}")]
    AbsolutePath(String),
    #[error("parent traversal (..) is forbidden: {0}")]
    ParentTraversal(String),
    #[error("no valid path segments remain")]
    EmptyAfterSanitize,
}

/// Sanitizes an untrusted relative path received from a peer.
/// Rejects traversal (`..`), absolute/UNC/drive paths, and null bytes.
/// Replaces Windows-illegal characters, neutralizes reserved device names
/// (`CON`, `NUL`, `COM1`...), strips trailing spaces/dots, and bounds lengths.
pub fn sanitize_relative_path(raw: &str) -> Result<PathBuf, PathError> {
    if raw.is_empty() {
        return Err(PathError::Empty);
    }
    if raw.contains('\0') {
        return Err(PathError::NullByte);
    }
    // Reject absolute Unix paths, UNC paths, and Windows drive prefixes (e.g. C:\ or C:foo).
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(PathError::AbsolutePath(raw.to_string()));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathError::AbsolutePath(raw.to_string()));
    }

    let normalized = raw.replace('\\', "/");
    let mut clean_segments: Vec<String> = Vec::new();

    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PathError::ParentTraversal(raw.to_string()));
        }
        let cleaned = sanitize_segment(seg);
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            return Err(PathError::ParentTraversal(raw.to_string()));
        }
        clean_segments.push(cleaned);
    }

    if clean_segments.is_empty() {
        return Err(PathError::EmptyAfterSanitize);
    }

    // Double-check with std::path::Path components.
    let mut out = PathBuf::new();
    for seg in &clean_segments {
        out.push(seg);
    }
    for comp in out.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(PathError::AbsolutePath(raw.to_string())),
        }
    }

    // Bound total relative path length deterministically.
    let joined = clean_segments.join("/");
    if joined.chars().count() > MAX_RELATIVE_PATH_CHARS {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in joined.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let suffix = format!("_{:08x}", (hash & 0xffff_ffff) as u32);
        let file_name = clean_segments.pop().unwrap();
        let (stem, ext) = split_stem_ext(&file_name);
        let max_stem = 40.min(stem.chars().count());
        let short_stem: String = stem.chars().take(max_stem).collect();
        let short_file = format!("{short_stem}{suffix}{ext}");
        let mut shortened = PathBuf::new();
        let mut total = short_file.chars().count();
        for seg in clean_segments {
            let mut truncated: String = seg.chars().take(24).collect();
            while truncated.ends_with('.') || truncated.ends_with(' ') {
                truncated.pop();
            }
            if truncated.is_empty() || truncated == "." || truncated == ".." {
                continue;
            }
            let add = truncated.chars().count() + 1;
            if total + add <= MAX_RELATIVE_PATH_CHARS {
                shortened.push(truncated);
                total += add;
            }
        }
        shortened.push(short_file);
        return Ok(shortened);
    }

    Ok(out)
}

/// Returns true when the first normal path segment targets the reserved `agent-inbox`
/// directory (ASCII case-insensitive, ignoring trailing dots/spaces).
pub fn is_reserved_agent_inbox_segment(path: &Path) -> bool {
    let Some(Component::Normal(first)) = path.components().next() else {
        return false;
    };
    let s = first.to_string_lossy();
    let trimmed = s.trim_end_matches(|c| c == '.' || c == ' ');
    trimmed.eq_ignore_ascii_case("agent-inbox")
}

/// Ensures `candidate` stays strictly within `root` (component-level check, never naive string prefix).
pub fn is_within_root(root: &Path, candidate: &Path) -> bool {
    let mut root_iter = root.components();
    let mut cand_iter = candidate.components();
    loop {
        match (root_iter.next(), cand_iter.next()) {
            (None, Some(_)) => return true,
            (None, None) => return false, // equal to root itself, not a child
            (Some(r), Some(c)) if r == c => continue,
            _ => return false,
        }
    }
}

fn sanitize_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for ch in seg.chars() {
        // Strip Unicode BiDi override/isolate controls that enable extension spoofing in Explorer.
        if matches!(
            ch,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        let forbidden = matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\x00'..='\x1f' | '\x7f'
        );
        if forbidden {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    // Strip trailing dots and spaces (Windows silently strips them otherwise).
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        return "_".to_string();
    }

    // Neutralize Windows reserved device names (including `CON.txt` or `nul.tar.gz`).
    let base_upper = out
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&base_upper.as_str()) {
        out = format!("_{out}");
    }

    if out.chars().count() > MAX_SEGMENT_CHARS || out.encode_utf16().count() > MAX_SEGMENT_UTF16_UNITS
    {
        let (stem, ext) = split_stem_ext(&out);
        let ext_len = ext.chars().count().min(20);
        let keep_ext: String = ext.chars().take(ext_len).collect();
        let keep_ext_utf16 = keep_ext.encode_utf16().count().min(MAX_SEGMENT_UTF16_UNITS);
        let keep_ext_str = truncate_utf16(&keep_ext, keep_ext_utf16);
        let max_stem_chars = MAX_SEGMENT_CHARS.saturating_sub(keep_ext_str.chars().count());
        let max_stem_utf16 = MAX_SEGMENT_UTF16_UNITS.saturating_sub(keep_ext_str.encode_utf16().count());
        let stem_by_chars: String = stem.chars().take(max_stem_chars).collect();
        let keep_stem = truncate_utf16(&stem_by_chars, max_stem_utf16);
        out = format!("{keep_stem}{keep_ext_str}");
        while out.ends_with('.') || out.ends_with(' ') {
            out.pop();
        }
        if out.is_empty() {
            out = "_".to_string();
        }
    }
    out
}

/// Truncates `s` on a UTF-8 char boundary so its UTF-16 encoding does not exceed `max_units`.
pub fn truncate_utf16(s: &str, max_units: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let need = ch.len_utf16();
        if used + need > max_units {
            break;
        }
        used += need;
        end = idx + ch.len_utf8();
    }
    &s[..end]
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && name.len() - idx <= 16 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        assert!(matches!(
            sanitize_relative_path("../secret.txt"),
            Err(PathError::ParentTraversal(_))
        ));
        assert!(matches!(
            sanitize_relative_path("a/../../b"),
            Err(PathError::ParentTraversal(_))
        ));
        assert!(matches!(
            sanitize_relative_path("a\\..\\b"),
            Err(PathError::ParentTraversal(_))
        ));
        assert!(matches!(
            sanitize_relative_path("/etc/passwd"),
            Err(PathError::AbsolutePath(_))
        ));
        assert!(matches!(
            sanitize_relative_path("\\\\server\\share\\file"),
            Err(PathError::AbsolutePath(_))
        ));
        assert!(matches!(
            sanitize_relative_path("C:\\Windows\\System32"),
            Err(PathError::AbsolutePath(_))
        ));
        assert!(matches!(
            sanitize_relative_path("D:relative.txt"),
            Err(PathError::AbsolutePath(_))
        ));
        assert!(matches!(
            sanitize_relative_path("foo\0bar.txt"),
            Err(PathError::NullByte)
        ));
    }

    #[test]
    fn neutralizes_windows_reserved_and_illegal_chars() {
        assert_eq!(sanitize_relative_path("CON").unwrap(), PathBuf::from("_CON"));
        assert_eq!(
            sanitize_relative_path("dir/nul.txt").unwrap(),
            PathBuf::from("dir").join("_nul.txt")
        );
        assert_eq!(
            sanitize_relative_path("COM1.log").unwrap(),
            PathBuf::from("_COM1.log")
        );
        assert_eq!(
            sanitize_relative_path("ab:c*d?e<f>g|h \"i\" . ").unwrap(),
            PathBuf::from("ab_c_d_e_f_g_h _i_")
        );
        assert!(matches!(
            sanitize_relative_path("a:b*c.txt"),
            Err(PathError::AbsolutePath(_))
        ));
        assert_eq!(
            sanitize_relative_path("照片/旅行 原图.jpg").unwrap(),
            PathBuf::from("照片").join("旅行 原图.jpg")
        );
    }

    #[test]
    fn truncates_overlong_paths() {
        let deep = (0..15).map(|i| format!("segment_{i}_abcdef")).collect::<Vec<_>>().join("/")
            + "/very_long_filename_here.bin";
        assert!(deep.len() > MAX_RELATIVE_PATH_CHARS);
        let safe = sanitize_relative_path(&deep).unwrap();
        assert!(safe.to_string_lossy().chars().count() <= MAX_RELATIVE_PATH_CHARS + 16);
    }

    #[test]
    fn root_containment_is_component_based() {
        assert!(!is_within_root(Path::new("C:\\Docs"), Path::new("C:\\DocsSecret\\a.txt")));
        assert!(is_within_root(Path::new("C:\\Docs"), Path::new("C:\\Docs\\a.txt")));
        assert!(!is_within_root(Path::new("C:\\Docs"), Path::new("C:\\Docs")));
    }

    #[test]
    fn enforces_utf16_limit_bidi_and_console_reserved_names() {
        assert_eq!(sanitize_relative_path("CONIN$").unwrap(), PathBuf::from("_CONIN$"));
        assert_eq!(sanitize_relative_path("CONOUT$.txt").unwrap(), PathBuf::from("_CONOUT$.txt"));

        let spoof = "report\u{202E}fdp.exe";
        let cleaned = sanitize_relative_path(spoof).unwrap();
        assert!(!cleaned.to_string_lossy().contains('\u{202E}'));
        assert_eq!(cleaned, PathBuf::from("reportfdp.exe"));

        // 150 emoji = 150 chars but 300 UTF-16 code units -> must clamp to <= 240 UTF-16 units.
        let emojis = format!("{}.png", "😀".repeat(150));
        let safe_emoji = sanitize_relative_path(&emojis).unwrap();
        let seg = safe_emoji.to_string_lossy();
        assert!(seg.encode_utf16().count() <= MAX_SEGMENT_UTF16_UNITS);
        assert!(seg.ends_with(".png"));
    }

    #[test]
    fn truncated_segments_strip_trailing_dots_and_spaces_and_detect_agent_inbox() {
        let long_dot = format!(
            "{}/{}/{}/{}/{}/{}/{}/{}/file.txt",
            "aaaaaaaaaaaaaaaaaaaaaaa..txt",
            "bbbbbbbbbbbbbbbbbbbbbbb .txt",
            "cccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddd",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "ffffffffffffffffffffffffffff",
            "gggggggggggggggggggggggggggg",
            "hhhhhhhhhhhhhhhhhhhhhhhhhhhh",
        );
        let cleaned = sanitize_relative_path(&long_dot).unwrap();
        for comp in cleaned.components() {
            let s = comp.as_os_str().to_string_lossy();
            assert!(!s.ends_with('.') && !s.ends_with(' '), "bad segment: {s:?}");
        }
        assert!(is_reserved_agent_inbox_segment(Path::new("agent-inbox/a.txt")));
        assert!(is_reserved_agent_inbox_segment(Path::new("AGENT-INBOX/a.txt")));
        assert!(is_reserved_agent_inbox_segment(Path::new("Agent-Inbox")));
        assert!(!is_reserved_agent_inbox_segment(Path::new("my-agent-inbox/a.txt")));
    }
}
