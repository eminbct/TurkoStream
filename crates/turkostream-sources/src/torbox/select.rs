//! Which file of a torrent is the film or the episode.

use super::types::{File, TorBoxError};
use crate::{media_id, MediaIdentity};

const VIDEO: &[&str] = &["mkv", "mp4", "m4v", "mov", "avi", "webm", "ts", "m2ts", "mts", "wmv", "mpg", "mpeg", "flv", "ogv", "3gp", "divx", "vob"];
/// Never a video, whatever MIME type the server gives.
const NOT_VIDEO: &[&str] = &[
    "nfo", "txt", "srt", "ass", "ssa", "sub", "idx", "sup", "vtt", "jpg", "jpeg", "png", "gif", "zip", "rar", "7z", "par2", "sfv", "md5", "mp3", "aac", "ac3", "dts", "flac", "mka", "exe",
    "url", "lnk", "html", "iso",
];
const EXTRA_FOLDERS: &[&str] = &[
    "sample", "samples", "extra", "extras", "bonus", "featurette", "featurettes", "behind the scenes", "deleted scenes", "interviews", "scenes", "shorts", "trailer", "trailers", "ncop", "nced",
    "creditless", "special features", "örnek",
];
const EXTRA_ENDINGS: &[&str] = &["trailer", "teaser", "featurette", "interview", "behindthescenes", "deleted", "ncop", "nced", "extras", "bonus"];
/// Above this a lone file called "sample" is a film with that title.
const FILM: u64 = 300 << 20;

/// What to look for in a torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Want {
    pub season: Option<u32>,
    pub episode: Option<u32>,
    /// The file name the addon gave with the stream.
    pub filename: Option<String>,
    /// The addon's `fileIdx`: the place in the torrent. TorBox numbers files
    /// itself, so this is a hint that a file's own name can overrule.
    pub file_idx: Option<u32>,
}

impl Want {
    #[must_use]
    pub fn of(identity: &MediaIdentity, file_idx: Option<u32>) -> Self {
        Self { season: identity.season, episode: identity.episode, filename: identity.release_filename.clone(), file_idx }
    }
}

/// Picks the file to play. Subtitles, notes, samples and extras are out before
/// anything is compared.
///
/// # Errors
/// `NoVideo`, or `NoEpisode` when the torrent holds other episodes only: a
/// wrong episode is never played in place of the right one.
pub fn choose<'a>(files: &'a [File], want: &Want) -> Result<&'a File, TorBoxError> {
    let mut videos = videos(files);
    if videos.is_empty() {
        return Err(TorBoxError::NoVideo);
    }
    if let Some(name) = want.filename.as_deref().map(|n| base(n).to_lowercase()) {
        let same: Vec<&File> = videos.iter().copied().filter(|f| base(&f.name).to_lowercase() == name).collect();
        match same[..] {
            [] => {}
            [one] => return Ok(one),
            // The same name in several folders.
            _ => videos = same,
        }
    }
    let hinted = want.file_idx.and_then(|i| videos.iter().copied().find(|f| f.id == u64::from(i)));
    let Some(episode) = want.episode else {
        return hinted.or_else(|| largest(&videos)).ok_or(TorBoxError::NoVideo);
    };

    let numbered: Vec<(&File, Numbers)> = videos.iter().map(|f| (*f, numbers(&f.name))).collect();
    let seasons_known = numbered.iter().any(|(_, n)| n.season.is_some());
    let mut hits: Vec<&(&File, Numbers)> = numbered
        .iter()
        .filter(|(_, n)| {
            let season = match (want.season, n.season) {
                (Some(want), Some(has)) => want == has,
                // Only a pack that never says its season is taken at its word.
                (Some(_), None) => !seasons_known,
                (None, _) => true,
            };
            season && n.episodes.is_some_and(|(first, last)| (first..=last).contains(&episode))
        })
        .collect();
    if hits.is_empty() {
        // A file that names no episode can still be the one: the addon points
        // at it, or there is nothing else.
        let unnamed = |f: &File| numbered.iter().any(|(g, n)| g.id == f.id && n.episodes.is_none());
        let only = (videos.len() == 1).then(|| videos[0]);
        return hinted.or(only).filter(|f| unnamed(f)).ok_or(TorBoxError::NoEpisode);
    }
    // A single episode before a joined one, which would start at another.
    let span = |n: &Numbers| n.episodes.map_or(0, |(first, last)| last - first);
    let least = hits.iter().map(|(_, n)| span(n)).min().unwrap_or(0);
    hits.retain(|(_, n)| span(n) == least);
    let hits: Vec<&File> = hits.into_iter().map(|(f, _)| *f).collect();
    hinted.filter(|h| hits.iter().any(|f| f.id == h.id)).or_else(|| largest(&hits)).ok_or(TorBoxError::NoEpisode)
}

/// The first of the largest files.
fn largest<'a>(files: &[&'a File]) -> Option<&'a File> {
    files.iter().copied().reduce(|a, b| if b.size > a.size { b } else { a })
}

/// The films and episodes among `files`: no samples, extras or notes.
#[must_use]
pub fn videos(files: &[File]) -> Vec<&File> {
    let all: Vec<&File> = files.iter().filter(|f| is_video(f)).collect();
    let real: Vec<&File> = all.iter().copied().filter(|f| !is_sample(&f.name)).collect();
    let main: Vec<&File> = real.iter().copied().filter(|f| !is_extra(&f.name)).collect();
    // A title can itself be "Extras" or "The Sample".
    match (&main[..], &real[..], &all[..]) {
        ([_, ..], ..) => main,
        ([], [_, ..], _) => real,
        ([], [], [one]) if one.size >= FILM => all,
        _ => Vec::new(),
    }
}

fn is_video(f: &File) -> bool {
    let ext = base(&f.name).rsplit_once('.').map(|(_, e)| e.trim().to_lowercase()).unwrap_or_default();
    VIDEO.contains(&ext.as_str()) || (f.mime.as_deref().is_some_and(|m| m.starts_with("video/")) && !NOT_VIDEO.contains(&ext.as_str()))
}

fn is_sample(path: &str) -> bool {
    folders(path).any(|d| matches!(d.as_str(), "sample" | "samples")) || words(stem(path)).any(|w| w == "sample")
}

fn is_extra(path: &str) -> bool {
    folders(path).any(|d| EXTRA_FOLDERS.contains(&d.as_str())) || words(stem(path)).last().is_some_and(|w| EXTRA_ENDINGS.contains(&w.as_str()))
}

fn base(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn stem(path: &str) -> &str {
    let base = base(path);
    base.rsplit_once('.').map_or(base, |(s, _)| s)
}

/// Folder names, innermost first, lower case.
fn folders(path: &str) -> impl Iterator<Item = String> + '_ {
    path.rsplit(['/', '\\']).skip(1).map(|d| d.trim().to_lowercase())
}

fn words(s: &str) -> impl DoubleEndedIterator<Item = String> + '_ {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase)
}

/// What a file's name and folders say about its place in a series.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Numbers {
    season: Option<u32>,
    /// First and last; the same for a single episode.
    episodes: Option<(u32, u32)>,
}

fn numbers(path: &str) -> Numbers {
    let stem = stem(path).to_lowercase();
    if let Some((season, first, last)) = coded(&stem) {
        return Numbers { season: Some(season), episodes: Some((first, last)) };
    }
    // "Season 1 Episode 2", "1. Sezon 2. Bölüm", "E02". That reader wants
    // words with spaces and keeps the dot of an ordinal.
    let small = |n: i64| u32::try_from(n).ok();
    // `1x02` was read above; to that reader `1920x1080` would be one too.
    let (season, episode) = media_id::episode_numbers(&stem.replace('.', ". ").replace(['_', 'x'], " "));
    // A title is never read for a season, so one word stands in front.
    let folder = |d: String| media_id::parse_title(&format!("x {}", d.replace(['.', '_'], " "))).season;
    let season = season.or_else(|| folders(path).find_map(folder)).and_then(small);
    Numbers { season, episodes: episode.and_then(small).map(|e| (e, e)) }
}

/// Season and (first) episode a file's path states, for showing a library.
pub fn episode_of(path: &str) -> (Option<i64>, Option<i64>) {
    let n = numbers(path);
    (n.season.map(i64::from), n.episodes.map(|(first, _)| i64::from(first)))
}

/// `s01e02`, `s01.e02`, `s01e01e02`, `s01e01-e02`, `s01e01-02`, `1x02`.
fn coded(s: &str) -> Option<(u32, u32, u32)> {
    let b = s.as_bytes();
    let edge = |i: usize| i == 0 || !b[i - 1].is_ascii_alphanumeric();
    (0..b.len()).filter(|&i| edge(i)).find_map(|i| {
        if b[i] == b's' {
            let (season, at) = digits(b, i + 1, 4)?;
            let at = skip(b, at);
            let (first, mut at) = digits(b, (b.get(at) == Some(&b'e')).then_some(at + 1)?, 4)?;
            let width = at;
            let mut last = first;
            loop {
                let dash = usize::from(b.get(at) == Some(&b'-'));
                let marked = b.get(at + dash) == Some(&b'e');
                if dash == 0 && !marked {
                    break;
                }
                let Some((n, end)) = digits(b, at + dash + usize::from(marked), 4) else { break };
                // Without an `e` it may be a resolution or a title's number.
                let plain = !marked && (end - at - dash != digits_before(b, width) || b.get(end).is_some_and(u8::is_ascii_alphanumeric));
                if n <= last || plain {
                    break;
                }
                (last, at) = (n, end);
            }
            return Some((season, first, last));
        }
        let (season, at) = digits(b, i, 2)?;
        let (episode, end) = digits(b, (b.get(at) == Some(&b'x')).then_some(at + 1)?, 3)?;
        (end - at > 2 && !b.get(end).is_some_and(u8::is_ascii_alphanumeric)).then_some((season, episode, episode))
    })
}

/// A number of at most `max` digits at `at`, and where it ends.
fn digits(b: &[u8], at: usize, max: usize) -> Option<(u32, usize)> {
    let len = b.get(at..)?.iter().take_while(|c| c.is_ascii_digit()).count();
    if len == 0 || len > max {
        return None;
    }
    Some((std::str::from_utf8(&b[at..at + len]).ok()?.parse().ok()?, at + len))
}

/// How many digits end at `end`.
fn digits_before(b: &[u8], end: usize) -> usize {
    b[..end].iter().rev().take_while(|c| c.is_ascii_digit()).count()
}

/// Past at most one separator run between season and episode.
fn skip(b: &[u8], at: usize) -> usize {
    at + b[at..].iter().take_while(|c| matches!(c, b' ' | b'.' | b'_' | b'-')).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: u64, name: &str, mb: u64) -> File {
        let mime = match name.rsplit('.').next().unwrap() {
            "mkv" => "video/x-matroska",
            "srt" => "application/x-subrip",
            _ => "text/plain",
        };
        File { id, name: name.into(), size: mb << 20, mime: Some(mime.into()), video_hash: None }
    }

    fn episode(season: u32, episode: u32) -> Want {
        Want { season: Some(season), episode: Some(episode), ..Want::default() }
    }

    fn pick(files: &[File], want: &Want) -> Result<u64, TorBoxError> {
        choose(files, want).map(|f| f.id)
    }

    /// A season pack as they come: samples, notes and subtitles named after
    /// the episodes, some of them listed first and larger than they should be.
    fn pack() -> Vec<File> {
        vec![
            file(0, "Show.S01.1080p.WEB/Show.S01E02.1080p.WEB.nfo", 9000),
            file(1, "Show.S01.1080p.WEB/Show.S01E02.1080p.WEB.txt", 9000),
            file(2, "Show.S01.1080p.WEB/Subs/Show.S01E02.1080p.WEB.tr.srt", 9000),
            file(3, "Show.S01.1080p.WEB/Sample/Show.S01E02.1080p.WEB.mkv", 9000),
            file(4, "Show.S01.1080p.WEB/sample-show.s01e02.mkv", 9000),
            file(5, "Show.S01.1080p.WEB/Show.S01E02.1080p.WEB.sample.mkv", 9000),
            file(6, "Show.S01.1080p.WEB/Featurettes/Show.S01E02.Making.Of.mkv", 9000),
            file(7, "Show.S01.1080p.WEB/Show.S01E01.1080p.WEB.mkv", 3000),
            file(8, "Show.S01.1080p.WEB/Show.S01E02.1080p.WEB.mkv", 2000),
            file(9, "Show.S01.1080p.WEB/Show.S01E12.1080p.WEB.mkv", 4000),
        ]
    }

    #[test]
    fn a_season_pack_without_a_file_index_gives_the_right_episode() {
        assert_eq!(pick(&pack(), &episode(1, 2)), Ok(8));
        assert_eq!(pick(&pack(), &episode(1, 1)), Ok(7));
        assert_eq!(pick(&pack(), &episode(1, 12)), Ok(9));
    }

    #[test]
    fn a_missing_episode_is_an_error_and_not_another_one() {
        for want in [episode(1, 3), episode(2, 2), episode(1, 0)] {
            assert_eq!(pick(&pack(), &want), Err(TorBoxError::NoEpisode));
        }
        // The index cannot overrule what the file says about itself.
        assert_eq!(pick(&pack(), &Want { file_idx: Some(9), ..episode(1, 3) }), Err(TorBoxError::NoEpisode));
        assert_eq!(pick(&[file(0, "Show.S01E01.mkv", 900)], &episode(1, 2)), Err(TorBoxError::NoEpisode));
    }

    #[test]
    fn only_samples_and_notes_are_no_video() {
        assert_eq!(pick(&pack()[..6], &episode(1, 2)), Err(TorBoxError::NoVideo));
        assert_eq!(pick(&[], &Want::default()), Err(TorBoxError::NoVideo));
        assert_eq!(pick(&[file(0, "film.sample.mkv", 60)], &Want::default()), Err(TorBoxError::NoVideo));
        // The server's MIME type does not turn a note into a video.
        let mut nfo = file(0, "Show.S01E02.nfo", 1);
        nfo.mime = Some("video/mp4".into());
        assert_eq!(pick(&[nfo], &episode(1, 2)), Err(TorBoxError::NoVideo));
    }

    #[test]
    fn of_several_matches_the_largest_single_episode_wins() {
        let files = [file(0, "S01E02.720p.mkv", 700), file(1, "S01E02.2160p.mkv", 7000), file(2, "S01E02.1080p.mkv", 2000), file(3, "S01E01E02.mkv", 9000)];
        assert_eq!(pick(&files, &episode(1, 2)), Ok(1));
        assert_eq!(pick(&files, &Want { file_idx: Some(2), ..episode(1, 2) }), Ok(2));
        assert_eq!(pick(&files, &episode(1, 1)), Ok(3));
    }

    #[test]
    fn the_file_name_from_the_addon_comes_first() {
        let want = Want { filename: Some("show.s01e01.1080p.web.MKV".into()), file_idx: Some(9), ..episode(1, 2) };
        assert_eq!(pick(&pack(), &want), Ok(7));
        // One name in two seasons: the numbers decide.
        let files = [file(0, "Season 1/02.mkv", 900), file(1, "Season 2/02.mkv", 500), file(2, "Season 2/E02.mkv", 400)];
        assert_eq!(pick(&files, &Want { filename: Some("02.mkv".into()), file_idx: Some(1), ..episode(2, 2) }), Ok(1));
        // A name that points at a note is no name.
        assert_eq!(pick(&pack(), &Want { filename: Some("Show.S01E02.1080p.WEB.nfo".into()), ..episode(1, 2) }), Ok(8));
    }

    #[test]
    fn an_index_helps_when_names_say_nothing() {
        let files = [file(0, "Show - 01.mkv", 900), file(1, "Show - 02.mkv", 800), file(2, "Show - 03.mkv", 990)];
        assert_eq!(pick(&files, &Want { file_idx: Some(1), ..episode(1, 2) }), Ok(1));
        assert_eq!(pick(&files, &episode(1, 2)), Err(TorBoxError::NoEpisode));
        assert_eq!(pick(&[file(4, "abc.mkv", 900), file(5, "abc.nfo", 0)], &episode(1, 2)), Ok(4));
    }

    #[test]
    fn a_film_is_the_largest_video() {
        let files = [file(0, "Film.2020/Film.nfo", 0), file(1, "Film.2020/Extras/Making of.mkv", 20000), file(2, "Film.2020/Film.2020.mkv", 9000), file(3, "Film.2020/Film-trailer.mkv", 9999)];
        assert_eq!(pick(&files, &Want::default()), Ok(2));
        // An index on something that is no film is ignored.
        assert_eq!(pick(&files, &Want { file_idx: Some(0), ..Want::default() }), Ok(2));
        // In a collection it is the only clue.
        let films = [file(0, "One.2001.mkv", 9000), file(1, "Two.2003.mkv", 7000)];
        assert_eq!(pick(&films, &Want { file_idx: Some(1), ..Want::default() }), Ok(1));
        // Titles that look like extras.
        assert_eq!(pick(&[file(0, "The.Sample.2019.mkv", 4000)], &Want::default()), Ok(0));
        assert_eq!(pick(&[file(0, "Extras/Extras.S01E01.mkv", 400), file(1, "Extras/Extras.S01E02.mkv", 300)], &episode(1, 2)), Ok(1));
        assert_eq!(pick(&[file(0, "Interview with the Vampire 1994.mkv", 4000), file(1, "sample.mkv", 40)], &Want::default()), Ok(0));
    }

    #[test]
    fn names_are_read_in_every_common_form() {
        let n = |season, first, last| Numbers { season, episodes: Some((first, last)) };
        for (name, want) in [
            ("Show.S01E02.1080p.mkv", n(Some(1), 2, 2)),
            ("show_s01_e02_x264.mkv", n(Some(1), 2, 2)),
            ("Show S1 E2.mkv", n(Some(1), 2, 2)),
            ("Show - s01e02 - 10 Things.mkv", n(Some(1), 2, 2)),
            ("Show.S01E01E02.mkv", n(Some(1), 1, 2)),
            ("Show.S01E01-E03.mkv", n(Some(1), 1, 3)),
            ("Show.S01E01-02.mkv", n(Some(1), 1, 2)),
            ("Show.S01E05-720p.mkv", n(Some(1), 5, 5)),
            ("Show.S01E05-1080.mkv", n(Some(1), 5, 5)),
            ("Show.1x02.1920x1080.mkv", n(Some(1), 2, 2)),
            ("Show.2024.S02E1001.mkv", n(Some(2), 1001, 1001)),
            ("Dizi 1. Sezon 2. Bölüm.mkv", n(Some(1), 2, 2)),
            ("Dizi.1.Sezon.2.Bölüm.1080p.mkv", n(Some(1), 2, 2)),
            ("Show.Season.1.Episode.2.1080p.mkv", n(Some(1), 2, 2)),
            ("Show/Season 3/Episode 4.mkv", n(Some(3), 4, 4)),
            ("Show/S03/E04.mkv", n(Some(3), 4, 4)),
            ("Show.S04.1080p/Bölüm 5.mkv", n(Some(4), 5, 5)),
            ("Dizi/2. Sezon/Bölüm 5.mkv", n(Some(2), 5, 5)),
            ("Film.1920x1080.mkv", Numbers::default()),
            ("Film.2020.1080p.x264-GRP.mkv", Numbers::default()),
        ] {
            assert_eq!(numbers(name), want, "{name}");
        }
    }

    #[test]
    fn a_pack_that_never_says_its_season_is_trusted() {
        let files = [file(0, "Episode 1.mkv", 900), file(1, "Episode 2.mkv", 800)];
        assert_eq!(pick(&files, &episode(3, 2)), Ok(1));
    }
}
