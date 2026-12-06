//! Optional IMDb / Rotten Tomatoes rating for films and trailers, looked up on
//! OMDb. Off unless the user turns it on and enters their own OMDb key; only the
//! film's title and year are sent, and answers are cached on this computer.
use crate::api::http;
use crate::store;
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What to look up: the film's title as a viewer would say it, and its year if the video title gives one.
#[derive(Clone, Debug, PartialEq)]
pub struct FilmQuery {
    pub title: String,
    pub year: Option<u16>,
    /// a trailer or teaser, which is for a new film (a full movie can be any age)
    pub trailer: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rating {
    /// e.g. "8.5"
    pub imdb: Option<String>,
    /// e.g. "93%"
    pub rotten_tomatoes: Option<String>,
    pub imdb_id: String,
    /// the title OMDb matched, so a wrong match is visible
    pub title: String,
    pub year: String,
    // what the hover card shows
    /// e.g. "1,234,567"
    #[serde(default)]
    pub votes: Option<String>,
    /// e.g. "88"
    #[serde(default)]
    pub metascore: Option<String>,
    /// e.g. "180 min"
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub director: Option<String>,
    #[serde(default)]
    pub actors: Option<String>,
    #[serde(default)]
    pub plot: Option<String>,
    /// e.g. "PG-13"
    #[serde(default)]
    pub rated: Option<String>,
    #[serde(default)]
    pub awards: Option<String>,
}

impl Rating {
    pub fn imdb_url(&self) -> String {
        format!("https://www.imdb.com/title/{}/", self.imdb_id)
    }
}

/// Words that make a video a film or trailer. Anything else (reviews, reactions) gets no lookup.
const FILM_WORDS: [&str; 6] = ["trailer", "teaser", "movie", "full film", "मूवी", "फिल्म"];

/// A video that isn't a trailer counts as a film only if it runs longer than this.
pub const MIN_FILM_SECS: u64 = 40 * 60;

/// Videos about a film rather than the film or its trailer.
const NOT_A_FILM: [&str; 9] = ["trailers", "movies", "reaction", "reacts", "review", "breakdown", "explained", "analysis", "ranked"];

/// What follows the film's title in "Dune Official Trailer"; the title ends where the first one starts,
/// unless "Trailer Park Boys" shows it is part of the title (see `AFTER_END`).
const TITLE_ENDS: [&str; 4] = [" trailer", " teaser", " full movie", " full film"];

/// These end the title wherever they are, even with the cast listed after them
/// ("Above the Below Official Trailer (2026) Idris Elba").
const SURE_ENDS: [&str; 6] = [" official trailer", " official teaser", " final trailer", " new trailer", " teaser trailer", " main trailer"];

/// Words that can follow one of those without being part of a title ("Trailer 2", "Trailer HD"),
/// unlike "Trailer Park Boys".
const AFTER_END: [&str; 12] = ["hd", "4k", "official", "trailer", "teaser", "new", "final", "hindi", "tamil", "telugu", "english", "movie"];

/// Words a trailer title adds in front of "trailer": "Main", "Official Hindi", ...
const BEFORE_END: [&str; 14] = [
    "official", "main", "final", "new", "hindi", "tamil", "telugu", "english", "international", "theatrical", "hd", "4k", "teaser", "red-band",
];

/// Where the film's own title ends in `ascii` (lower case, with a space in front), or its length.
fn title_end(ascii: &str) -> usize {
    let mut end = ascii.len();
    for marker in SURE_ENDS {
        if let Some(at) = ascii.find(marker) {
            end = end.min(at);
        }
    }
    for marker in TITLE_ENDS {
        let mut from = 0;
        while let Some(i) = ascii[from..].find(marker) {
            let at = from + i;
            let rest = ascii[at + marker.len()..].trim_start();
            let first = rest.split(|c: char| !c.is_alphanumeric() && c != '-').next().unwrap_or("");
            // "Trailer 2", "Trailer #2" and "Trailer HD" end the title; "Trailer Park Boys" doesn't
            let ends = rest.is_empty() || rest.starts_with(|c: char| !c.is_alphabetic()) || AFTER_END.contains(&first);
            if ends {
                end = end.min(at);
                break;
            }
            from = at + marker.len();
        }
    }
    end
}

/// Where a full movie's own title ends: "Devdas Full Movie in 8K", "Baghban Superhit Hindi Movie".
const MOVIE_NOISE: [&str; 8] = [" full ", " superhit", " blockbuster", " hindi ", " movie", " 4k", " 8k", " hd"];

/// What separates the title from the cast and the rest in a full movie's video title.
const MOVIE_SPLITS: [&str; 6] = [" - ", " – ", " — ", " । ", " I ", " • "];

/// The film in the title of a full-movie video: the first part, up to the words that describe the upload.
fn movie_title(plain: &str) -> Option<String> {
    for part in plain.split(['|', '•']) {
        let mut seg = part.trim();
        for split in MOVIE_SPLITS {
            if let Some(i) = seg.find(split) {
                seg = &seg[..i];
            }
        }
        let padded = format!(" {}", seg.trim());
        let ascii = padded.to_ascii_lowercase();
        // a noise word at the very start belongs to the title ("Full Metal Jacket")
        let end = MOVIE_NOISE.iter().filter_map(|m| ascii[1..].find(m).map(|i| i + 1)).min().unwrap_or(padded.len());
        let title = padded[..end].trim().trim_end_matches(['-', '–', '—', ':', ',']).trim();
        // "Full Movie | Devdas": the first part says nothing about which film
        let only_noise = title.split_whitespace().all(|w| MOVIE_NOISE.iter().any(|n| n.trim() == w.to_lowercase()));
        if !only_noise && (2..=80).contains(&title.chars().count()) {
            return Some(title.to_string());
        }
    }
    None
}

/// The film's title in one part of a trailer's video title, if that part has one.
fn trailer_part_title(part: &str) -> Option<String> {
    let padded = format!(" {}", part.trim());
    // to_ascii_lowercase keeps every byte offset, so the cut lands on a character boundary
    let ascii = padded.to_ascii_lowercase();
    let mut title = padded[..title_end(&ascii)].trim();
    // "Batman – Main" and "Kalki - Official Hindi" lose what is left of "Main Trailer" and "Official Hindi Trailer"
    loop {
        let before = title;
        title = title.trim_end_matches(['-', '–', '—', ':', ',']).trim_end();
        let (head, last) = title.rsplit_once(' ').unwrap_or(("", title));
        if BEFORE_END.contains(&last.to_lowercase().as_str()) || last.starts_with('#') || last == "I" {
            title = head.trim_end();
        }
        if title == before {
            break;
        }
    }
    (2..=80).contains(&title.chars().count()).then(|| title.to_string())
}

/// Reads a film's title and year out of a video title such as
/// "Dune: Part Two | Official Trailer (2024)". None when the video isn't a trailer or film.
/// A video that isn't a trailer must run longer than 40 minutes (`duration_secs`; None if not known yet).
pub fn film_query(video_title: &str, duration_secs: Option<u64>) -> Option<FilmQuery> {
    let lower = video_title.to_lowercase();
    if !FILM_WORDS.iter().any(|w| lower.contains(w)) || NOT_A_FILM.iter().any(|w| lower.contains(w)) {
        return None;
    }
    let trailer = lower.contains("trailer") || lower.contains("teaser");
    if !trailer && duration_secs.is_some_and(|d| d < MIN_FILM_SECS) {
        return None;
    }
    // drop (...) and [...], keeping a year found in one of them
    let mut year = None;
    let mut plain = String::new();
    let mut group = String::new();
    let mut depth = 0u32;
    for c in video_title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Ok(y) = group.trim().parse::<u16>()
                        && (1900..=2100).contains(&y)
                    {
                        year.get_or_insert(y);
                    }
                    group.clear();
                    plain.push(' ');
                }
            }
            _ if depth > 0 => group.push(c),
            _ => plain.push(c),
        }
    }
    let plain = plain.replace(" :", ":");
    if !trailer {
        return Some(FilmQuery { title: movie_title(&plain)?, year, trailer });
    }
    // "Official Trailer | Dune" and "Dune | Official Trailer" both give "Dune"; some uploaders write the bar as " I "
    let bars = plain.split(['|', '•']);
    let capital_i = plain.split(['|', '•']).flat_map(|p| p.split(" I ")).collect::<Vec<_>>();
    for part in bars.chain(capital_i.into_iter()) {
        if let Some(title) = trailer_part_title(part) {
            return Some(FilmQuery { title, year, trailer });
        }
    }
    None
}

/// What OMDb said about one lookup.
#[derive(Debug, PartialEq)]
enum Answer {
    Found(Rating),
    /// OMDb lists the film but has no score for it yet (not released)
    Unrated,
    /// OMDb knows no such title
    NotFound,
}

/// Letters and digits only, in lower case, without a leading "the": "Dune: Part Two" and "Dune Part Two" match.
fn plain_title(t: &str) -> String {
    let t: String = t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    t.strip_prefix("the").map(str::to_string).filter(|r| !r.is_empty()).unwrap_or(t)
}

/// `asked` is the title that was looked up. OMDb matches loosely when given a year and may answer with a
/// different film ("Oppenheimer" 2025 gives "Spionagefall Robert Oppenheimer"), which counts as not found.
fn parse_answer(status: u16, v: &Value, asked: &str) -> Result<Answer> {
    let ok = v.get("Response").and_then(Value::as_str) == Some("True");
    if !ok {
        let error = v.get("Error").and_then(Value::as_str).unwrap_or("");
        // "Movie not found!" and "Series not found!"; a bad key or the daily
        // limit says something else and must not be remembered
        if status < 400 && error.to_lowercase().contains("not found") {
            return Ok(Answer::NotFound);
        }
        bail!("OMDb: {}", if error.is_empty() { format!("HTTP {status}") } else { error.to_string() });
    }
    if v.get("Title").and_then(Value::as_str).is_some_and(|got| plain_title(got) != plain_title(asked)) {
        return Ok(Answer::NotFound);
    }
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && *s != "N/A");
    let rotten = v
        .get("Ratings")
        .and_then(Value::as_array)
        .and_then(|r| r.iter().find(|r| r.get("Source").and_then(Value::as_str) == Some("Rotten Tomatoes")))
        .and_then(|r| r.get("Value").and_then(Value::as_str))
        .map(str::to_string);
    let imdb = text("imdbRating").map(str::to_string);
    if imdb.is_none() && rotten.is_none() {
        return Ok(Answer::Unrated);
    }
    let own = |k: &str| text(k).map(str::to_string);
    Ok(Answer::Found(Rating {
        imdb,
        rotten_tomatoes: rotten,
        imdb_id: text("imdbID").ok_or_else(|| anyhow!("OMDb sent no IMDb id"))?.to_string(),
        title: text("Title").unwrap_or_default().to_string(),
        year: text("Year").unwrap_or_default().to_string(),
        votes: own("imdbVotes"),
        metascore: own("Metascore"),
        runtime: own("Runtime"),
        genre: own("Genre"),
        director: own("Director"),
        actors: own("Actors"),
        plot: own("Plot"),
        rated: own("Rated"),
        awards: own("Awards"),
    }))
}

/// Answers already known in this session, so a card can show its rating while it draws, without waiting.
fn memory() -> &'static Mutex<HashMap<String, Option<Rating>>> {
    static M: std::sync::OnceLock<Mutex<HashMap<String, Option<Rating>>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

fn remember(key: &str, rating: &Option<Rating>) {
    let mut m = memory().lock().unwrap_or_else(|e| e.into_inner());
    // one entry per film shown; start over now and then so a long session doesn't keep growing
    if m.len() > 4000 {
        m.clear();
    }
    m.insert(key.to_string(), rating.clone());
}

/// What a lookup has already found in this session: None if it hasn't been asked (or failed),
/// Some(None) if the film has no rating yet.
pub fn peek(q: &FilmQuery, date_text: &str) -> Option<Option<Rating>> {
    memory().lock().unwrap_or_else(|e| e.into_inner()).get(&key(q, date_text)).cloned()
}

/// The name an answer is kept under.
pub fn key(q: &FilmQuery, date_text: &str) -> String {
    cache_key(q, upload_year(date_text, year_of(now_secs())))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

static PAUSED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Lookups for the cards stop for a while after a failure (a bad key, the daily limit, no network),
/// so a page full of films doesn't repeat the same failing request.
pub fn pause(secs: u64) {
    *PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_secs(secs));
}

pub fn paused() -> bool {
    PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| Instant::now() < t)
}

fn cache_key(q: &FilmQuery, uploaded: u16) -> String {
    format!("omdb5:{}:{}:{}:{}", q.title.to_lowercase(), q.year.unwrap_or(0), q.trailer, uploaded)
}

/// What the cache keeps per film. A rating changes slowly, but a film with none yet
/// (a trailer for next month's release) is asked again the next day.
#[derive(Serialize, Deserialize)]
struct Cached {
    at: i64,
    rating: Option<Rating>,
}

const FOUND_FOR_SECS: i64 = 30 * 24 * 3600;
const MISSING_FOR_SECS: i64 = 24 * 3600;

fn is_fresh(c: &Cached, now: i64) -> bool {
    now - c.at < if c.rating.is_some() { FOUND_FOR_SECS } else { MISSING_FOR_SECS }
}

/// The years to try for a film: the one in the video's title. A trailer without one is for a film
/// from the year it was uploaded, a year later or a year earlier; an older film of the same name
/// would be the wrong one. A full movie can be any age.
fn years_to_try(q: &FilmQuery, uploaded: u16) -> Vec<Option<u16>> {
    match (q.year, q.trailer) {
        (Some(y), _) => vec![Some(y)],
        (None, true) => vec![Some(uploaded), Some(uploaded + 1), Some(uploaded.saturating_sub(1))],
        (None, false) => vec![None],
    }
}

/// The year a video was uploaded, from YouTube's "3 years ago" or "Dec 5, 2022"; this year if it can't tell.
fn upload_year(date_text: &str, this_year: u16) -> u16 {
    let lower = date_text.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if let Some(y) = words.iter().filter_map(|w| w.parse::<u16>().ok()).find(|y| (1990..=this_year + 1).contains(y)) {
        return y;
    }
    for pair in words.windows(2) {
        if let Ok(n) = pair[0].parse::<u16>()
            && pair[1].starts_with("year")
        {
            return this_year.saturating_sub(n);
        }
    }
    this_year
}

/// The calendar year of a Unix time (days since 1970 turned into a date, as in Howard Hinnant's `civil_from_days`).
fn year_of(secs: i64) -> u16 {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month_from_march = (5 * doy + 2) / 153;
    let year = yoe + era * 400 + i64::from(month_from_march >= 10);
    u16::try_from(year).unwrap_or(2025)
}

fn ask(title: &str, year: Option<u16>, key: &str) -> Result<Answer> {
    let mut url = format!("https://www.omdbapi.com/?apikey={}&t={}", http::urlencode(key), http::urlencode(title));
    if let Some(y) = year {
        url.push_str(&format!("&y={y}"));
    }
    // the status and body only: an error from the HTTP layer would repeat the URL, and the key is in it
    let (status, body) = http::get_json_status(&url).map_err(|_| anyhow!("OMDb could not be reached"))?;
    parse_answer(status, &body, title)
}

/// The key from what the user pasted: the key itself, or the link in OMDb's email that ends in `apikey=KEY`.
pub fn clean_key(pasted: &str) -> String {
    let pasted = pasted.trim();
    match pasted.split_once("apikey=") {
        Some((_, rest)) => rest.split(|c: char| c == '&' || c.is_whitespace()).next().unwrap_or("").to_string(),
        None => pasted.to_string(),
    }
}

/// The rating for a film, from the local cache or else from OMDb. Ok(None) means
/// OMDb has no rating for it; an Err (bad key, offline, daily limit) is not cached.
pub fn lookup(q: &FilmQuery, key: &str, date_text: &str) -> Result<Option<Rating>> {
    let now = now_secs();
    let uploaded = upload_year(date_text, year_of(now));
    let cache = cache_key(q, uploaded);
    if let Some(hit) = store::kv_get(&cache).and_then(|t| serde_json::from_str::<Cached>(&t).ok())
        && is_fresh(&hit, now)
    {
        remember(&cache, &hit.rating);
        return Ok(hit.rating);
    }
    let mut rating = None;
    for year in years_to_try(q, uploaded) {
        match ask(&q.title, year, key)? {
            Answer::Found(r) => {
                rating = Some(r);
                break;
            }
            // listed but not rated: another year would be a different film
            Answer::Unrated => break,
            Answer::NotFound => {}
        }
    }
    if let Ok(text) = serde_json::to_string(&Cached { at: now, rating: rating.clone() }) {
        store::kv_set(&cache, &text);
    }
    remember(&cache, &rating);
    Ok(rating)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(video: &str) -> Option<(String, Option<u16>)> {
        film_query(video, Some(2 * 3600)).map(|f| (f.title, f.year))
    }

    #[test]
    fn reads_the_film_out_of_a_trailer_title() {
        assert_eq!(q("Dune: Part Two | Official Trailer"), Some(("Dune: Part Two".into(), None)));
        assert_eq!(q("Official Trailer | Dune"), Some(("Dune".into(), None)));
        assert_eq!(q("Oppenheimer - Official Trailer (2023)"), Some(("Oppenheimer".into(), Some(2023))));
        assert_eq!(q("Joker Teaser Trailer [2019]"), Some(("Joker".into(), Some(2019))));
        assert_eq!(q("Inception (2010) Full Movie"), Some(("Inception".into(), Some(2010))));
    }

    #[test]
    fn keeps_a_dash_inside_the_title() {
        assert_eq!(
            q("Mission: Impossible - Dead Reckoning Part One | Official Trailer"),
            Some(("Mission: Impossible - Dead Reckoning Part One".into(), None))
        );
        assert_eq!(q("Spider-Man: No Way Home Official Trailer"), Some(("Spider-Man: No Way Home".into(), None)));
    }

    #[test]
    fn ignores_videos_that_are_not_films() {
        assert_eq!(q("How I edit my videos in 2024"), None);
        assert_eq!(q("Dune Part Two review"), None);
        assert_eq!(q(""), None);
        // nothing is left of the title
        assert_eq!(q("Official Trailer"), None);
        assert_eq!(q("Top 10 Movie Trailers of 2024"), None);
        assert_eq!(q("Dune Part Two Trailer REACTION"), None);
    }

    #[test]
    fn strips_what_trailers_add_in_front_of_the_word() {
        assert_eq!(q("THE BATMAN – Main Trailer"), Some(("THE BATMAN".into(), None)));
        assert_eq!(q("Kalki 2898 AD - Official Hindi Trailer"), Some(("Kalki 2898 AD".into(), None)));
        assert_eq!(q("Avatar: The Way of Water | Official Trailer #2 (2022)"), Some(("Avatar: The Way of Water".into(), Some(2022))));
        assert_eq!(q("Barbie | Teaser Trailer"), Some(("Barbie".into(), None)));
        assert_eq!(q("Interstellar (2014) - Full Movie HD"), Some(("Interstellar".into(), Some(2014))));
    }

    #[test]
    fn a_title_with_the_word_trailer_in_it_stays_whole() {
        assert_eq!(q("The Trailer Park Boys Movie"), Some(("The Trailer Park Boys Movie".into(), None)));
        assert_eq!(q("Trailer Park Boys: Official Trailer"), Some(("Trailer Park Boys".into(), None)));
    }

    #[test]
    fn handles_non_ascii_titles() {
        assert_eq!(q("Amélie Official Trailer"), Some(("Amélie".into(), None)));
        assert_eq!(q("The Body I Official Trailer I Netflix"), Some(("The Body".into(), None)));
        assert_eq!(q("Official Trailer I The Body"), Some(("The Body".into(), None)));
        assert_eq!(q("KGF Chapter 2 | Official Trailer | यश"), Some(("KGF Chapter 2".into(), None)));
    }

    #[test]
    fn parses_a_found_title() {
        let v = json!({
            "Title": "Dune: Part Two", "Year": "2024", "imdbRating": "8.5", "imdbID": "tt15239678",
            "Ratings": [{"Source": "Internet Movie Database", "Value": "8.5/10"}, {"Source": "Rotten Tomatoes", "Value": "92%"}],
            "Response": "True"
        });
        let Answer::Found(r) = parse_answer(200, &v, "Dune: Part Two").unwrap() else { panic!("expected a rating") };
        assert_eq!(r.imdb.as_deref(), Some("8.5"));
        assert_eq!(r.rotten_tomatoes.as_deref(), Some("92%"));
        assert_eq!(r.imdb_url(), "https://www.imdb.com/title/tt15239678/");
    }

    #[test]
    fn reads_the_film_out_of_a_full_movie_upload() {
        assert_eq!(q("Devdas (2002) Full Movie in 8K/4K Ultra HD I SRK, Aishwarya..."), Some(("Devdas".into(), Some(2002))));
        assert_eq!(q("Bhag Milkha Bhag Full Movie I Farhan Akhtar I Divya Dutta I Su..."), Some(("Bhag Milkha Bhag".into(), None)));
        assert_eq!(
            q("Ra One - Shah Rukh Khan की अब तक की सबसे खतरनाक एक्शन हिंदी मूवी । Kareena Kapoor । Full HD Movie"),
            Some(("Ra One".into(), None))
        );
        assert_eq!(q("MUSA (Moses) – The Movie (2026) | The Boy Pharaoh Raised to Be His Doom | Full Islamic Movie in 4K"), Some(("MUSA".into(), Some(2026))));
        assert_eq!(q("Baghban (बागबान) Superhit Full Hindi Movie | Amitabh Bachchan | Hema Malini | Salman Khan"), Some(("Baghban".into(), None)));
        assert_eq!(q("Full Metal Jacket Full Movie"), Some(("Full Metal Jacket".into(), None)));
        assert_eq!(q("Full Movie | Devdas"), Some(("Devdas".into(), None)));
    }

    #[test]
    fn a_compilation_has_no_film_to_look_up() {
        assert_eq!(q("DCP I New Hindi Dubbed Movies 2026 | Mahesh Babu I Kiara Advani"), None);
    }

    #[test]
    fn a_film_must_run_longer_than_40_minutes() {
        let title = "Bhag Milkha Bhag Full Movie I Farhan Akhtar";
        assert!(film_query(title, Some(2399)).is_none());
        assert!(film_query(title, Some(2400)).is_some());
        // a live stream or a Short has no duration
        assert!(film_query(title, Some(0)).is_none());
        // not known yet (the watch page before the player has it)
        assert!(film_query(title, None).is_some());
        // a trailer is short by nature
        assert!(film_query("Dune | Official Trailer", Some(150)).is_some());
    }

    #[test]
    fn keeps_what_the_hover_card_shows() {
        let v = json!({
            "Title": "Oppenheimer", "Year": "2023", "Rated": "R", "Runtime": "180 min", "Genre": "Biography, Drama, History",
            "Director": "Christopher Nolan", "Actors": "Cillian Murphy, Emily Blunt", "Plot": "The story of J. Robert Oppenheimer.",
            "Awards": "Won 7 Oscars. 313 wins & 336 nominations total", "Metascore": "90", "imdbRating": "8.2", "imdbVotes": "1,000,000",
            "imdbID": "tt15398776", "Ratings": [{"Source": "Rotten Tomatoes", "Value": "93%"}], "Response": "True"
        });
        let Answer::Found(r) = parse_answer(200, &v, "Oppenheimer").unwrap() else { panic!("expected a rating") };
        assert_eq!(r.runtime.as_deref(), Some("180 min"));
        assert_eq!(r.metascore.as_deref(), Some("90"));
        assert_eq!(r.votes.as_deref(), Some("1,000,000"));
        assert_eq!(r.director.as_deref(), Some("Christopher Nolan"));
        assert_eq!(r.rated.as_deref(), Some("R"));
        // a field OMDb marks N/A is left out
        let v = json!({"Title": "X", "Year": "2020", "imdbRating": "6.1", "imdbID": "tt1", "Awards": "N/A", "Plot": "N/A", "Response": "True"});
        let Answer::Found(r) = parse_answer(200, &v, "X").unwrap() else { panic!("expected a rating") };
        assert_eq!((r.awards, r.plot), (None, None));
    }

    #[test]
    fn a_failure_pauses_the_cards_for_a_while() {
        assert!(!paused());
        pause(60);
        assert!(paused());
        pause(0);
        assert!(!paused());
    }

    #[test]
    fn a_cache_entry_from_before_the_details_still_reads() {
        let old = r#"{"at":5,"rating":{"imdb":"8.2","rotten_tomatoes":"93%","imdb_id":"tt1","title":"X","year":"2020"}}"#;
        let c: Cached = serde_json::from_str(old).unwrap();
        assert_eq!(c.rating.unwrap().plot, None);
    }

    #[test]
    fn a_found_rating_can_be_peeked_by_a_card() {
        let q = FilmQuery { title: "Peek Test Film".into(), year: None, trailer: true };
        assert_eq!(peek(&q, "2 days ago"), None);
        remember(&key(&q, "2 days ago"), &None);
        assert_eq!(peek(&q, "2 days ago"), Some(None));
    }

    #[test]
    fn a_missing_score_is_left_out() {
        let v = json!({"Title": "X", "Year": "2030", "imdbRating": "N/A", "imdbID": "tt1", "Ratings": [], "Response": "True"});
        assert_eq!(parse_answer(200, &v, "X").unwrap(), Answer::Unrated);
        let v = json!({"Title": "X", "Year": "2020", "imdbRating": "6.1", "imdbID": "tt1", "Response": "True"});
        let Answer::Found(r) = parse_answer(200, &v, "X").unwrap() else { panic!("expected a rating") };
        assert_eq!(r.rotten_tomatoes, None);
    }

    #[test]
    fn a_different_film_is_not_a_match() {
        let other = json!({"Title": "Spionagefall Robert Oppenheimer", "Year": "2025", "imdbRating": "N/A", "imdbID": "tt37727446", "Response": "True"});
        assert_eq!(parse_answer(200, &other, "Oppenheimer").unwrap(), Answer::NotFound);
        let same = json!({"Title": "Oppenheimer", "Year": "2023", "imdbRating": "8.2", "imdbID": "tt15398776", "Response": "True"});
        assert!(matches!(parse_answer(200, &same, "Oppenheimer").unwrap(), Answer::Found(_)));
    }

    #[test]
    fn titles_match_without_punctuation_case_or_the() {
        assert_eq!(plain_title("Dune: Part Two"), plain_title("dune part two"));
        assert_eq!(plain_title("The Batman"), plain_title("BATMAN"));
        assert_eq!(plain_title("Spider-Man: No Way Home"), plain_title("Spider Man No Way Home"));
        assert_ne!(plain_title("Oppenheimer"), plain_title("Spionagefall Robert Oppenheimer"));
        assert_eq!(plain_title("The"), "the");
    }

    #[test]
    fn takes_the_key_out_of_a_pasted_link() {
        assert_eq!(clean_key("  abcd1234 "), "abcd1234");
        assert_eq!(clean_key("http://www.omdbapi.com/?i=tt3896198&apikey=abcd1234"), "abcd1234");
        assert_eq!(clean_key("https://www.omdbapi.com/?apikey=abcd1234&t=Dune"), "abcd1234");
        assert_eq!(clean_key(""), "");
    }

    #[test]
    fn a_trailer_is_looked_up_around_its_upload_year() {
        let film = |year, trailer| FilmQuery { title: "X".into(), year, trailer };
        assert_eq!(years_to_try(&film(Some(2010), true), 2026), vec![Some(2010)]);
        assert_eq!(years_to_try(&film(None, true), 2023), vec![Some(2023), Some(2024), Some(2022)]);
        assert_eq!(years_to_try(&film(None, false), 2023), vec![None]);
    }

    #[test]
    fn reads_the_upload_year() {
        assert_eq!(upload_year("3 years ago", 2026), 2023);
        assert_eq!(upload_year("1 year ago", 2026), 2025);
        assert_eq!(upload_year("2 days ago", 2026), 2026);
        assert_eq!(upload_year("Premiered 5 hours ago", 2026), 2026);
        assert_eq!(upload_year("Dec 5, 2022", 2026), 2022);
        assert_eq!(upload_year("5 Dec 2022", 2026), 2022);
        assert_eq!(upload_year("", 2026), 2026);
    }

    #[test]
    fn cast_after_the_trailer_marker_is_not_part_of_the_title() {
        assert_eq!(q("ABOVE THE BELOW Official Trailer (2026) Idris Elba"), Some(("ABOVE THE BELOW".into(), Some(2026))));
        assert_eq!(q("The Take | Official Teaser | Netflix"), Some(("The Take".into(), None)));
        assert!(film_query("Dune | Official Trailer", Some(120)).unwrap().trailer);
        assert!(!film_query("Inception (2010) Full Movie", Some(8880)).unwrap().trailer);
    }

    #[test]
    fn a_missing_rating_is_asked_again_the_next_day() {
        let r = Rating { imdb: Some("8".into()), imdb_id: "tt1".into(), title: "X".into(), year: "2020".into(), ..Default::default() };
        let found = Cached { at: 0, rating: Some(r) };
        let missing = Cached { at: 0, rating: None };
        assert!(is_fresh(&found, 20 * 24 * 3600));
        assert!(!is_fresh(&found, 31 * 24 * 3600));
        assert!(is_fresh(&missing, 3600));
        assert!(!is_fresh(&missing, 25 * 3600));
    }

    #[test]
    fn finds_the_year_of_a_unix_time() {
        assert_eq!(year_of(0), 1970);
        assert_eq!(year_of(951_782_400), 2000); // 2000-02-29
        assert_eq!(year_of(1_798_761_600 - 1), 2026); // 2026-12-31 23:59:59
        assert_eq!(year_of(1_798_761_600), 2027); // 2027-01-01
        assert_eq!(year_of(1_796_515_200), 2026); // about 2026-12-06
    }

    #[test]
    fn spaced_colon_is_fixed() {
        assert_eq!(q("Avengers : Doomsday | Official Hindi Trailer"), Some(("Avengers: Doomsday".into(), None)));
    }

    #[test]
    fn only_an_unknown_title_is_remembered() {
        let missing = json!({"Response": "False", "Error": "Movie not found!"});
        assert_eq!(parse_answer(200, &missing, "X").unwrap(), Answer::NotFound);
        let bad_key = json!({"Response": "False", "Error": "Invalid API key!"});
        assert!(parse_answer(401, &bad_key, "X").is_err());
        let limit = json!({"Response": "False", "Error": "Request limit reached!"});
        assert!(parse_answer(200, &limit, "X").is_err());
    }
}
