//! Titles, years, seasons and episodes from file and folder names.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "wmv", "webm", "ts", "m2ts", "mts", "mpg", "mpeg", "flv",
    "ogv", "3gp", "vob", "divx",
];
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Release-name noise that marks the end of a title.
static JUNK: LazyLock<Regex> = LazyLock::new(|| {
    let words = [
        "2160p",
        "1080p",
        "1080i",
        "720p",
        "576p",
        "480p",
        "4k",
        "uhd",
        "hdr10?",
        "dv",
        "dolby[ .]?vision",
        "bluray",
        "blu-ray",
        "bdrip",
        "brrip",
        "webrip",
        "web-?dl",
        "web",
        "hdtv",
        "dvdrip",
        "dvd",
        "hdrip",
        "remux",
        "x264",
        "x265",
        r"h\.?264",
        r"h\.?265",
        "hevc",
        "avc",
        "xvid",
        "divx",
        "av1",
        "10bit",
        "aac",
        "ac3",
        "dts",
        r"ddp?5\.1",
        "atmos",
        "truehd",
        "flac",
        "proper",
        "repack",
        "extended",
        "unrated",
        "remastered",
        "imax",
        "multi",
        "subbed",
        "dubbed",
    ];
    re(&format!(r"(?i)\b({})\b", words.join("|")))
});

#[derive(Debug, Clone, PartialEq)]
pub struct MovieInfo {
    pub title: String,
    pub year: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeInfo {
    pub series: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub episode_title: Option<String>,
    pub year: Option<i64>,
}

/// "The.Matrix.1999.1080p" becomes "The Matrix 1999 1080p".
fn despace(s: &str) -> String {
    static DOTS: LazyLock<Regex> = LazyLock::new(|| re(r"[._]+"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
    let s = DOTS.replace_all(s, " ");
    SPACES.replace_all(&s, " ").trim().to_string()
}

/// Removes bracketed release-group tags like "[YTS.MX]" and trailing junk,
/// keeping "(1999)".
fn strip_noise(s: &str) -> String {
    static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\[((?:19|20)[0-9]{2})\]"));
    static SQUARE: LazyLock<Regex> = LazyLock::new(|| re(r"\[[^\]]*\]"));
    static CURLY: LazyLock<Regex> = LazyLock::new(|| re(r"\{[^}]*\}"));
    static TAIL: LazyLock<Regex> = LazyLock::new(|| re(r"[-–\s]+$"));
    let out = YEAR.replace_all(s, "($1)");
    let out = SQUARE.replace_all(&out, " ");
    let mut out = CURLY.replace_all(&out, " ").into_owned();
    if let Some(junk) = JUNK.find(&out)
        && junk.start() > 0
    {
        out.truncate(junk.start());
    }
    despace(&TAIL.replace(&out, ""))
}

pub fn clean_title(s: &str) -> String {
    static END: LazyLock<Regex> = LazyLock::new(|| re(r"\s*[-–:]\s*$"));
    static START: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*[-–:]\s*"));
    let s = despace(s);
    let s = END.replace(&s, "");
    START.replace(&s, "").trim().to_string()
}

pub fn parse_movie_name(name: &str) -> MovieInfo {
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?:^|[\s(\[])((?:19|20)[0-9]{2})(?:[\s)\]]|$)"));
    static OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"[(\[]\s*$"));
    static PARENS: LazyLock<Regex> = LazyLock::new(|| re(r"[()]"));
    let base = strip_noise(&despace(strip_ext(name)));
    // The last plausible year that isn't the very start of the title
    // ("2001 A Space Odyssey 1968"). Matches may overlap.
    let mut last = None;
    let mut at = 0;
    while let Some(caps) = YEAR.captures_at(&base, at) {
        let whole = caps.get(0).unwrap();
        if whole.start() > 0 {
            last = Some((whole.start(), caps[1].parse::<i64>().ok()));
        }
        at = whole.start()
            + base[whole.start()..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        if at > base.len() {
            break;
        }
    }
    if let Some((start, year)) = last {
        let title = clean_title(&OPEN.replace(&base[..start], ""));
        if !title.is_empty() {
            return MovieInfo { title, year };
        }
    }
    let title = clean_title(&PARENS.replace_all(&base, " "));
    MovieInfo {
        title: if title.is_empty() {
            strip_ext(name).to_string()
        } else {
            title
        },
        year: None,
    }
}

fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

pub fn parse_episode_name(name: &str) -> EpisodeInfo {
    static SQUARE: LazyLock<Regex> = LazyLock::new(|| re(r"\[[^\]]*\]"));
    static PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            // S01E02, S01E02E03, S01 E02
            re(r"(?i)\bS([0-9]{1,3})\s?E([0-9]{1,4})(?:\s?-?\s?E?[0-9]{1,4})*\b"),
            // 1x02
            re(r"(?i)\b([0-9]{1,2})x([0-9]{1,3})\b"),
            re(r"(?i)\bSeason\s?([0-9]{1,3})\s?Episode\s?([0-9]{1,4})\b"),
        ]
    });
    static YEAR_END: LazyLock<Regex> = LazyLock::new(|| re(r"\(?((?:19|20)[0-9]{2})\)?\s*$"));
    static EPISODE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\b(?:Episode|Ep|E)\s?([0-9]{1,4})\b"));
    static LEAD: LazyLock<Regex> = LazyLock::new(|| re(r"^([0-9]{1,3})(?:\s*[-.]\s*|\s+|$)(.*)$"));

    let base = despace(&SQUARE.replace_all(strip_ext(name), " "));
    for pattern in PATTERNS.iter() {
        let Some(caps) = pattern.captures(&base) else {
            continue;
        };
        let whole = caps.get(0).unwrap();
        let before = strip_noise(&base[..whole.start()]);
        let after = strip_noise(&base[whole.end()..]);
        let year = YEAR_END.captures(&before);
        let series = match &year {
            Some(y) => clean_title(&before[..y.get(0).unwrap().start()]),
            None => clean_title(&before),
        };
        return EpisodeInfo {
            series: non_empty(series),
            season: caps[1].parse().ok(),
            episode: caps[2].parse().ok(),
            episode_title: non_empty(clean_title(&after)),
            year: year.and_then(|y| y[1].parse().ok()),
        };
    }
    // "Episode 5", "E05", "Ep 5" with no season.
    if let Some(caps) = EPISODE.captures(&base) {
        let whole = caps.get(0).unwrap();
        return EpisodeInfo {
            series: non_empty(clean_title(&strip_noise(&base[..whole.start()]))),
            season: None,
            episode: caps[1].parse().ok(),
            episode_title: non_empty(clean_title(&strip_noise(&base[whole.end()..]))),
            year: None,
        };
    }
    // "05 - Title" or "05.mkv"
    if let Some(caps) = LEAD.captures(&base) {
        return EpisodeInfo {
            series: None,
            season: None,
            episode: caps[1].parse().ok(),
            episode_title: non_empty(clean_title(&strip_noise(&caps[2]))),
            year: None,
        };
    }
    EpisodeInfo {
        series: None,
        season: None,
        episode: None,
        episode_title: non_empty(clean_title(&strip_noise(&base))),
        year: None,
    }
}

/// "Season 02", "S2", "Series 3" or "Specials" to a season number.
pub fn parse_season_folder(name: &str) -> Option<i64> {
    static SPECIALS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^specials?$"));
    static SEASON: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)^(?:season|series|staffel|saison|temporada|s)\s*([0-9]{1,3})\b"));
    let name = name.trim();
    if SPECIALS.is_match(name) {
        return Some(0);
    }
    SEASON.captures(name).and_then(|c| c[1].parse().ok())
}

/// Sort key: lowercase, without a leading article, with numbers padded so
/// "Part 10" sorts after "Part 9".
pub fn sort_title(title: &str) -> String {
    static ARTICLE: LazyLock<Regex> = LazyLock::new(|| re(r"^(the|a|an)\s+"));
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| re(r"[0-9]+"));
    let lower = title.to_lowercase();
    let lower = ARTICLE.replace(&lower, "");
    DIGITS
        .replace_all(&lower, |c: &regex::Captures| format!("{:0>6}", &c[0]))
        .trim()
        .to_string()
}

/// The name without its extension. A leading dot doesn't start one.
pub fn strip_ext(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// The lowercase extension, without the dot.
pub fn extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The language and forced flag from "Movie.en.srt" or "Movie.eng.forced.srt".
pub fn subtitle_language(video_base: &str, sub_file: &str) -> (Option<String>, bool) {
    let stem = strip_ext(sub_file);
    let rest = stem
        .get(video_base.len()..)
        .unwrap_or_default()
        .trim_start_matches(['.', '_', ' ', '-']);
    let parts: Vec<String> = rest
        .split(['.', '_', ' ', '-'])
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase)
        .collect();
    let forced = parts.iter().any(|p| p == "forced");
    let lang = parts.into_iter().find(|p| {
        (2..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_lowercase()) && p != "sdh"
    });
    (lang, forced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movie_names() {
        for (file, title, year) in [
            ("The Matrix (1999).mkv", "The Matrix", Some(1999)),
            (
                "The.Matrix.1999.1080p.BluRay.x264-GROUP.mkv",
                "The Matrix",
                Some(1999),
            ),
            (
                "Blade Runner 2049 (2017).mp4",
                "Blade Runner 2049",
                Some(2017),
            ),
            (
                "2001 A Space Odyssey 1968.mkv",
                "2001 A Space Odyssey",
                Some(1968),
            ),
            ("Colony [2015].mkv", "Colony", Some(2015)),
            ("[YTS.MX] Heat (1995) [1080p].mp4", "Heat", Some(1995)),
            ("Some_Home_Video.avi", "Some Home Video", None),
            ("Arrival.2016.2160p.UHD.HDR10.mkv", "Arrival", Some(2016)),
        ] {
            let parsed = parse_movie_name(file);
            assert_eq!(
                parsed,
                MovieInfo {
                    title: title.into(),
                    year
                },
                "{file}"
            );
        }
    }

    #[test]
    fn episode_names() {
        assert_eq!(
            parse_episode_name("Severance.S01E03.In.Perpetuity.1080p.WEB.mkv"),
            EpisodeInfo {
                series: Some("Severance".into()),
                season: Some(1),
                episode: Some(3),
                episode_title: Some("In Perpetuity".into()),
                year: None,
            }
        );
        assert_eq!(
            parse_episode_name("Doctor Who (2005) - S02E10 - Love & Monsters.mkv"),
            EpisodeInfo {
                series: Some("Doctor Who".into()),
                season: Some(2),
                episode: Some(10),
                episode_title: Some("Love & Monsters".into()),
                year: Some(2005),
            }
        );
        let x = parse_episode_name("show 3x07.mkv");
        assert_eq!((x.season, x.episode), (Some(3), Some(7)));
        let multi = parse_episode_name("Show.S01E01E02.mkv");
        assert_eq!((multi.episode, multi.episode_title), (Some(1), None));
        let lead = parse_episode_name("05 - The Return.mp4");
        assert_eq!(lead.episode, Some(5));
        assert_eq!(lead.episode_title.as_deref(), Some("The Return"));
        assert_eq!(parse_episode_name("Episode 12.mkv").episode, Some(12));
    }

    #[test]
    fn season_folders() {
        assert_eq!(parse_season_folder("Season 02"), Some(2));
        assert_eq!(parse_season_folder("S3"), Some(3));
        assert_eq!(parse_season_folder("Specials"), Some(0));
        assert_eq!(parse_season_folder("Extras"), None);
    }

    #[test]
    fn sort_titles() {
        let mut titles = ["The Zoo", "Part 10", "An Apple", "Part 9"];
        titles.sort_by_key(|t| sort_title(t));
        assert_eq!(titles, ["An Apple", "Part 9", "Part 10", "The Zoo"]);
    }

    #[test]
    fn subtitle_languages() {
        assert_eq!(
            subtitle_language("Movie", "Movie.en.srt"),
            (Some("en".into()), false)
        );
        assert_eq!(
            subtitle_language("Movie", "Movie.eng.forced.srt"),
            (Some("eng".into()), true)
        );
        assert_eq!(subtitle_language("Movie", "Movie.srt"), (None, false));
    }
}
