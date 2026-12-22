//! What the torznab / newznab indexers are asked, out of the query list
//! built for Nyaa.
//!
//! Nyaa gets a title in up to three shapes per episode and every name
//! AniList lists. An indexer matches on words, so the shapes are one search
//! to it, and each request is one of a day's few (a Usenet account) or
//! counts toward a ban (a private tracker). So it is asked once per title
//! and number, in no script of its own unless that is wanted, and in a
//! search of several episodes for a title's number only when it has
//! something under the title ([`super::SearchMemo`]).

use std::cmp::Reverse;
use std::collections::HashMap;

use crate::models::config::Config;

use super::{SeriesSearchCtx, native_script_query};

/// Whether the indexers are asked for titles in a script of their own
/// (`葬送のフリーレン 09`). What carries only such a name is not
/// English-translated, so it takes the setting for all anime, or a name,
/// group or query token of the user's in such a script.
pub(super) fn native_script_wanted(config: &Config, series: &SeriesSearchCtx) -> bool {
    config.allow_non_english
        || native_script_query(&series.custom_tokens)
        || native_script_query(&config.preferred_groups)
        || series
            .alternate_titles
            .iter()
            .chain(series.group_filter.query_groups(&[]))
            .any(|name| native_script_query(name))
}

/// The queries sent to the indexers: of `queries`, one of each set with
/// the same words (`Show 9`, `Show - 09`, `Show 09`, `"Show" 09`), at the
/// place of the set's first. The one sent is the plainest, with the number
/// padded as releases pad it.
pub(super) fn indexer_queries(queries: &[String], native_script: bool) -> Vec<String> {
    let mut slot: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<&String> = Vec::new();
    for query in queries {
        if !native_script && native_script_query(query) {
            continue;
        }
        match slot.get(&words_key(query)) {
            Some(&i) => {
                if plainness(query) < plainness(out[i]) {
                    out[i] = query;
                }
            }
            None => {
                slot.insert(words_key(query), out.len());
                out.push(query);
            }
        }
    }
    out.into_iter().cloned().collect()
}

/// A query's words: no quotes, no lone `-`, no case, no padding.
fn words_key(query: &str) -> String {
    query
        .to_lowercase()
        .replace('"', "")
        .split_whitespace()
        .filter(|word| *word != "-")
        .map(|word| match word.trim_start_matches('0') {
            "" => word,
            bare if bare.bytes().all(|b| b.is_ascii_digit()) => bare,
            _ => word,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Smaller is plainer: fewer quotes, no lone `-`, then the padded number.
fn plainness(query: &str) -> (usize, usize, Reverse<usize>) {
    (
        query.matches('"').count(),
        query.split_whitespace().filter(|word| *word == "-").count(),
        Reverse(query.len()),
    )
}

/// A query for episode `number` without the number, the user's query
/// tokens kept. `None` for a query that names no such number.
pub(super) fn title_query(query: &str, number: i32) -> Option<String> {
    let mut words: Vec<&str> = query.split_whitespace().collect();
    // The last one: a title can hold the number too (`86 86`).
    let at = words
        .iter()
        .rposition(|word| word.parse::<i32>().is_ok_and(|n| n == number))?;
    words.remove(at);
    (!words.is_empty()).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(queries: &[&str]) -> Vec<String> {
        queries.iter().map(|q| q.to_string()).collect()
    }

    #[test]
    fn an_indexer_is_asked_once_per_title_and_number() {
        let built = strings(&[
            "Frieren 9",
            "Frieren - 09",
            "Frieren 09",
            "\"Frieren\" 09",
            "\"Sousou no Frieren\" 09",
            "Sousou no Frieren - 09",
        ]);
        assert_eq!(
            indexer_queries(&built, false),
            ["Frieren 09", "Sousou no Frieren - 09"]
        );
        // One of the user's own query tokens may be a phrase.
        let built = strings(&["\"Show\" 09 \"dual audio\"", "Show 09 \"dual audio\""]);
        assert_eq!(indexer_queries(&built, false), ["Show 09 \"dual audio\""]);
    }

    #[test]
    fn a_number_of_the_title_is_no_padding() {
        let built = strings(&["Steins;Gate 0 05", "Steins;Gate 5", "Mob Psycho 100 05"]);
        assert_eq!(indexer_queries(&built, false), built);
    }

    #[test]
    fn a_title_in_its_own_script_is_sent_when_wanted() {
        let built = strings(&["Frieren 09", "葬送のフリーレン 09", "Фрирен 09"]);
        assert_eq!(indexer_queries(&built, false), ["Frieren 09"]);
        assert_eq!(indexer_queries(&built, true), built);
    }

    #[test]
    fn the_title_of_an_episode_query_keeps_the_users_tokens() {
        for (query, number, title) in [
            ("Frieren 09", 9, Some("Frieren")),
            ("Frieren 09 bd 1080p", 9, Some("Frieren bd 1080p")),
            ("Mob Psycho 100 100", 100, Some("Mob Psycho 100")),
            ("Frieren bluray", 9, None),
            ("09", 9, None),
        ] {
            assert_eq!(title_query(query, number).as_deref(), title, "{query}");
        }
    }
}
