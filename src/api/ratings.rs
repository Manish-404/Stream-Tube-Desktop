//! Optional IMDb / Rotten Tomatoes rating for films and trailers, looked up on
//! OMDb. Off unless the user turns it on and enters their own OMDb key; only the
//! film's title and year are sent, and answers are cached on this computer.
use crate::api::http;
use crate::store;
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What to look up: the film's title as a viewer would say it, and its year if the video title gives one.
#[derive(Clone, Debug, PartialEq)]
pub struct FilmQuery {
    pub title: String,
    pub year: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rating {
    /// e.g. "8.5"
    pub imdb: Option<String>,
    /// e.g. "93%"
    pub rotten_tomatoes: Option<String>,
    pub imdb_id: String,
    /// the title OMDb matched, so a wrong match is visible
    pub title: String,
    pub year: String,
}

impl Rating {
    pub fn imdb_url(&self) -> String {
        format!("https://www.imdb.com/title/{}/", self.imdb_id)
    }
}

/// Words that make a video a film or trailer. Anything else (reviews, reactions) gets no lookup.
const FILM_WORDS: [&str; 4] = ["trailer", "teaser", "full movie", "full film"];

/// Videos about a film rather than the film or its trailer.
const NOT_A_FILM: [&str; 8] = ["trailers", "reaction", "reacts", "review", "breakdown", "explained", "analysis", "ranked"];

/// What follows the film's title in "Dune Official Trailer"; the title ends where the first one starts.
const TITLE_ENDS: [&str; 4] = [" trailer", " teaser", " full movie", " full film"];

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

/// Reads a film's title and year out of a video title such as
/// "Dune: Part Two | Official Trailer (2024)". None when the video isn't a trailer or film.
pub fn film_query(video_title: &str) -> Option<FilmQuery> {
    let lower = video_title.to_lowercase();
    if !FILM_WORDS.iter().any(|w| lower.contains(w)) || NOT_A_FILM.iter().any(|w| lower.contains(w)) {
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
    // "Official Trailer | Dune" and "Dune | Official Trailer" both give "Dune"
    for part in plain.split(['|', '•']) {
        let padded = format!(" {}", part.trim());
        // to_ascii_lowercase keeps every byte offset, so the cut lands on a character boundary
        let ascii = padded.to_ascii_lowercase();
        let mut title = padded[..title_end(&ascii)].trim();
        // "Batman – Main" and "Kalki - Official Hindi" lose what is left of "Main Trailer" and "Official Hindi Trailer"
        loop {
            let before = title;
            title = title.trim_end_matches(['-', '–', '—', ':', ',']).trim_end();
            let (head, last) = title.rsplit_once(' ').unwrap_or(("", title));
            if BEFORE_END.contains(&last.to_lowercase().as_str()) || last.starts_with('#') {
                title = head.trim_end();
            }
            if title == before {
                break;
            }
        }
        if (2..=80).contains(&title.chars().count()) {
            return Some(FilmQuery { title: title.to_string(), year });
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

fn parse_answer(status: u16, v: &Value) -> Result<Answer> {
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
    Ok(Answer::Found(Rating {
        imdb,
        rotten_tomatoes: rotten,
        imdb_id: text("imdbID").ok_or_else(|| anyhow!("OMDb sent no IMDb id"))?.to_string(),
        title: text("Title").unwrap_or_default().to_string(),
        year: text("Year").unwrap_or_default().to_string(),
    }))
}

fn cache_key(q: &FilmQuery) -> String {
    format!("omdb2:{}:{}", q.title.to_lowercase(), q.year.unwrap_or(0))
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

/// The years to try for a film: the one in the video's title, or else this year,
/// next year and last year (trailers are for new films), and any year as a last resort.
fn years_to_try(year: Option<u16>, this_year: u16) -> Vec<Option<u16>> {
    match year {
        Some(y) => vec![Some(y)],
        None => vec![Some(this_year), Some(this_year + 1), Some(this_year.saturating_sub(1)), None],
    }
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
    parse_answer(status, &body)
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
pub fn lookup(q: &FilmQuery, key: &str) -> Result<Option<Rating>> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let cache = cache_key(q);
    if let Some(hit) = store::kv_get(&cache).and_then(|t| serde_json::from_str::<Cached>(&t).ok())
        && is_fresh(&hit, now)
    {
        return Ok(hit.rating);
    }
    let mut rating = None;
    for year in years_to_try(q.year, year_of(now)) {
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
    Ok(rating)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(video: &str) -> Option<(String, Option<u16>)> {
        film_query(video).map(|f| (f.title, f.year))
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
        assert_eq!(q("KGF Chapter 2 | Official Trailer | यश"), Some(("KGF Chapter 2".into(), None)));
    }

    #[test]
    fn parses_a_found_title() {
        let v = json!({
            "Title": "Dune: Part Two", "Year": "2024", "imdbRating": "8.5", "imdbID": "tt15239678",
            "Ratings": [{"Source": "Internet Movie Database", "Value": "8.5/10"}, {"Source": "Rotten Tomatoes", "Value": "92%"}],
            "Response": "True"
        });
        let Answer::Found(r) = parse_answer(200, &v).unwrap() else { panic!("expected a rating") };
        assert_eq!(r.imdb.as_deref(), Some("8.5"));
        assert_eq!(r.rotten_tomatoes.as_deref(), Some("92%"));
        assert_eq!(r.imdb_url(), "https://www.imdb.com/title/tt15239678/");
    }

    #[test]
    fn a_missing_score_is_left_out() {
        let v = json!({"Title": "X", "Year": "2030", "imdbRating": "N/A", "imdbID": "tt1", "Ratings": [], "Response": "True"});
        assert_eq!(parse_answer(200, &v).unwrap(), Answer::Unrated);
        let v = json!({"Title": "X", "Year": "2020", "imdbRating": "6.1", "imdbID": "tt1", "Response": "True"});
        let Answer::Found(r) = parse_answer(200, &v).unwrap() else { panic!("expected a rating") };
        assert_eq!(r.rotten_tomatoes, None);
    }

    #[test]
    fn takes_the_key_out_of_a_pasted_link() {
        assert_eq!(clean_key("  abcd1234 "), "abcd1234");
        assert_eq!(clean_key("http://www.omdbapi.com/?i=tt3896198&apikey=abcd1234"), "abcd1234");
        assert_eq!(clean_key("https://www.omdbapi.com/?apikey=abcd1234&t=Dune"), "abcd1234");
        assert_eq!(clean_key(""), "");
    }

    #[test]
    fn a_trailer_prefers_recent_years() {
        assert_eq!(years_to_try(Some(2010), 2026), vec![Some(2010)]);
        assert_eq!(years_to_try(None, 2026), vec![Some(2026), Some(2027), Some(2025), None]);
    }

    #[test]
    fn a_missing_rating_is_asked_again_the_next_day() {
        let r = Rating { imdb: Some("8".into()), rotten_tomatoes: None, imdb_id: "tt1".into(), title: "X".into(), year: "2020".into() };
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
        assert_eq!(parse_answer(200, &missing).unwrap(), Answer::NotFound);
        let bad_key = json!({"Response": "False", "Error": "Invalid API key!"});
        assert!(parse_answer(401, &bad_key).is_err());
        let limit = json!({"Response": "False", "Error": "Request limit reached!"});
        assert!(parse_answer(200, &limit).is_err());
    }
}
