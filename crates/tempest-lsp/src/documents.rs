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
    /// How many have it open: two tabs on one file are one document to
    /// the server, which stays open until the last of them closes it.
    pub openers: usize,
}

#[derive(Default)]
pub struct DocumentStore {
    documents: BTreeMap<String, OpenDocument>,
}

impl DocumentStore {
    pub fn new() -> DocumentStore {
        DocumentStore::default()
    }

    /// Note that a document was opened. Returns whether it was not open
    /// before, which is when the server is to be told. Opened again, it
    /// stays as the server knows it and has one more opener.
    pub fn open(&mut self, uri: &str, language_id: &str, version: i64, text: &str) -> bool {
        if let Some(document) = self.documents.get_mut(uri) {
            document.openers += 1;
            return false;
        }
        let document = OpenDocument {
            uri: uri.to_owned(),
            language_id: language_id.to_owned(),
            version,
            text: text.to_owned(),
            openers: 1,
        };
        self.documents.insert(uri.to_owned(), document);
        true
    }

    /// Record a new text of an open document, and return the version it
    /// is recorded as: the one given, or the next after the last if that
    /// is not later (two tabs on one file each count their own). `None`,
    /// and nothing done, if the document is not open.
    pub fn update(&mut self, uri: &str, version: i64, text: &str) -> Option<i64> {
        let document = self.documents.get_mut(uri)?;
        document.version = version.max(document.version + 1);
        document.text = text.to_owned();
        Some(document.version)
    }

    /// One opener closed the document. Returns whether it was the last,
    /// which is when the document is forgotten and the server to be told.
    pub fn close(&mut self, uri: &str) -> bool {
        let Some(document) = self.documents.get_mut(uri) else {
            return false;
        };
        document.openers -= 1;
        if document.openers > 0 {
            return false;
        }
        self.documents.remove(uri);
        true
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

        assert_eq!(store.update("file:///a.rs", 2, "fn a() { 1 }"), Some(2));
        let a = store.get("file:///a.rs").unwrap();
        assert_eq!(
            (a.version, a.text.as_str(), a.language_id.as_str()),
            (2, "fn a() { 1 }", "rust")
        );
        assert_eq!(
            store.update("file:///never-opened", 5, "x"),
            None,
            "an update needs an open document"
        );
        assert_eq!(store.len(), 2);
        let uris: Vec<&str> = store.all().map(|document| document.uri.as_str()).collect();
        assert_eq!(uris, ["file:///a.rs", "file:///b.ts"]);

        assert!(store.close("file:///a.rs"));
        assert!(store.get("file:///a.rs").is_none());
        assert!(!store.close("file:///a.rs"), "it was not open");
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn a_document_opened_twice_is_open_until_both_have_closed_it() {
        let mut store = DocumentStore::new();
        assert!(store.open("file:///a.rs", "rust", 1, "one"));
        assert_eq!(store.update("file:///a.rs", 4, "typed in the first tab"), Some(4));
        // The second tab's text is the file's; the server keeps what it has.
        assert!(!store.open("file:///a.rs", "rust", 1, "one"));
        let a = store.get("file:///a.rs").unwrap();
        assert_eq!((a.version, a.text.as_str(), a.openers), (4, "typed in the first tab", 2));
        assert_eq!(store.len(), 1);
        // Its count of versions starts behind the first tab's: the
        // document's never goes back.
        assert_eq!(store.update("file:///a.rs", 2, "typed in the second"), Some(5));

        assert!(!store.close("file:///a.rs"), "one tab still has it");
        assert_eq!(store.update("file:///a.rs", 3, "still followed"), Some(6));
        assert_eq!(store.get("file:///a.rs").unwrap().text, "still followed");
        assert!(store.close("file:///a.rs"), "the last one");
        assert!(store.is_empty());
    }
}
