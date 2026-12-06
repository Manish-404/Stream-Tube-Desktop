//! The card that opens when the pointer rests on a film's rating: its scores, runtime, genres,
//! plot, director and cast, all from the OMDb answer that was already fetched for the rating.
use super::*;
use crate::api::ratings::Rating;

pub const IMDB_YELLOW: u32 = 0xF5C518;
pub const TOMATO_RED: u32 = 0xFA320A;

struct RatingCard {
    r: Rating,
}

/// For `.tooltip(...)` on a rating chip or badge.
pub fn tooltip(r: &Rating, _window: &mut Window, cx: &mut App) -> AnyView {
    AnyView::from(cx.new(|_| RatingCard { r: r.clone() }))
}

/// Metacritic's own colors: green from 61, yellow from 40, red below.
fn metascore_color(score: &str) -> u32 {
    match score.parse::<u32>() {
        Ok(n) if n >= 61 => 0x66CC33,
        Ok(n) if n >= 40 => 0xFFCC33,
        _ => 0xFF4D4D,
    }
}

impl Render for RatingCard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let r = &self.r;
        let meta = [Some(r.year.clone()), r.runtime.clone(), r.genre.clone(), r.rated.clone()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let score = |value: String, label: &str, sub: Option<String>, color: u32| {
            div()
                .flex()
                .flex_col()
                .items_center()
                .min_w(px(68.))
                .child(div().text_xl().font_weight(FontWeight::BOLD).text_color(rgb(color)).child(value))
                .child(div().text_xs().text_color(p.text2).child(label.to_string()))
                .when_some(sub, |d, s| d.child(div().text_xs().text_color(p.text3).child(s)))
        };
        let line = |label: &str, text: String| {
            div().text_xs().text_color(p.text2).child(div().child(format!("{label}: {text}")))
        };
        div()
            .w(px(340.))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_lg()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(r.title.clone()))
            .when(!meta.is_empty(), |d| d.child(div().text_xs().text_color(p.text2).child(meta)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .when_some(r.imdb.clone(), |d, v| d.child(score(v, "IMDb", r.votes.clone().map(|n| format!("{n} votes")), IMDB_YELLOW)))
                    .when_some(r.rotten_tomatoes.clone(), |d, v| d.child(score(v, "Tomatometer", None, TOMATO_RED)))
                    .when_some(r.metascore.clone(), |d, v| {
                        let color = metascore_color(&v);
                        d.child(score(v, "Metacritic", None, color))
                    }),
            )
            .when_some(r.plot.clone(), |d, t| d.child(div().text_sm().text_color(p.text).child(t)))
            .when_some(r.director.clone(), |d, t| d.child(line("Directed by", t)))
            .when_some(r.actors.clone(), |d, t| d.child(line("Cast", t)))
            .when_some(r.awards.clone(), |d, t| d.child(line("Awards", t)))
            .child(div().text_xs().text_color(p.text3).child("Ratings and details from OMDb"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metacritic_colors() {
        assert_eq!(metascore_color("90"), 0x66CC33);
        assert_eq!(metascore_color("61"), 0x66CC33);
        assert_eq!(metascore_color("50"), 0xFFCC33);
        assert_eq!(metascore_color("39"), 0xFF4D4D);
        assert_eq!(metascore_color("N/A"), 0xFF4D4D);
    }
}
