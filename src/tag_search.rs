use dicom_core::dictionary::{DataDictionary, DataDictionaryEntryRef};
use dicom_dictionary_std::StandardDataDictionary;

use crate::tag_keywords::KEYWORDS;

pub type Entry = &'static DataDictionaryEntryRef<'static>;

const MAX_ALTERNATIVES: usize = 3;

static DICT: StandardDataDictionary = StandardDataDictionary;

/// The entry of the exact keyword `text`, else of the best search match accepted by `usable`, with up to three other
/// usable matches (none for an exact keyword).
pub fn lookup(text: &str, usable: impl Fn(Entry) -> bool) -> Option<(Entry, Vec<&'static str>)> {
    if let Some(entry) = DICT.by_name(text.trim()) {
        return Some((entry, Vec::new()));
    }
    let mut candidates = search(text)
        .into_iter()
        .filter_map(|keyword| DICT.by_name(keyword))
        .filter(|&entry| usable(entry));
    let best = candidates.next()?;
    let alternatives = candidates.take(MAX_ALTERNATIVES).map(|entry| entry.alias).collect();
    Some((best, alternatives))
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
    fn lookup_prefers_exact_keywords_and_skips_unusable_matches() {
        let (entry, alternatives) = lookup("PatientID", |_| true).unwrap();
        assert_eq!((entry.alias, alternatives.len()), ("PatientID", 0));
        let (entry, alternatives) = lookup("pat id", |entry| entry.alias != "PatientID").unwrap();
        assert_ne!(entry.alias, "PatientID");
        assert!(!alternatives.contains(&"PatientID") && alternatives.len() <= 3, "{alternatives:?}");
        assert!(lookup("zzzzqqq", |_| true).is_none());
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
