//! Subsequence matching for the command palette and file pickers.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    /// Character positions in the label that matched, for highlighting.
    pub indices: Vec<usize>,
    pub score: i32,
}

/// Match `query` against `label` as a case-insensitive subsequence, taking
/// the earliest possible position for each character. Higher scores are
/// better: a match at the start, at word boundaries, in consecutive runs,
/// and in a shorter label all count for more.
pub fn fuzzy_match(query: &str, label: &str) -> Option<FuzzyMatch> {
    if query.is_empty() {
        return Some(FuzzyMatch { indices: Vec::new(), score: 0 });
    }
    let label_chars: Vec<char> = label.chars().collect();
    let wanted: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut w = 0;
    let mut indices = Vec::new();
    for (index, c) in label_chars.iter().enumerate() {
        if w >= wanted.len() {
            break;
        }
        let mut matched = false;
        for lc in c.to_lowercase() {
            if w < wanted.len() && lc == wanted[w] {
                w += 1;
                matched = true;
            }
        }
        if matched {
            indices.push(index);
        }
    }
    if w < wanted.len() {
        return None;
    }

    let mut score = 0;
    if indices.first() == Some(&0) {
        score += 100;
    }
    for &index in indices.iter().filter(|&&index| index > 0) {
        let (previous, current) = (label_chars[index - 1], label_chars[index]);
        let camel_hump = !previous.is_uppercase() && current.is_uppercase();
        if matches!(previous, ' ' | '-' | '/' | '.') || camel_hump {
            score += 30;
        }
    }
    score += 20 * indices.windows(2).filter(|pair| pair[1] == pair[0] + 1).count() as i32;
    score += (50 - label_chars.len() as i32).max(0);
    Some(FuzzyMatch { indices, score })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, label: &str) -> i32 {
        fuzzy_match(query, label).unwrap().score
    }

    #[test]
    fn matches_subsequences_case_insensitively() {
        assert_eq!(fuzzy_match("sp", "Split Pane").unwrap().indices, [0, 1]);
        assert_eq!(fuzzy_match("SPN", "Split Pane").unwrap().indices, [0, 1, 8]);
        assert_eq!(fuzzy_match("", "anything"), Some(FuzzyMatch { indices: vec![], score: 0 }));
        assert_eq!(fuzzy_match("xyz", "Split Pane"), None);
        assert_eq!(fuzzy_match("pane split", "Split Pane"), None);
    }

    #[test]
    fn scoring_matches_tempest2() {
        // "Split Pane": prefix 100, one consecutive pair 20, length bonus 40.
        assert_eq!(score("sp", "Split Pane"), 160);
        // The earliest 'p' is taken, the one inside "Split": length bonus only.
        assert_eq!(score("p", "Split Pane"), 40);
        // 'T' after a space is a word boundary: 30, plus length bonus 41.
        assert_eq!(score("t", "Close Tab"), 71);
        // camelCase hump.
        assert_eq!(score("v", "paneView"), 30 + 42);
        // Labels of 50 characters or more get no length bonus.
        assert_eq!(score("a", &format!("{}a", "b".repeat(60))), 0);
    }

    #[test]
    fn better_matches_rank_higher() {
        assert!(score("clo", "Close Tab") > score("clo", "Add Remote Repository clone"));
        assert!(score("nt", "New Tab") > score("nt", "Toggle Maximize Pane window tab"));
    }

    #[test]
    fn handles_multi_char_lowercase_expansions() {
        let matched = fuzzy_match("İb", "İstanbul").expect("dotted capital I should match");
        assert_eq!(matched.indices, [0, 5]);
        let plain = fuzzy_match("ib", "İstanbul").expect("ascii i still matches dotted capital I");
        assert_eq!(plain.indices, [0, 5]);
    }
}
