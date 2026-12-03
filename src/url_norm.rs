use anyhow::{Context, Result, ensure};
use std::sync::OnceLock;
use url::Url;
use url_sanitize_core::{Catalog, SanitizeResult, Sanitizer, SanitizerOptions};

/// Offline rule catalog compiled once by `url-sanitize-core`.
///
/// Covers tracking-redirect unwrapping and unmistakable analytics/share tracking
/// parameters while preserving meaningful resource query parameters (such as
/// `?id=`, `?episode=`, `?v=`, Apple Podcasts `?i=`, and Bilibili `?p=`).
const RULES_JSON: &str = r#"{
  "version": "1",
  "generatedAt": "2026-12-03T00:00:00Z",
  "sources": [{ "name": "custom" }],
  "rules": [
    {
      "kind": "unwrap-redirect",
      "source": "custom",
      "provider": "youtube-redirect",
      "urlPattern": "^https?://(?:www\\.|m\\.)?youtube\\.com/redirect(?:[/?#]|$)",
      "pattern": "[?&]q=([^&#]+)",
      "captureGroup": 1
    },
    {
      "kind": "unwrap-redirect",
      "source": "custom",
      "provider": "google-redirect",
      "urlPattern": "^https?://(?:www\\.)?google\\.[a-z.]+/url(?:[/?#]|$)",
      "pattern": "[?&](?:url|q)=([^&#]+)",
      "captureGroup": 1
    },
    {
      "kind": "unwrap-redirect",
      "source": "custom",
      "provider": "facebook-redirect",
      "urlPattern": "^https?://l(?:m)?\\.facebook\\.com/l\\.php(?:[/?#]|$)",
      "pattern": "[?&]u=([^&#]+)",
      "captureGroup": 1
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "global",
      "paramPattern": "utm_.*|fbclid|fb_action_ids|fb_action_types|fb_source|fb_ref|gclid|gclsrc|dclid|gbraid|wbraid|msclkid|twclid|yclid|ttclid|li_fat_id|epik|mc_cid|mc_eid|_ga|_gl|_gac|_hsenc|_hsmi|hsa_.*|mkt_tok|pk_(?:campaign|kwd|keyword|source|medium|content|cid)|mtm_(?:campaign|kwd|keyword|source|medium|content|cid|group|placement)|ref_src|ref_url|si|igshid|igsh"
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "youtube",
      "urlPattern": "^https?://(?:(?:www|m|music)\\.)?(?:youtube(?:-nocookie)?\\.com|youtu\\.be)(?:[/:?#]|$)",
      "paramPattern": "si|t|start|end|feature|pp|ab_channel|app|kw|cbrd|ucbcb|embeds_referring_euri|source_ve_path"
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "twitter",
      "urlPattern": "^https?://(?:(?:www|mobile)\\.)?(?:x\\.com|twitter\\.com)(?:[/:?#]|$)|^https?://(?:fxtwitter|vxtwitter|fixupx|fixvx)\\.com(?:[/:?#]|$)",
      "paramPattern": "s|t|cxt|cn|ref_src|ref_url"
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "bilibili",
      "urlPattern": "^https?://(?:(?:www|m)\\.)?bilibili\\.com(?:[/:?#]|$)",
      "paramPattern": "vd_source|spm_id_from|from_spmid|share_.*|buvid|is_story_h5|mid|plat_id|up_id|bbid|ts"
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "spotify",
      "urlPattern": "^https?://open\\.spotify\\.com(?:[/:?#]|$)",
      "paramPattern": "si|nd|dl_branch|context|pt"
    },
    {
      "kind": "strip-param",
      "source": "custom",
      "provider": "apple-podcasts",
      "urlPattern": "^https?://podcasts\\.apple\\.com(?:[/:?#]|$)",
      "paramPattern": "uo|itscg|itsct|at|ct|ls|mt|app"
    }
  ]
}"#;

static SANITIZER: OnceLock<Sanitizer> = OnceLock::new();

fn sanitizer() -> &'static Sanitizer {
    SANITIZER.get_or_init(|| {
        let catalog =
            Catalog::from_json(RULES_JSON).expect("embedded URL sanitizer catalog is valid JSON");
        catalog.compile(SanitizerOptions {
            strip_referral_marketing: true,
            unwrap_redirects: Some(true),
            domain_blocking: false,
        })
    })
}

/// Result of offline URL canonicalization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalUrl {
    /// Deterministic canonical URL used as the local cache index key.
    pub canonical: String,
    /// Cleaned HTTP(S) URL passed to `yt-dlp` on a cache miss.
    pub fetch: String,
    /// Deterministic `episodes/<key>` ID when platform media identity is known offline.
    pub known_episode_key: Option<String>,
}

/// Returns true if `raw` begins with an `http://` or `https://` scheme (ignoring
/// surrounding whitespace and ASCII case).
pub fn looks_like_http_url(raw: &str) -> bool {
    let bytes = raw.trim().as_bytes();
    bytes
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
        || bytes
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
}

/// Returns true if `raw` carries userinfo credentials (including bare `@` in the authority).
pub fn has_userinfo(raw: &str) -> bool {
    let trimmed = raw.trim();
    let before_query = trimmed.split(['?', '#']).next().unwrap_or("");
    if before_query
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .is_some_and(|authority| authority.contains('@'))
    {
        return true;
    }
    Url::parse(trimmed).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

fn validate_http_url(url: &Url) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| !h.is_empty()),
        "expected a HTTP(S) episode URL"
    );
    Ok(())
}

fn is_valid_youtube_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn extract_youtube_id(url: &Url) -> Option<String> {
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let candidate: Option<String> = match host {
        "youtu.be" | "www.youtu.be" => match segs.as_slice() {
            [seg] if seg.eq_ignore_ascii_case("watch") => url
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned()),
            [id] => Some((*id).to_owned()),
            _ => None,
        },
        "youtube.com"
        | "www.youtube.com"
        | "m.youtube.com"
        | "music.youtube.com"
        | "youtube-nocookie.com"
        | "www.youtube-nocookie.com" => match segs.as_slice() {
            [seg] if seg.eq_ignore_ascii_case("watch") => url
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned()),
            [kind, id]
                if kind.eq_ignore_ascii_case("shorts")
                    || kind.eq_ignore_ascii_case("live")
                    || kind.eq_ignore_ascii_case("embed")
                    || kind.eq_ignore_ascii_case("v") =>
            {
                Some((*id).to_owned())
            }
            _ => None,
        },
        _ => None,
    };
    candidate.filter(|id| is_valid_youtube_id(id))
}

#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
pub(crate) fn direct_platform_episode(url: &Url) -> bool {
    extract_youtube_id(url).is_some_and(|id| id.len() == 11)
        || extract_twitter_status(url).is_some()
}

fn is_valid_twitter_suffix(rest: &[&str]) -> bool {
    match rest {
        [] => true,
        [only] => only.eq_ignore_ascii_case("analytics"),
        [kind, index] => {
            (kind.eq_ignore_ascii_case("video") || kind.eq_ignore_ascii_case("photo"))
                && !index.is_empty()
                && index.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

fn is_valid_twitter_handle(handle: &str) -> bool {
    !handle.is_empty()
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn extract_twitter_status(url: &Url) -> Option<(Option<String>, String)> {
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if !matches!(
        host,
        "x.com"
            | "www.x.com"
            | "mobile.x.com"
            | "twitter.com"
            | "www.twitter.com"
            | "mobile.twitter.com"
            | "fxtwitter.com"
            | "vxtwitter.com"
            | "fixupx.com"
            | "fixvx.com"
    ) {
        return None;
    }
    let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let (user, digits, rest): (Option<&str>, &str, &[&str]) = match segs.as_slice() {
        [i, web, kind, id, rest @ ..]
            if i.eq_ignore_ascii_case("i")
                && web.eq_ignore_ascii_case("web")
                && (kind.eq_ignore_ascii_case("status")
                    || kind.eq_ignore_ascii_case("statuses")) =>
        {
            (None, *id, rest)
        }
        [i, kind, id, rest @ ..]
            if i.eq_ignore_ascii_case("i")
                && (kind.eq_ignore_ascii_case("status")
                    || kind.eq_ignore_ascii_case("statuses")) =>
        {
            (None, *id, rest)
        }
        [user, kind, id, rest @ ..]
            if !user.eq_ignore_ascii_case("i")
                && is_valid_twitter_handle(user)
                && (kind.eq_ignore_ascii_case("status")
                    || kind.eq_ignore_ascii_case("statuses")) =>
        {
            (Some(*user), *id, rest)
        }
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !is_valid_twitter_suffix(rest) {
        return None;
    }
    Some((user.map(str::to_owned), digits.to_owned()))
}

/// Deterministically clean and canonicalize an episode URL offline.
pub fn canonicalize_url(raw: &str) -> Result<CanonicalUrl> {
    let trimmed = raw.trim();
    let initial = Url::parse(trimmed).context("expected a HTTP(S) episode URL")?;
    validate_http_url(&initial)?;

    let sanitized = match sanitizer().sanitize(initial.as_str()) {
        SanitizeResult::Unchanged { url }
        | SanitizeResult::Cleaned { url, .. }
        | SanitizeResult::Redirected { url, .. } => url,
        SanitizeResult::Blocked { .. } => initial.to_string(),
    };

    let mut parsed = Url::parse(&sanitized).context("expected a HTTP(S) episode URL")?;
    validate_http_url(&parsed)?;
    parsed.set_fragment(None);
    if parsed.query() == Some("") {
        parsed.set_query(None);
    }

    if let Some(id) = extract_youtube_id(&parsed) {
        let canonical = format!("https://www.youtube.com/watch?v={id}");
        return Ok(CanonicalUrl {
            fetch: canonical.clone(),
            canonical,
            known_episode_key: Some(crate::media::episode_key("Youtube", &id)),
        });
    }

    if let Some((user, digits)) = extract_twitter_status(&parsed) {
        let canonical = format!("https://x.com/i/status/{digits}");
        let fetch = match user {
            Some(handle) => format!("https://x.com/{handle}/status/{digits}"),
            None => canonical.clone(),
        };
        return Ok(CanonicalUrl {
            canonical,
            fetch,
            known_episode_key: Some(crate::media::episode_key("Twitter", &digits)),
        });
    }

    let fetch = parsed.to_string();
    let mut canonical_url = parsed;
    let mut pairs: Vec<(String, String)> = canonical_url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        canonical_url.set_query(None);
    } else {
        pairs.sort();
        canonical_url.query_pairs_mut().clear().extend_pairs(pairs);
    }

    Ok(CanonicalUrl {
        canonical: canonical_url.to_string(),
        fetch,
        known_episode_key: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_parses_cleanly() -> Result<()> {
        let catalog = Catalog::from_json(RULES_JSON)?;
        assert_eq!(catalog.rules.len(), 9);
        Ok(())
    }

    #[test]
    fn youtube_variants_canonicalize_identically() -> Result<()> {
        let expected = "https://www.youtube.com/watch?v=5iSl7R6DtaE";
        let variants = [
            "https://www.youtube.com/watch?v=5iSl7R6DtaE",
            "  https://m.youtube.com/watch?v=5iSl7R6DtaE&si=abc123&t=42s#chapter  ",
            "HTTPS://WWW.YOUTUBE.COM:443/watch?v=5iSl7R6DtaE&utm_source=share&fbclid=xyz",
            "http://youtube.com:80/watch?v=5iSl7R6DtaE&list=PL123&index=2&feature=shared",
            "https://music.youtube.com/watch?v=5iSl7R6DtaE&si=music_share",
            "https://youtu.be/5iSl7R6DtaE?si=short_share&t=1m30s#top",
            "https://youtu.be/5iSl7R6DtaE/?feature=shared",
            "https://www.youtube.com/shorts/5iSl7R6DtaE?feature=share",
            "https://m.youtube.com/live/5iSl7R6DtaE?si=live_share",
            "https://www.youtube-nocookie.com/embed/5iSl7R6DtaE?start=12",
            "https://youtube.com/v/5iSl7R6DtaE?pp=ygU",
            "https://www.youtube.com/redirect?event=video_description&q=https%3A%2F%2Fyoutu.be%2F5iSl7R6DtaE%3Fsi%3Dabc%26utm_source%3Dshare",
        ];
        for raw in variants {
            let norm = canonicalize_url(raw)?;
            assert_eq!(norm.canonical, expected, "canonical mismatch for {raw}");
            assert_eq!(norm.fetch, expected, "fetch mismatch for {raw}");
            assert_eq!(
                norm.known_episode_key.as_deref(),
                Some("Youtube-5iSl7R6DtaE-be30ee9e0051"),
                "known_episode_key mismatch for {raw}"
            );
            assert_eq!(canonicalize_url(&norm.canonical)?, norm);
        }
        Ok(())
    }

    #[test]
    fn youtube_non_video_urls_are_not_misclassified() -> Result<()> {
        let channel = canonicalize_url("https://www.youtube.com/@channel?si=abc")?;
        assert_eq!(channel.canonical, "https://www.youtube.com/@channel");

        let playlist = canonicalize_url("https://www.youtube.com/playlist?list=PL123&si=abc")?;
        assert_eq!(
            playlist.canonical,
            "https://www.youtube.com/playlist?list=PL123"
        );

        let empty_v = canonicalize_url("https://www.youtube.com/watch?v=")?;
        assert_eq!(empty_v.canonical, "https://www.youtube.com/watch?v=");
        Ok(())
    }

    #[test]
    fn twitter_and_x_variants_canonicalize_identically() -> Result<()> {
        let expected_canonical = "https://x.com/i/status/2122788506519134377";
        let with_user = [
            "https://x.com/miriberkeley/status/2122788506519134377",
            "https://www.x.com/miriberkeley/status/2122788506519134377?s=20&t=abc#reply",
            "https://mobile.x.com/miriberkeley/status/2122788506519134377/analytics",
            "https://twitter.com/miriberkeley/status/2122788506519134377?s=20&t=xyz&ref_src=twsrc",
            "https://www.twitter.com/miriberkeley/statuses/2122788506519134377/video/1?s=46",
            "https://mobile.twitter.com/miriberkeley/status/2122788506519134377/photo/1",
            "https://fxtwitter.com/miriberkeley/status/2122788506519134377?s=20",
            "https://vxtwitter.com/miriberkeley/status/2122788506519134377",
            "https://fixupx.com/miriberkeley/status/2122788506519134377",
            "https://fixvx.com/miriberkeley/status/2122788506519134377",
        ];
        for raw in with_user {
            let norm = canonicalize_url(raw)?;
            assert_eq!(norm.canonical, expected_canonical, "canonical for {raw}");
            assert_eq!(
                norm.fetch, "https://x.com/miriberkeley/status/2122788506519134377",
                "fetch for {raw}"
            );
            assert_eq!(
                norm.known_episode_key,
                Some(crate::media::episode_key("Twitter", "2122788506519134377")),
                "known_episode_key for {raw}"
            );
            assert_eq!(canonicalize_url(&norm.fetch)?.canonical, expected_canonical);
        }

        for raw in [
            "https://x.com/i/status/2122788506519134377?s=20&t=xyz",
            "https://twitter.com/i/web/status/2122788506519134377/video/1",
        ] {
            let norm = canonicalize_url(raw)?;
            assert_eq!(norm.canonical, expected_canonical, "canonical for {raw}");
            assert_eq!(norm.fetch, expected_canonical, "fetch for {raw}");
            assert_eq!(
                norm.known_episode_key,
                Some(crate::media::episode_key("Twitter", "2122788506519134377"))
            );
        }

        // Verify exact parity with a known cached Twitter episode key.
        let known_tw =
            canonicalize_url("https://twitter.com/miriberkeley/status/2122788000832585728?s=20")?;
        assert_eq!(
            known_tw.known_episode_key.as_deref(),
            Some("Twitter-2122788000832585728-5078b92febdb")
        );
        Ok(())
    }

    #[test]
    fn generic_urls_strip_trackers_sort_query_and_preserve_resource_params() -> Result<()> {
        let a = canonicalize_url(
            "HTTPS://Example.ORG:443/podcast?b=2&utm_source=rss&a=1&fbclid=fb1&gclid=g1&si=s1&ref_src=tw&ref_url=https%3A%2F%2Fx.com#t=30",
        )?;
        let b =
            canonicalize_url("https://example.org/podcast?a=1&b=2&utm%5Fmedium=email&mc_cid=m1")?;
        assert_eq!(a.canonical, "https://example.org/podcast?a=1&b=2");
        assert_eq!(b.canonical, a.canonical);
        assert_eq!(a.fetch, "https://example.org/podcast?b=2&a=1");
        assert_eq!(a.known_episode_key, None);
        assert_eq!(canonicalize_url(&a.fetch)?.canonical, a.canonical);

        let distinct = canonicalize_url("https://example.org/podcast?id=42&episode=7")?;
        let other = canonicalize_url("https://example.org/podcast?id=42&episode=8")?;
        assert_ne!(distinct.canonical, other.canonical);

        // Redirect unwrapping for generic targets.
        let unwrapped = canonicalize_url(
            "https://www.google.com/url?url=https%3A%2F%2Fexample.org%2Fep%3Fid%3D42%26utm_source%3Dgoogle",
        )?;
        assert_eq!(unwrapped.canonical, "https://example.org/ep?id=42");

        // Apple Podcasts keeps ?i=<episode_id> while stripping tracking params.
        let apple = canonicalize_url(
            "https://podcasts.apple.com/us/podcast/show/id123456?i=1000654321&uo=4&itscg=30200",
        )?;
        assert_eq!(
            apple.canonical,
            "https://podcasts.apple.com/us/podcast/show/id123456?i=1000654321"
        );

        // Bilibili keeps ?p=2 while stripping share trackers.
        let bili = canonicalize_url(
            "https://www.bilibili.com/video/BV1xx411c7mD?p=2&vd_source=abc&spm_id_from=333.999",
        )?;
        assert_eq!(
            bili.canonical,
            "https://www.bilibili.com/video/BV1xx411c7mD?p=2"
        );

        // Non-default port is preserved; default HTTP port 80 is dropped.
        assert_eq!(
            canonicalize_url("http://example.org:80/ep")?.canonical,
            "http://example.org/ep"
        );
        assert_eq!(
            canonicalize_url("https://example.org:8443/ep")?.canonical,
            "https://example.org:8443/ep"
        );
        Ok(())
    }

    #[test]
    fn rejects_non_http_and_detects_userinfo_safely() -> Result<()> {
        for bad in [
            "",
            "   ",
            "ftp://example.org/a",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            assert!(canonicalize_url(bad).is_err(), "expected error for {bad}");
        }

        assert!(has_userinfo("https://user:pass@example.org/ep"));
        assert!(has_userinfo("https://user@example.org/ep"));
        assert!(has_userinfo("https://@example.org/ep"));
        assert!(!has_userinfo("https://medium.com/@author/post"));
        assert!(!has_userinfo("https://example.org/ep?email=a@b.com"));

        // Credentials remain visible on canonical/fetch so public_source still omits them.
        let priv_yt = canonicalize_url("https://user:pass@www.youtube.com/watch?v=5iSl7R6DtaE")?;
        assert!(has_userinfo(&priv_yt.canonical));
        assert!(has_userinfo(&priv_yt.fetch));

        assert!(looks_like_http_url("https://example.org/p"));
        assert!(looks_like_http_url("  HTTP://EXAMPLE.ORG/p "));
        assert!(!looks_like_http_url("resume"));
        assert!(!looks_like_http_url("中文标题"));
        Ok(())
    }
}
