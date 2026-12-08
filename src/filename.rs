//! User-facing filenames; episode and revision keys remain independent.
use crate::store::hash;

pub const TEMPLATE: &str = "%(title).70s_%(id)s.%(ext)s";

// Leave room for original audio part numbers and extensions.
const MAX_STEM: usize = 220;

fn prefix(value: &str, bytes: usize) -> &str {
    let mut end = bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

pub fn component(value: &str) -> String {
    let safe: String = value
        .chars()
        .map(|c| match c {
            '/' => '⧸',
            '\\' => '⧹',
            ':' => '：',
            '"' => '＂',
            '?' => '？',
            '|' => '｜',
            '*' => '＊',
            '<' => '＜',
            '>' => '＞',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let safe = safe.trim().trim_start_matches('.').trim();
    if safe.is_empty() {
        return "untitled".into();
    }
    if safe.len() > MAX_STEM {
        return format!(
            "{}-{}",
            prefix(safe, MAX_STEM - 13),
            &hash(value.as_bytes())[..12]
        );
    }
    safe.to_owned()
}

pub fn stem(title: &str, id: &str) -> String {
    let title = component(&title.chars().take(70).collect::<String>());
    let mut id = component(id);
    if id.len() > 100 {
        id = format!("{}-{}", prefix(&id, 86), &hash(id.as_bytes())[..12]);
    }
    format!("{}_{}", prefix(&title, MAX_STEM - id.len() - 1), id)
}

/// Move the translator from the stored edition label to the end of the export name.
pub fn translation_suffix(label: &str, part: &str, extension: &str) -> String {
    if let Some((language, edition)) = label.split_once('.')
        && let Some(details) = edition.strip_prefix("hymt-")
    {
        if let Some((version, details)) = details.strip_prefix('v').and_then(|v| v.split_once('-'))
        {
            return format!(".{language}.{details}{part}.hymt-v{version}{extension}");
        }
        return format!(".{language}.{details}{part}.hymt{extension}");
    }
    format!(".{label}{part}{extension}")
}

/// Append a complete edition suffix without cutting its language, variant or extension.
pub fn translated(stem: &str, suffix: &str) -> String {
    // Keep UTF-8 components under the common 255-byte filesystem limit.
    let room = 240 - suffix.len();
    if stem.len() <= room {
        return format!("{stem}{suffix}");
    }
    let head = prefix(stem, room - 13);
    format!("{head}-{}{suffix}", &hash(stem.as_bytes())[..12])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translated_names_preserve_edition_and_part_under_the_byte_limit() {
        let suffix = translation_suffix(
            "zh.hymt-v0.1.0-r1-t2-0123456789ab.audio-123456789abc.swapped",
            ".part001-of-003",
            ".mp3",
        );
        assert_eq!(
            suffix,
            ".zh.r1-t2-0123456789ab.audio-123456789abc.swapped.part001-of-003.hymt-v0.1.0.mp3"
        );
        let long = "🦀".repeat(55);
        let first = translated(&format!("{long}a"), &suffix);
        assert!(first.len() <= 240 && first.ends_with(&suffix));
        assert_ne!(first, translated(&format!("{long}b"), &suffix));
    }

    #[test]
    fn bounded_titles_keep_the_platform_id_and_one_path_component() {
        assert_eq!(stem("A/B: C?", "id/1"), "A⧸B： C？_id⧸1");
        assert_eq!(
            stem(&"語".repeat(80), "vid"),
            format!("{}_vid", "語".repeat(70))
        );
        let long = stem(&"🦀".repeat(70), "動画");
        assert!(long.len() <= MAX_STEM && long.ends_with("_動画"));
        assert_eq!(component("../a\nb"), "⧸a b");
    }
}
