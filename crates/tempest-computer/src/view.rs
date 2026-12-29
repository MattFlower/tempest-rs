//! What of a window an agent is shown, and so what it may act on.
//!
//! An app's menu bar begins with the Apple menu, through which any app can
//! restart the Mac, shut it down or log the user out. An approval of one app
//! is not one for that, and the driver does not tell the two apart. So no
//! menu bar is shown, and an element is only taken if it was shown: a row's
//! number is easily guessed.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Callers and windows remembered; an agent that is forgotten reads again.
const MOST: usize = 64;

/// The elements each agent was shown by its latest read of each window.
#[derive(Default)]
pub struct Shown(HashMap<(String, u64), HashSet<String>>);

impl Shown {
    /// Take the menu bar, and what does not contain `find`, out of a read's
    /// `answer`, and remember the elements that are left.
    pub fn read(&mut self, caller: &str, window: u64, find: Option<&str>, answer: &mut Value) {
        let snapshot = answer["structuredContent"]["snapshot_id"].as_str().map(str::to_owned);
        // It holds the whole tree again.
        if let Some(answer) = answer.as_object_mut() {
            answer.remove("structuredContent");
        }
        let find = find.map(str::to_lowercase);
        let mut elements = HashSet::new();
        for block in answer["content"].as_array_mut().into_iter().flatten() {
            let Some(text) = block["text"].as_str() else { continue };
            let mut menus = false;
            let mut kept = Vec::new();
            for line in text.lines() {
                let Some(row) = line.trim_start().strip_prefix("- ") else {
                    kept.push(line);
                    continue;
                };
                let (number, role) = numbered(row);
                // Windows come first. Nothing after the menu bar is trusted
                // to be outside it.
                menus |= role.starts_with("AXMenuBar");
                if menus {
                    continue;
                }
                if let (Some(snapshot), Some(number)) = (&snapshot, number) {
                    elements.insert(format!("{snapshot}:{number}"));
                }
                if find.as_ref().is_none_or(|find| row.to_lowercase().contains(find)) {
                    kept.push(line);
                }
            }
            block["text"] = kept.join("\n").into();
        }
        if self.0.len() >= MOST {
            self.0.clear();
        }
        self.0.insert((caller.to_owned(), window), elements);
    }

    pub fn has(&self, caller: &str, window: u64, element: &str) -> bool {
        self.0.get(&(caller.to_owned(), window)).is_some_and(|elements| elements.contains(element))
    }
}

/// `[11] AXButton "Go"` as its number and the rest.
fn numbered(row: &str) -> (Option<&str>, &str) {
    row.strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .filter(|(number, _)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .map_or((None, row), |(number, rest)| (Some(number), rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer() -> Value {
        let tree = "window_id=7\n\n- [0] AXWindow \"w\"\n  - [1] AXTextField (Name)\n  \
                    - AXStaticText = \"presses 0\"\n  - [2] AXButton \"Press me\"\n\
                    - [6] AXMenuBar [actions=[cancel]]\n  - [7] AXMenuBarItem \"Apple\"\n    \
                    - [8] AXMenuItem \"Restart…\"\n- [9] AXButton \"after\"\n\nA note.";
        json!({
            "content": [{ "type": "text", "text": tree }, { "type": "image", "data": "" }],
            "structuredContent": { "snapshot_id": "s0000002a", "tree_markdown": tree },
        })
    }

    #[test]
    fn no_menu_is_shown_or_can_be_named() {
        let (mut shown, mut answer) = (Shown::default(), answer());
        shown.read("one", 7, None, &mut answer);
        let all = answer.to_string();
        assert!(all.contains("Press me") && all.contains("A note."), "{all}");
        for gone in ["AXMenuBar", "Apple", "Restart", "after"] {
            assert!(!all.contains(gone), "{gone}: {all}");
        }
        assert!(shown.has("one", 7, "s0000002a:2"));
        for element in ["s0000002a:6", "s0000002a:7", "s0000002a:8", "s0000002a:9"] {
            assert!(!shown.has("one", 7, element), "{element}");
        }
    }

    #[test]
    fn an_element_is_the_agents_who_read_it_last() {
        let mut shown = Shown::default();
        shown.read("one", 7, None, &mut answer());
        assert!(!shown.has("two", 7, "s0000002a:2"));
        assert!(!shown.has("one", 8, "s0000002a:2"));
        let mut later = answer();
        later["structuredContent"]["snapshot_id"] = json!("s0000002b");
        shown.read("one", 7, None, &mut later);
        assert!(!shown.has("one", 7, "s0000002a:2"));
    }

    #[test]
    fn finding_does_not_find_a_menu() {
        let mut shown = Shown::default();
        let mut found = answer();
        shown.read("one", 7, Some("press ME"), &mut found);
        let text = found["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("[2] AXButton") && !text.contains("AXTextField"), "{text}");
        let mut menu = answer();
        shown.read("one", 7, Some("restart"), &mut menu);
        assert!(!menu.to_string().contains("Restart"));
        assert!(!shown.has("one", 7, "s0000002a:8"));
    }
}
