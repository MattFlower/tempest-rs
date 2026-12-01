//! Render a markdown file to the page the browser pane shows:
//!
//! ```sh
//! cargo run -p tempest-core --example markdown -- notes.md > notes.html
//! ```

fn main() {
    let path = std::env::args().nth(1).expect("usage: markdown <file.md>");
    let markdown = std::fs::read_to_string(&path).expect("read the file");
    let title = path.rsplit('/').next().unwrap_or(&path);
    print!("{}", tempest_core::markdown::build_markdown_html(&markdown, title));
}
