//! User-facing filenames; episode and revision keys remain independent.
use crate::store::hash;

pub const TEMPLATE: &str = "%(title).70s_%(id)s.%(ext)s";

// Reserve bytes for a language code, a numbered audio part and the final extension.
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

#[cfg(test)]
mod tests {
    use super::*;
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
