//! The documents open in the editor, as a language server needs to know
//! them. Kept so that a server which is restarted can be told about every
//! open file again.

use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDocument {
    pub uri: String,
    pub language_id: String,
    pub version: i64,
    pub text: String,
}

#[derive(Default)]
pub struct DocumentStore {
    documents: BTreeMap<String, OpenDocument>,
}

impl DocumentStore {
    pub fn new() -> DocumentStore {
        DocumentStore::default()
    }

    pub fn open(&mut self, uri: &str, language_id: &str, version: i64, text: &str) {
        let document = OpenDocument {
            uri: uri.to_owned(),
            language_id: language_id.to_owned(),
            version,
            text: text.to_owned(),
        };
        self.documents.insert(uri.to_owned(), document);
    }

    /// Record a new version of an open document. Returns false, and does
    /// nothing, if it is not open.
    pub fn update(&mut self, uri: &str, version: i64, text: &str) -> bool {
        match self.documents.get_mut(uri) {
            Some(document) => {
                document.version = version;
                document.text = text.to_owned();
                true
            }
            None => false,
        }
    }

    pub fn close(&mut self, uri: &str) {
        self.documents.remove(uri);
    }

    pub fn get(&self, uri: &str) -> Option<&OpenDocument> {
        self.documents.get(uri)
    }

    /// Every open document, to replay to a server that was restarted.
    pub fn all(&self) -> impl Iterator<Item = &OpenDocument> {
        self.documents.values()
    }

    pub fn len(&self) -> usize {
        self.documents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    pub fn clear(&mut self) {
        self.documents.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_are_opened_updated_and_closed() {
        let mut store = DocumentStore::new();
        assert!(store.is_empty());
        store.open("file:///a.rs", "rust", 1, "fn a() {}");
        store.open("file:///b.ts", "typescript", 1, "let b;");
        assert_eq!(store.len(), 2);

        assert!(store.update("file:///a.rs", 2, "fn a() { 1 }"));
        let a = store.get("file:///a.rs").unwrap();
        assert_eq!(
            (a.version, a.text.as_str(), a.language_id.as_str()),
            (2, "fn a() { 1 }", "rust")
        );
        assert!(!store.update("file:///never-opened", 5, "x"), "an update needs an open document");
        assert_eq!(store.len(), 2);

        // Opening again replaces what was there.
        store.open("file:///b.ts", "typescript", 7, "let c;");
        assert_eq!(store.get("file:///b.ts").unwrap().version, 7);
        let uris: Vec<&str> = store.all().map(|document| document.uri.as_str()).collect();
        assert_eq!(uris, ["file:///a.rs", "file:///b.ts"]);

        store.close("file:///a.rs");
        assert!(store.get("file:///a.rs").is_none());
        store.clear();
        assert!(store.is_empty());
    }
}
