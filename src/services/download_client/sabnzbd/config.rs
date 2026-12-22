//! The settings of SAB's own that keep every finished job from being
//! imported, read off `mode=get_config`. Pure; the caller asks.

use serde_json::Value;

/// SAB's default category: a job with no category, and what a category
/// with a blank Folder inherits.
const DEFAULT_CATEGORY: &str = "*";

/// One sentence per setting in the way of `category`'s jobs, with what to
/// change. The arguments are the config sections of those names, `Null`
/// where SAB gave none.
pub(super) fn in_the_way(
    category: &str,
    sorters: &Value,
    categories: &Value,
    misc: &Value,
) -> Vec<String> {
    let named = |name: &str| {
        if category.is_empty() {
            name.trim() == DEFAULT_CATEGORY
        } else {
            name.trim().eq_ignore_ascii_case(category)
        }
    };
    let of_category = if category.is_empty() {
        "downloads without a category".to_string()
    } else {
        format!("the category '{category}'")
    };
    let mut found = Vec::new();

    if let Some(sorter) = active_sorter(sorters, misc, named) {
        found.push(format!(
            "SABnzbd's {sorter} moves finished files of {of_category} into folders that downloads share, and Ryokan cannot import from those. Turn it off for that category in SABnzbd under Config, Sorting"
        ));
    }
    if makes_no_job_folder(categories, named) {
        found.push(format!(
            "SABnzbd makes no folder per download for {of_category}, because its Folder ends in *, and Ryokan cannot tell its downloads apart. Remove the * in SABnzbd under Config, Categories"
        ));
    }
    if keeps_no_finished_job(misc) {
        found.push(
            "SABnzbd takes every finished download out of its history at once, so Ryokan cannot import any. Set History Retention to Keep all jobs in SABnzbd under Config, Switches"
                .to_string(),
        );
    }
    found
}

/// The first active Sorter that lists the category, as SAB's page names
/// it. SAB up to 3.7 has no Sorters but three fixed switches in `misc`,
/// which later versions keep, unused, after converting them.
fn active_sorter(sorters: &Value, misc: &Value, named: impl Fn(&str) -> bool) -> Option<String> {
    if let Some(sorters) = sorters.as_array() {
        return sorters
            .iter()
            .find(|sorter| {
                is_on(&sorter["is_active"])
                    && !text(&sorter["sort_string"]).is_empty()
                    && lists(&sorter["sort_cats"], &named)
            })
            .map(|sorter| format!("Sorter '{}'", text(&sorter["name"])));
    }
    [
        ("enable_tv_sorting", "tv_categories", "Series Sorting"),
        ("enable_movie_sorting", "movie_categories", "Movie Sorting"),
        ("enable_date_sorting", "date_categories", "Date Sorting"),
    ]
    .into_iter()
    .find(|(switch, cats, _)| is_on(&misc[*switch]) && lists(&misc[*cats], &named))
    .map(|(_, _, label)| label.to_string())
}

/// Whether the category's Folder ends in `*`. A blank one takes the
/// default category's.
fn makes_no_job_folder(categories: &Value, named: impl Fn(&str) -> bool) -> bool {
    let Some(categories) = categories.as_array() else {
        return false;
    };
    let folder_of = |wanted: &dyn Fn(&str) -> bool| {
        categories
            .iter()
            .find(|category| wanted(text(&category["name"])))
            .map(|category| text(&category["dir"]))
            .filter(|dir| !dir.is_empty())
    };
    folder_of(&named)
        .or_else(|| folder_of(&|name| name == DEFAULT_CATEGORY))
        .is_some_and(|dir| dir.ends_with('*'))
}

/// History Retention on a choice that keeps no completed job. SAB up to
/// 4.2 has one text field for it, where `-1` is "none".
fn keeps_no_finished_job(misc: &Value) -> bool {
    match misc["history_retention_option"].as_str() {
        Some(option) => matches!(option, "all-delete" | "all-archive"),
        None => text(&misc["history_retention"]) == "-1",
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default().trim()
}

/// SAB writes a switch as `true`, `1` or `"1"`, by version and option.
fn is_on(value: &Value) -> bool {
    match value {
        Value::Bool(on) => *on,
        Value::Number(n) => n.as_i64().is_some_and(|n| n != 0),
        Value::String(s) => matches!(s.trim(), "1" | "true" | "True"),
        _ => false,
    }
}

/// Whether a list option names the category. It comes as a list, or as
/// its comma-separated text.
fn lists(value: &Value, named: impl Fn(&str) -> bool) -> bool {
    match value {
        Value::Array(cats) => cats.iter().filter_map(Value::as_str).any(named),
        Value::String(cats) => cats.split(',').any(named),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn warned(category: &str, sorters: Value, categories: Value, misc: Value) -> Vec<String> {
        in_the_way(category, &sorters, &categories, &misc)
    }

    /// The sorter SAB 5.2 answers for the string of its own page.
    fn sorter(cats: &[&str], on: bool) -> Value {
        json!([{
            "name": "Series Sorting", "order": 0, "min_size": "50M", "multipart_label": "",
            "sort_string": "%sn/Season %s/%sn - S%0sE%0e - %en.%ext",
            "sort_cats": cats, "sort_type": [1], "is_active": on,
        }])
    }

    #[test]
    fn a_fresh_sab_has_nothing_in_the_way() {
        let categories = json!([
            {"name": "*", "order": 0, "pp": "3", "script": "None", "dir": "", "newzbin": "", "priority": 0},
            {"name": "anime", "order": 1, "pp": "", "script": "Default", "dir": "anime", "newzbin": "", "priority": -100},
        ]);
        let misc = json!({"history_retention_option": "all", "history_retention": "", "history_retention_number": 1});
        assert!(warned("anime", json!([]), categories, misc).is_empty());
        assert!(warned("anime", Value::Null, Value::Null, Value::Null).is_empty());
    }

    #[test]
    fn a_sorter_counts_only_when_it_is_on_for_the_category() {
        let of = |category: &str, sorters: Value| {
            warned(category, sorters, Value::Null, Value::Null).join("\n")
        };
        let found = of("anime", sorter(&["tv", "Anime"], true));
        assert!(found.contains("Sorter 'Series Sorting'"), "{found}");
        assert!(found.contains("the category 'anime'"), "{found}");
        assert_eq!(of("anime", sorter(&["tv", "anime"], false)), "");
        assert_eq!(of("anime", sorter(&["tv"], true)), "");
        // SAB takes `*` in the list for the default category alone.
        assert_eq!(of("anime", sorter(&["*"], true)), "");
        assert!(of("", sorter(&["*"], true)).contains("without a category"));
    }

    #[test]
    fn the_sorting_switches_of_sab_3_are_read() {
        let misc = json!({
            "enable_tv_sorting": 1, "tv_categories": ["tv", "anime"],
            "enable_movie_sorting": 0, "movie_categories": ["anime"],
        });
        let found = warned("anime", Value::Null, Value::Null, misc.clone());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("SABnzbd's Series Sorting"), "{found:?}");
        assert!(warned("manga", Value::Null, Value::Null, misc.clone()).is_empty());
        // Converted to Sorters, the old switches say nothing.
        assert!(warned("anime", json!([]), Value::Null, misc).is_empty());
    }

    #[test]
    fn a_folder_ending_in_a_star_is_inherited_by_a_category_without_one() {
        let of = |anime: &str, default: &str| {
            let categories = json!([
                {"name": "*", "dir": default},
                {"name": "anime", "dir": anime},
            ]);
            warned("anime", Value::Null, categories, Value::Null).len()
        };
        assert_eq!(of("anime*", ""), 1);
        assert_eq!(of("", "*"), 1);
        assert_eq!(of("anime", "*"), 0);
        assert_eq!(of("", ""), 0);
    }

    #[test]
    fn a_history_that_keeps_no_finished_job_is_named() {
        let of = |misc: Value| warned("anime", Value::Null, Value::Null, misc).len();
        assert_eq!(of(json!({"history_retention_option": "all-delete"})), 1);
        assert_eq!(of(json!({"history_retention_option": "all-archive"})), 1);
        assert_eq!(of(json!({"history_retention_option": "days-delete"})), 0);
        assert_eq!(of(json!({"history_retention_option": "number-archive"})), 0);
        // SAB up to 4.2.
        assert_eq!(of(json!({"history_retention": "-1"})), 1);
        assert_eq!(of(json!({"history_retention": "0"})), 0);
        assert_eq!(of(json!({"history_retention": "14d"})), 0);
    }
}
