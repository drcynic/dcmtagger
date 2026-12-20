use dicom_core::dictionary::{DataDictionary, DataDictionaryEntryRef};
use dicom_dictionary_std::StandardDataDictionary;
use ratatui::style::Modifier;
use ratatui::text::Span;

use crate::tag_keywords::KEYWORDS;
use crate::theme;

pub type Entry = &'static DataDictionaryEntryRef<'static>;

/// Matches offered for choosing with ctrl+n/p or ↑/↓.
const MAX_MATCHES: usize = 10;
const SHOWN_MATCHES: usize = 4;

static DICT: StandardDataDictionary = StandardDataDictionary;

/// The usable matches of a fuzzy keyword input, best first; empty for an exact keyword or a hex tag.
pub fn matches(text: &str, usable: impl Fn(Entry) -> bool) -> Vec<&'static str> {
    let text = text.trim();
    if DICT.by_name(text).is_some() || crate::tag_edit::parse_tag(text).is_ok() {
        return Vec::new();
    }
    search(text)
        .into_iter()
        .filter(|keyword| DICT.by_name(keyword).is_some_and(&usable))
        .take(MAX_MATCHES)
        .collect()
}

/// The entry of the exact keyword `text`, else of the best usable match.
pub fn lookup(text: &str, usable: impl Fn(Entry) -> bool) -> Option<Entry> {
    DICT.by_name(text.trim())
        .or_else(|| matches(text, usable).first().and_then(|keyword| DICT.by_name(keyword)))
}

/// The chosen match after a step of `delta`, wrapping around.
pub fn step_choice(choice: usize, delta: isize, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (choice as isize + delta).rem_euclid(count as isize) as usize
}

/// Position of the chosen match and up to four matches around it, the chosen one highlighted.
pub fn match_spans(matches: &[&'static str], choice: usize) -> Vec<Span<'static>> {
    if matches.len() < 2 {
        return Vec::new();
    }
    let start = choice
        .saturating_sub(SHOWN_MATCHES - 1)
        .min(matches.len().saturating_sub(SHOWN_MATCHES));
    let mut spans = vec![Span::styled(format!("  ↑↓ {}/{}  ", choice + 1, matches.len()), theme::muted())];
    if start > 0 {
        spans.push(Span::styled("… ", theme::muted()));
    }
    for (index, keyword) in matches.iter().enumerate().skip(start).take(SHOWN_MATCHES) {
        if index > start {
            spans.push(Span::styled(" · ", theme::muted()));
        }
        let style = if index == choice {
            theme::accent().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            theme::muted()
        };
        spans.push(Span::styled(*keyword, style));
    }
    if start + SHOWN_MATCHES < matches.len() {
        spans.push(Span::styled(" …", theme::muted()));
    }
    spans
}

/// Dictionary keywords matching `query`, best first: case-insensitive, spaces ignored for exact and prefix matches,
/// otherwise each space-separated term a substring in order (`pat id` → PatientID), else the query letters in order.
pub fn search(query: &str) -> Vec<&'static str> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let joined: String = terms.concat();
    if joined.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<(u8, &'static str)> = KEYWORDS
        .iter()
        .filter_map(|&keyword| rank(&keyword.to_lowercase(), &terms, &joined).map(|tier| (tier, keyword)))
        .collect();
    matches.sort_by_key(|&(tier, keyword)| (tier, keyword.len(), keyword));
    matches.into_iter().map(|(_, keyword)| keyword).collect()
}

fn rank(keyword: &str, terms: &[String], joined: &str) -> Option<u8> {
    if keyword == joined {
        Some(0)
    } else if keyword.starts_with(joined) {
        Some(1)
    } else if let Some(rest) = keyword.strip_prefix(terms[0].as_str())
        && contains_in_order(rest, &terms[1..])
    {
        Some(2)
    } else if contains_in_order(keyword, terms) {
        Some(3)
    } else if is_subsequence(joined, keyword) {
        Some(4)
    } else {
        None
    }
}

fn contains_in_order(mut text: &str, terms: &[String]) -> bool {
    for term in terms {
        match text.find(term.as_str()) {
            Some(index) => text = &text[index + term.len()..],
            None => return false,
        }
    }
    true
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut haystack = haystack.chars();
    needle.chars().all(|c| haystack.any(|h| h == c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(query: &str) -> Option<&'static str> {
        search(query).first().copied()
    }

    #[test]
    fn finds_keywords_case_insensitively_and_by_parts() {
        assert_eq!(first("pat id"), Some("PatientID"));
        assert_eq!(first("patientid"), Some("PatientID"));
        assert_eq!(first("PATIENTNAME"), Some("PatientName"));
        assert_eq!(first("study uid"), Some("StudyInstanceUID"));
        assert_eq!(first("series desc"), Some("SeriesDescription"));
        assert_eq!(first("inst num"), Some("InstanceNumber"));
        assert_eq!(first("img pos pat"), Some("ImagePositionPatient"));
        assert_eq!(first("wnd cntr"), Some("WindowCenter"));
    }

    #[test]
    fn exact_and_prefix_matches_come_first() {
        assert_eq!(first("modality"), Some("Modality"));
        assert_eq!(first("rows"), Some("Rows"));
        let results = search("patient");
        assert_eq!(results.first().copied(), Some("PatientID"), "shortest prefix match first");
        assert!(results.iter().position(|&k| k == "PatientID") < results.iter().position(|&k| k == "OtherPatientIDs"));
    }

    #[test]
    fn lookup_prefers_exact_keywords_and_matches_skip_unusable_entries() {
        assert_eq!(lookup("PatientID", |_| true).unwrap().alias, "PatientID");
        assert!(matches("PatientID", |_| true).is_empty());
        assert!(matches("0010,0020", |_| true).is_empty());
        let found = matches("pat id", |entry| entry.alias != "PatientID");
        assert!(
            !found.contains(&"PatientID") && !found.is_empty() && found.len() <= MAX_MATCHES,
            "{found:?}"
        );
        assert_eq!(lookup("pat id", |entry| entry.alias != "PatientID").unwrap().alias, found[0]);
        assert!(lookup("zzzzqqq", |_| true).is_none());
    }

    #[test]
    fn choice_wraps_and_the_shown_window_follows_it() {
        assert_eq!(step_choice(0, -1, 5), 4);
        assert_eq!(step_choice(4, 1, 5), 0);
        assert_eq!(step_choice(0, 1, 0), 0);
        let found = matches("pat", |_| true);
        let text = |choice| {
            match_spans(&found, choice)
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        assert!(
            text(0).starts_with(&format!("  ↑↓ 1/{}  {} · ", found.len(), found[0])),
            "{}",
            text(0)
        );
        assert!(
            text(6).contains(found[6]) && !text(6).contains(&format!(" {} ", found[0])),
            "{}",
            text(6)
        );
        assert!(text(6).starts_with(&format!("  ↑↓ 7/{}  … ", found.len())), "{}", text(6));
        assert!(match_spans(&found[..1], 0).is_empty());
    }

    #[test]
    fn empty_or_unmatched_queries_give_nothing() {
        assert!(search("  ").is_empty());
        assert!(search("zzzzqqq").is_empty());
    }

    #[test]
    fn every_keyword_is_in_the_dictionary() {
        let dict = StandardDataDictionary;
        let missing: Vec<_> = KEYWORDS.iter().filter(|keyword| dict.by_name(keyword).is_none()).collect();
        assert!(missing.is_empty(), "{missing:?}");
    }
}
