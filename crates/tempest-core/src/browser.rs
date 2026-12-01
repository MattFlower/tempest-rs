//! The browser pane's rules that need no page to be decided: what a
//! failed navigation is called and what is shown for it, where a page may
//! go, what is a download, and what a downloaded file is named.

use std::path::{Path, PathBuf};

use crate::url_utils::{host_of, is_navigable};

/// Why a page could not be gone to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// No such host: the name could not be looked up.
    HostNotFound,
    /// The host is there and would not take the connection.
    Refused,
    /// This machine has no network.
    Offline,
    TimedOut,
    /// The secure connection could not be made, or its certificate is bad.
    Insecure,
    /// A local file that is not there, or may not be read.
    NoSuchFile,
    Other,
}

/// What a navigation's error means, from its `NSError` domain and code.
/// `None` for the errors that are not failures to tell anyone of: a load
/// that was stopped, or one that turned into a download.
pub fn classify_failure(domain: &str, code: i64) -> Option<FailureKind> {
    match (domain, code) {
        // Stopped, by the user or by another navigation.
        ("NSURLErrorDomain", -999) => None,
        // "Frame load interrupted" (the response became a download), and
        // "plug-in handled load".
        ("WebKitErrorDomain", 102 | 204) => None,
        ("NSURLErrorDomain", -1003 | -1006) => Some(FailureKind::HostNotFound),
        ("NSURLErrorDomain", -1004) => Some(FailureKind::Refused),
        ("NSURLErrorDomain", -1005 | -1009 | -1018 | -1020) => Some(FailureKind::Offline),
        ("NSURLErrorDomain", -1001) => Some(FailureKind::TimedOut),
        ("NSURLErrorDomain", -1206..=-1200) => Some(FailureKind::Insecure),
        ("NSURLErrorDomain", -1102..=-1100) => Some(FailureKind::NoSuchFile),
        ("NSCocoaErrorDomain", 257 | 260) => Some(FailureKind::NoSuchFile),
        _ => Some(FailureKind::Other),
    }
}

/// Text made safe to put in a page, between tags or in a quoted attribute.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// The heading of a failure's page, which is also its tab's name.
pub fn failure_heading(kind: FailureKind, url: &str) -> String {
    let host = host_of(url).unwrap_or(url);
    match kind {
        FailureKind::HostNotFound => format!("Can\u{2019}t find {host}"),
        FailureKind::Refused => format!("Can\u{2019}t connect to {host}"),
        FailureKind::Offline => "No internet connection".to_owned(),
        FailureKind::TimedOut => format!("{host} took too long to answer"),
        FailureKind::Insecure => format!("Can\u{2019}t connect securely to {host}"),
        FailureKind::NoSuchFile => "Can\u{2019}t open the file".to_owned(),
        FailureKind::Other => "Can\u{2019}t open the page".to_owned(),
    }
}

/// The page shown in place of one that could not be gone to: what went
/// wrong, the address, and a link that tries it again. `detail` is the
/// system's own words for the error. Everything from outside is escaped,
/// and only an address the pane would go to becomes a link.
pub fn failure_page(kind: FailureKind, url: &str, detail: &str) -> String {
    let host = escape_html(host_of(url).unwrap_or(url));
    let heading = escape_html(&failure_heading(kind, url));
    let explanation = match kind {
        FailureKind::HostNotFound => format!(
            "The server at <strong>{host}</strong> can\u{2019}t be found because the DNS lookup \
             failed. Check the address for typos, or verify your network connection."
        ),
        FailureKind::Refused => format!(
            "<strong>{host}</strong> refused the connection. Check that the server is running \
             and that the port is right."
        ),
        FailureKind::Offline => {
            "This computer is not connected to the internet, or the connection was lost.".to_owned()
        }
        FailureKind::TimedOut => format!(
            "<strong>{host}</strong> did not answer in time. It may be busy, or unreachable \
             from this network."
        ),
        FailureKind::Insecure => format!(
            "A secure connection to <strong>{host}</strong> could not be made, or its \
             certificate could not be trusted."
        ),
        FailureKind::NoSuchFile => "The file is not there any more, or may not be read.".to_owned(),
        FailureKind::Other => "The page could not be loaded.".to_owned(),
    };
    let retry = if is_navigable(url) {
        format!("<a class=\"retry\" id=\"retry\" href=\"{}\">Try Again</a>", escape_html(url))
    } else {
        String::new()
    };
    let (detail, address) = (escape_html(detail), escape_html(url));
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<title>{heading}</title>
<style>
  * {{ margin: 0; padding: 0; box-sizing: border-box; }}
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #1a1a2e;
    color: #e0e0e0;
    display: flex;
    align-items: center;
    justify-content: center;
    min-height: 100vh;
    padding: 2rem;
  }}
  .container {{ max-width: 480px; text-align: center; }}
  h1 {{ font-size: 1.25rem; font-weight: 600; margin-bottom: 0.75rem; color: #ffffff; }}
  .detail {{ color: #999; font-size: 0.85rem; line-height: 1.5; margin-bottom: 1.5rem; }}
  .retry {{
    display: inline-block;
    padding: 0.4rem 1rem;
    border-radius: 6px;
    background: rgba(255,255,255,0.1);
    color: #ffffff;
    font-size: 0.85rem;
    text-decoration: none;
  }}
  .retry:hover {{ background: rgba(255,255,255,0.18); }}
  .error-code {{
    font-family: ui-monospace, SFMono-Regular, "SF Mono", Menlo, monospace;
    color: #777;
    font-size: 0.75rem;
    margin-top: 1.5rem;
    overflow-wrap: anywhere;
  }}
</style>
</head>
<body>
  <div class="container">
    <h1>{heading}</h1>
    <p class="detail">{explanation}</p>
    {retry}
    <p class="error-code">{detail}<br>{address}</p>
  </div>
</body>
</html>"#
    )
}

/// The scheme of an address, in lower case.
fn scheme_of(url: &str) -> Option<String> {
    let (scheme, _) = url.trim().split_once(':')?;
    let valid = scheme.chars().next().is_some_and(|first| first.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then(|| scheme.to_ascii_lowercase())
}

/// Whether a page, or a frame in it, may go to an address by itself:
/// web pages, files, and what pages make for their own frames. An address
/// for another program (`mailto:`, an app's own scheme) goes nowhere.
pub fn page_may_go_to(url: &str) -> bool {
    matches!(scheme_of(url).as_deref(), Some("http" | "https" | "file" | "about" | "data" | "blob"))
}

/// Whether a link that asks for a new window is followed in the pane it
/// is in: to a web page always, to a file only from a file being shown,
/// and never to a script or another program's address.
pub fn opens_in_pane(target: &str, from: &str) -> bool {
    match scheme_of(target).as_deref() {
        Some("http" | "https") => true,
        Some("file") => scheme_of(from).as_deref() == Some("file"),
        _ => false,
    }
}

/// Whether a response is saved rather than shown: one its server says is
/// an attachment, or one for the whole page that the page cannot show.
pub fn is_download(
    can_be_shown: bool,
    for_main_frame: bool,
    content_disposition: Option<&str>,
) -> bool {
    let attachment = content_disposition
        .is_some_and(|value| value.trim_start().to_ascii_lowercase().starts_with("attachment"));
    attachment || (for_main_frame && !can_be_shown)
}

/// A name for a downloaded file that is only ever a name: the last part
/// of what was suggested, without separators or control characters, never
/// hidden, never empty.
pub fn download_file_name(suggested: &str) -> String {
    let last = suggested.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|character| if character == ':' || character.is_control() { '_' } else { character })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    // Long names are cut, keeping what is after the last dot.
    let cleaned: String = if cleaned.chars().count() > 200 {
        let (stem, extension) = split_extension(cleaned);
        let kept: String = stem.chars().take(200 - extension.chars().count().min(40)).collect();
        format!("{kept}{}", extension.chars().take(40).collect::<String>())
    } else {
        cleaned.to_owned()
    };
    if cleaned.is_empty() { "download".to_owned() } else { cleaned }
}

/// A name as what comes before its extension, and the extension with its
/// dot (`.tar.gz` counts as one).
fn split_extension(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.').filter(|dot| *dot > 0) else {
        return (name, "");
    };
    let stem = &name[..dot];
    match stem.rfind('.').filter(|inner| *inner > 0 && stem[*inner..] == *".tar") {
        Some(inner) => (&name[..inner], &name[inner..]),
        None => (stem, &name[dot..]),
    }
}

/// Where a download is saved in `dir`: under the name suggested, or with
/// ` (1)`, ` (2)`… before its extension when that name is taken, so that
/// nothing is ever written over.
pub fn unique_download_path(dir: &Path, suggested: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = download_file_name(suggested);
    let first = dir.join(&name);
    if !taken(&first) {
        return first;
    }
    let (stem, extension) = split_extension(&name);
    (1u32..)
        .map(|number| dir.join(format!("{stem} ({number}){extension}")))
        .find(|path| !taken(path))
        .unwrap_or(first)
}

/// The path with the home directory written as `~`, for telling the user.
pub fn path_for_display(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sorted_into_what_went_wrong() {
        let url = "NSURLErrorDomain";
        assert_eq!(classify_failure(url, -1003), Some(FailureKind::HostNotFound));
        assert_eq!(classify_failure(url, -1006), Some(FailureKind::HostNotFound));
        assert_eq!(classify_failure(url, -1004), Some(FailureKind::Refused));
        assert_eq!(classify_failure(url, -1009), Some(FailureKind::Offline));
        assert_eq!(classify_failure(url, -1005), Some(FailureKind::Offline));
        assert_eq!(classify_failure(url, -1001), Some(FailureKind::TimedOut));
        assert_eq!(classify_failure(url, -1202), Some(FailureKind::Insecure));
        assert_eq!(classify_failure(url, -1200), Some(FailureKind::Insecure));
        assert_eq!(classify_failure(url, -1100), Some(FailureKind::NoSuchFile));
        assert_eq!(classify_failure(url, -1002), Some(FailureKind::Other));
        assert_eq!(classify_failure("SomethingElse", 7), Some(FailureKind::Other));
    }

    #[test]
    fn a_stopped_load_and_a_download_are_not_failures() {
        assert_eq!(classify_failure("NSURLErrorDomain", -999), None);
        assert_eq!(classify_failure("WebKitErrorDomain", 102), None);
        // The same numbers elsewhere mean something else.
        assert_eq!(classify_failure("WebKitErrorDomain", -999), Some(FailureKind::Other));
    }

    #[test]
    fn the_failure_page_names_the_host_and_links_back_to_the_address() {
        let page = failure_page(
            FailureKind::HostNotFound,
            "http://no-such-host.invalid/a?b=1&c=2",
            "A server with the specified hostname could not be found.",
        );
        assert!(page.contains("<h1>Can\u{2019}t find no-such-host.invalid</h1>"));
        assert!(page.contains("<title>Can\u{2019}t find no-such-host.invalid</title>"));
        assert!(page.contains("href=\"http://no-such-host.invalid/a?b=1&amp;c=2\""));
        assert!(page.contains("A server with the specified hostname could not be found."));
        let refused = failure_page(FailureKind::Refused, "http://127.0.0.1:9/", "refused");
        assert!(refused.contains("Can\u{2019}t connect to 127.0.0.1"));
    }

    #[test]
    fn nothing_in_the_address_or_the_error_becomes_markup() {
        let url = "http://x.invalid/\"><script>alert(1)</script>";
        let page = failure_page(FailureKind::Other, url, "<img src=x onerror='boom()'>");
        assert!(!page.contains("<script>"));
        assert!(!page.contains("<img"));
        assert!(!page.contains("onerror='"));
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(page.contains("href=\"http://x.invalid/&quot;&gt;&lt;script&gt;"));
        // A host that is markup is escaped where it is named, too.
        let page = failure_page(FailureKind::HostNotFound, "http://<b>/", "");
        assert!(!page.contains("<b>"));
    }

    #[test]
    fn only_an_address_the_pane_goes_to_is_offered_again() {
        let page = failure_page(FailureKind::Other, "javascript:alert(1)", "");
        assert!(!page.contains("href="));
        assert!(!page.contains("Try Again"));
        assert!(
            failure_page(FailureKind::NoSuchFile, "file:///tmp/gone.html", "")
                .contains("href=\"file:///tmp/gone.html\"")
        );
    }

    #[test]
    fn a_page_goes_to_pages_and_not_to_other_programs() {
        for url in ["https://example.com", "HTTP://example.com", "about:blank", "blob:x", "data:,"]
        {
            assert!(page_may_go_to(url), "{url}");
        }
        for url in ["mailto:a@example.com", "javascript:alert(1)", "zoommtg://x", "no scheme", ""] {
            assert!(!page_may_go_to(url), "{url}");
        }
    }

    #[test]
    fn a_new_window_is_followed_only_to_a_page() {
        assert!(opens_in_pane("https://example.com/a", "https://example.com/"));
        assert!(opens_in_pane("http://127.0.0.1:8000/", "file:///tmp/a.html"));
        assert!(opens_in_pane("file:///tmp/b.html", "file:///tmp/a.html"));
        assert!(!opens_in_pane("file:///etc/passwd", "https://example.com/"));
        assert!(!opens_in_pane("javascript:alert(1)", "https://example.com/"));
        assert!(!opens_in_pane("about:blank", "https://example.com/"));
        assert!(!opens_in_pane("", "https://example.com/"));
    }

    #[test]
    fn what_cannot_be_shown_or_is_an_attachment_is_a_download() {
        assert!(!is_download(true, true, None));
        assert!(!is_download(true, true, Some("inline; filename=a.pdf")));
        assert!(is_download(true, true, Some("attachment; filename=a.pdf")));
        assert!(is_download(true, false, Some(" Attachment")));
        assert!(is_download(false, true, None));
        // A frame that cannot show what it was given is left as it is.
        assert!(!is_download(false, false, None));
    }

    #[test]
    fn a_download_is_named_by_a_name_alone() {
        assert_eq!(download_file_name("report.pdf"), "report.pdf");
        assert_eq!(download_file_name("../../etc/passwd"), "passwd");
        assert_eq!(download_file_name("C:\\Users\\x\\a.txt"), "a.txt");
        assert_eq!(download_file_name(".zshrc"), "zshrc");
        assert_eq!(download_file_name("a:b\n.txt"), "a_b_.txt");
        assert_eq!(download_file_name(""), "download");
        assert_eq!(download_file_name(".."), "download");
        assert_eq!(download_file_name("dir/"), "download");
        let long = format!("{}.pdf", "a".repeat(400));
        let name = download_file_name(&long);
        assert!(name.chars().count() <= 200 && name.ends_with(".pdf"));
    }

    #[test]
    fn a_download_never_takes_a_name_in_use() {
        let dir = Path::new("/d");
        let none = |_: &Path| false;
        assert_eq!(unique_download_path(dir, "a.txt", none), Path::new("/d/a.txt"));
        let taken = |path: &Path| {
            ["/d/a.txt", "/d/a (1).txt", "/d/b.tar.gz", "/d/README"]
                .contains(&path.to_str().unwrap())
        };
        assert_eq!(unique_download_path(dir, "a.txt", taken), Path::new("/d/a (2).txt"));
        assert_eq!(unique_download_path(dir, "b.tar.gz", taken), Path::new("/d/b (1).tar.gz"));
        assert_eq!(unique_download_path(dir, "README", taken), Path::new("/d/README (1)"));
        assert_eq!(unique_download_path(dir, "x/../a.txt", taken), Path::new("/d/a (2).txt"));
    }

    #[test]
    fn a_saved_file_is_told_of_from_home() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            path_for_display(Path::new("/Users/someone/Downloads/a.txt"), home),
            "~/Downloads/a.txt"
        );
        assert_eq!(path_for_display(Path::new("/tmp/a.txt"), home), "/tmp/a.txt");
    }
}
