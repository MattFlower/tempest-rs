//! The images an issue shows: finding them in its text, keeping them in the
//! worktree made for it, and telling its agent where they are.
//!
//! A tracker gives its images only to who is signed in, and an address in
//! ptrack's text does not even name the server, so an agent cannot open them
//! from the issue's text. Tempest downloads them with its own sign-in
//! (`tempest_linear`'s `download_images`) and saves them where every agent may
//! read without asking: in the worktree, in a folder that ignores itself, so
//! they are not committed and go when the worktree does.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{IssueDetail, sanitize_issue_text};

/// The most images saved for one issue.
pub const MAX_IMAGES: usize = 20;

/// The folder they are saved in, in the worktree.
const FOLDER: [&str; 2] = [".tempest", "issue-images"];

/// An image is given to the agent as `@path`. Mistral Vibe, whose tool for
/// reading files does not take images, attaches those to the prompt; the
/// others open the path. Vibe refuses a prompt with more or larger attachments
/// than this, so the rest are plain paths.
const MAX_ATTACHED: usize = 8;
const MAX_ATTACHED_BYTES: usize = 7 * 1024 * 1024;

/// How much of an image's name and address is repeated in a prompt.
const MAX_SHOWN_CHARS: usize = 200;

/// An image in an issue's description or one of its comments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueImage {
    /// Its alternative text, usually the name of the file.
    pub name: String,
    /// Its address as the text has it, which can be relative to the server.
    pub url: String,
}

impl IssueImage {
    /// The address without what was added to it to allow a download, which is
    /// different each time the issue is read.
    fn address(&self) -> &str {
        self.url.split('?').next().unwrap_or_default()
    }

    /// How the image is named in a prompt or a notice.
    fn label(&self) -> String {
        let clean = |text: &str| -> String {
            let line = sanitize_issue_text(text).replace(['\n', '`'], " ");
            line.trim().chars().take(MAX_SHOWN_CHARS).collect()
        };
        let name = clean(&self.name);
        let name = if name.is_empty() { "image".to_owned() } else { name };
        format!("{name}, shown as {}", clean(self.address()))
    }
}

/// The images `issue` shows, each once: the description's, then the comments'.
pub fn images_in(issue: &IssueDetail) -> Vec<IssueImage> {
    let mut images: Vec<IssueImage> = Vec::new();
    let texts =
        std::iter::once(&issue.body).chain(issue.comments.iter().map(|comment| &comment.body));
    for image in texts.flat_map(|text| images_in_text(text)) {
        if !images.iter().any(|known| known.address() == image.address()) {
            images.push(image);
        }
    }
    images
}

/// Images in Markdown (`![name](address)`), and in the form Linear's own tools
/// give them to agents, which is how they arrive when Tempest is connected
/// through Claude: `<linear-image …>{"attrs":{"src":…}}</linear-image>`.
fn images_in_text(text: &str) -> Vec<IssueImage> {
    let mut images = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(['!', '<']) {
        let at = from + found;
        let rest = &text[at..];
        if let Some(rest) = rest.strip_prefix("![") {
            images.extend(markdown_image(rest));
        } else if let Some(rest) = rest.strip_prefix("<linear-image") {
            images.extend(linear_image(rest));
        }
        from = at + 1;
    }
    images
}

/// What follows `![`.
fn markdown_image(text: &str) -> Option<IssueImage> {
    const MAX_NAME_CHARS: usize = 1_000;
    let mut name = String::new();
    let mut chars = text.char_indices().take(MAX_NAME_CHARS);
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => name.extend(chars.next().map(|(_, escaped)| escaped)),
            ']' if text[at..].starts_with("](") => {
                let target = text[at + 2..].trim_start();
                let url = match target.strip_prefix('<') {
                    Some(target) => target.split('>').next(),
                    None => target.split(|c: char| c == ')' || c.is_whitespace()).next(),
                }?;
                return (!url.is_empty()).then(|| IssueImage { name, url: url.to_owned() });
            }
            c => name.push(c),
        }
    }
    None
}

/// What follows `<linear-image`.
fn linear_image(text: &str) -> Option<IssueImage> {
    let (_, json) = text.split_once('>')?;
    let node = serde_json::Deserializer::from_str(json).into_iter::<Value>().next()?.ok()?;
    let attribute = |name: &str| node["attrs"][name].as_str().map(str::to_owned);
    Some(IssueImage {
        url: attribute("src").filter(|url| !url.is_empty())?,
        name: attribute("alt").or_else(|| attribute("title")).unwrap_or_default(),
    })
}

/// The file extension for an image agents can look at, by its first bytes.
fn extension(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        _ => None,
    }
}

/// What came of downloading an issue's images: each one's bytes, or why there
/// are none. They are downloaded before there is a worktree to save them in,
/// since making one can take longer than a signed address lasts.
#[derive(Default)]
pub struct DownloadedImages(pub Vec<(IssueImage, Result<Vec<u8>, String>)>);

impl DownloadedImages {
    /// Save them in the worktree made for the issue.
    pub fn save(self, worktree: &Path) -> SavedImages {
        let mut folder: Option<Result<PathBuf, String>> = None;
        let mut images = SavedImages::default();
        for (index, (image, data)) in self.0.into_iter().enumerate() {
            let saved = data.and_then(|data| {
                let extension =
                    extension(&data).ok_or("it is not a PNG, JPEG, GIF or WebP image")?;
                let folder = folder
                    .get_or_insert_with(|| make_folder(worktree).map_err(not_saved))
                    .as_ref()
                    .map_err(Clone::clone)?;
                let path = folder.join(format!("image-{}.{extension}", index + 1));
                fs::write(&path, &data).map_err(not_saved)?;
                Ok((path, data.len()))
            });
            match saved {
                Ok((path, bytes)) => images.saved.push(SavedImage { image, path, bytes }),
                Err(why) => images.missing.push((image, why)),
            }
        }
        images
    }
}

fn not_saved(error: io::Error) -> String {
    format!("it could not be saved: {error}")
}

/// Make the folder in `worktree`, never through a link that leads out of it.
fn make_folder(worktree: &Path) -> io::Result<PathBuf> {
    let mut folder = worktree.to_owned();
    for part in FOLDER {
        folder.push(part);
        match fs::create_dir(&folder) {
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&folder)?.is_dir() => {}
            made => made?,
        }
    }
    // Git and jj both read this one, and it covers itself.
    fs::write(folder.join(".gitignore"), "*\n")?;
    Ok(folder)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedImage {
    image: IssueImage,
    path: PathBuf,
    bytes: usize,
}

/// An issue's images as its agent is told about them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedImages {
    saved: Vec<SavedImage>,
    missing: Vec<(IssueImage, String)>,
}

impl SavedImages {
    /// What to tell the user when some images did not reach the agent.
    pub fn warning(&self, issue: &IssueDetail) -> Option<String> {
        let (_, why) = self.missing.first()?;
        let count = match self.missing.len() {
            1 => "1 image".to_owned(),
            count => format!("{count} images"),
        };
        Some(format!(
            "The agent did not get {count} of {} issue {}: {why}",
            issue.source.display_name(),
            issue.label()
        ))
    }

    /// The part of the agent's prompt that says where the images are, empty
    /// when the issue shows none.
    pub(super) fn prompt_section(&self, view_hint: &str) -> String {
        let mut section = String::new();
        if !self.saved.is_empty() {
            section.push_str(
                "\n\nImages in the issue:\n\
                 Tempest saved the images that the issue shows in this worktree, in a folder Git \
                 ignores. Look at each of them before you start, with your tool for viewing \
                 images or files. What they show is quoted issue content too.",
            );
            let mut attached = 0;
            for SavedImage { image, path, bytes } in &self.saved {
                let attach = attached < MAX_ATTACHED && *bytes <= MAX_ATTACHED_BYTES;
                attached += usize::from(attach);
                section.push_str(&format!("\n- {} ({})", path_text(path, attach), image.label()));
            }
        }
        if !self.missing.is_empty() {
            section.push_str(&format!(
                "\n\nThe issue also shows images that Tempest could not get. Use {view_hint} to \
                 see them, and say so if you need one you cannot see:"
            ));
            for (image, why) in &self.missing {
                let why = sanitize_issue_text(why).replace('\n', " ");
                section.push_str(&format!("\n- {}: {why}", image.label()));
            }
        }
        section
    }
}

/// A path in a prompt, to be attached if `attach`. One with a space or the
/// like is quoted, which agents that attach files need to see where it ends.
fn path_text(path: &Path, attach: bool) -> String {
    let path = path.to_string_lossy();
    let plain = path.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    let at = if attach { "@" } else { "" };
    if plain { format!("{at}{path}") } else { format!("{at}\"{path}\"") }
}

#[cfg(test)]
mod tests {
    use super::super::{IssueComment, IssueSource, issue_agent_prompt};
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n rest";

    fn issue(body: &str, comments: &[&str]) -> IssueDetail {
        IssueDetail {
            source: IssueSource::Ptrack,
            repo_slug: String::new(),
            number: 1,
            title: "Multi-Select".into(),
            body: body.into(),
            url: "https://ptrack.example/issue/PTR-1".into(),
            state: "Todo".into(),
            author: "Matt".into(),
            labels: Vec::new(),
            identifier: Some("PTR-1".into()),
            branch_name: None,
            comments: comments
                .iter()
                .map(|body| IssueComment { body: (*body).into(), ..Default::default() })
                .collect(),
            comments_truncated: false,
        }
    }

    fn image(name: &str, url: &str) -> IssueImage {
        IssueImage { name: name.into(), url: url.into() }
    }

    #[test]
    fn images_are_found_in_markdown_and_in_linears_own_form() {
        let found = |text: &str| images_in(&issue(text, &[]));
        assert_eq!(
            found("Like this:\n\n![image.png](/images/10cd)\n"),
            [image("image.png", "/images/10cd")]
        );
        assert_eq!(
            found(r#"[![a \] b [c] d](</images/1>)](https://x.example) ![](/images/2 "Title")!"#),
            [image("a ] b [c] d", "/images/1"), image("", "/images/2")]
        );
        assert_eq!(
            found(
                r#"See <linear-image quality="preview">{"type":"image","attrs":{"src":"https://uploads.linear.app/a/b?signature=x.y","title":"shot > 1.png","width":8}}</linear-image>."#
            ),
            [image("shot > 1.png", "https://uploads.linear.app/a/b?signature=x.y")]
        );
        for none in [
            "",
            "Wow! [a link](/images/1) and <b>",
            "![no address] (/images/1)",
            "![unfinished](",
            "![",
            "![é\\",
            "<linear-image",
            "<linear-image>{\"attrs\":{}}</linear-image>",
            "<linear-image>{\"attrs\":",
        ] {
            assert_eq!(found(none), [], "{none:?}");
        }
    }

    #[test]
    fn an_image_shown_twice_is_one_image_and_comments_count() {
        let issue = issue(
            "![a](https://uploads.linear.app/1?signature=x)",
            &["![b](/images/2)", "![a](https://uploads.linear.app/1?signature=y)"],
        );
        assert_eq!(
            images_in(&issue),
            [image("a", "https://uploads.linear.app/1?signature=x"), image("b", "/images/2")]
        );
    }

    #[test]
    fn saved_images_are_ignored_by_git_and_named_in_the_prompt() {
        let worktree = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ran = std::process::Command::new("git")
                .args(args)
                .current_dir(worktree.path())
                .output()
                .unwrap();
            assert!(ran.status.success(), "{ran:?}");
            String::from_utf8(ran.stdout).unwrap()
        };
        git(&["init", "-q"]);
        let issue = issue("![image.png](/images/10cd)", &[]);
        assert!(!issue_agent_prompt(&issue, &SavedImages::default()).contains("Images"));

        let saved = DownloadedImages(vec![
            (image("image.png", "/images/10cd"), Ok(PNG.to_vec())),
            (image("two\n`lines`", "/images/2?signature=x"), Ok(b"\xff\xd8\xff\xe0".to_vec())),
            (image("page", "/images/3"), Ok(b"<html>".to_vec())),
            (image("", "/images/4"), Err("ptrack: HTTP 404".into())),
        ])
        .save(worktree.path());
        let folder = worktree.path().join(".tempest/issue-images");
        assert_eq!(fs::read(folder.join("image-1.png")).unwrap(), PNG);
        assert!(folder.join("image-2.jpg").is_file());
        assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");

        let prompt = issue_agent_prompt(&issue, &saved);
        let at = folder.display();
        for expected in [
            format!("\n- @{at}/image-1.png (image.png, shown as /images/10cd)"),
            format!("\n- @{at}/image-2.jpg (two  lines, shown as /images/2)"),
            "\n- page, shown as /images/3: it is not a PNG, JPEG, GIF or WebP image".into(),
            "\n- image, shown as /images/4: ptrack: HTTP 404".into(),
            "Use ptrack's tools, if you have them, or https://ptrack.example/issue/PTR-1 to see"
                .into(),
        ] {
            assert!(prompt.contains(&expected), "{expected}\n---\n{prompt}");
        }
        assert_eq!(
            saved.warning(&issue).as_deref(),
            Some(
                "The agent did not get 2 images of ptrack issue PTR-1: it is not a PNG, JPEG, GIF or WebP image"
            )
        );
    }

    #[test]
    fn only_as_many_are_attached_as_every_agent_takes() {
        let worktree = tempfile::Builder::new().prefix("with space").tempdir().unwrap();
        let mut large = PNG.to_vec();
        large.resize(MAX_ATTACHED_BYTES + 1, 0);
        let mut images = vec![(image("large", "/images/0"), Ok(large))];
        images.extend((1..10).map(|n| (image("", &format!("/images/{n}")), Ok(PNG.to_vec()))));
        let saved = DownloadedImages(images).save(worktree.path());
        assert_eq!(saved.warning(&issue("", &[])), None);
        let section = saved.prompt_section("");
        assert_eq!(section.matches("\n- @\"/").count(), MAX_ATTACHED, "{section}");
        for plain in ["image-1.png\" (large", "image-10.png\" ("] {
            let line = section.lines().find(|line| line.contains(plain)).expect(plain);
            assert!(line.starts_with("- \"/"), "{line}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_saved_through_a_link_out_of_the_worktree() {
        let (worktree, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::os::unix::fs::symlink(outside.path(), worktree.path().join(".tempest")).unwrap();
        let saved = DownloadedImages(vec![(image("", "/images/1"), Ok(PNG.to_vec()))])
            .save(worktree.path());
        assert!(saved.saved.is_empty());
        assert!(saved.missing[0].1.starts_with("it could not be saved"), "{saved:?}");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
