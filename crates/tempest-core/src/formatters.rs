//! Formatting a file with the project's own formatter: which one applies,
//! how to run it, and what the settings say about formatting on save.
//!
//! Each formatter is an external program fed the text on standard input.
//! Running one blocks, so do it off the main thread.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::{
    AppConfig, EditorSaveActionsConfig, FormattingConfig, LanguageFormattingConfig, RepoSettings,
};
use crate::editorconfig;

/// What is being formatted.
#[derive(Clone, Copy, Debug)]
pub struct FormatContext<'a> {
    pub file_path: &'a str,
    pub worktree_path: Option<&'a str>,
    /// Tempest's language id, as [`crate::files::infer_language`] gives it.
    pub language_id: &'a str,
    pub content: &'a str,
    pub tab_size: u32,
    pub insert_spaces: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatResult {
    /// The whole text, formatted.
    FullText(String),
    /// Already formatted.
    Noop,
    Error(String),
}

/// How a formatter decides whether a file is its to format.
#[derive(Clone, Copy, Debug)]
enum Applies {
    /// Whenever the program is installed.
    Installed,
    /// When one of these files is found between the file and the worktree.
    ConfigFile(&'static [&'static str]),
    /// As [`Applies::ConfigFile`], or when a file of this name contains one
    /// of the markers (a `[tool.x]` table in `pyproject.toml`).
    ConfigOrMarker(&'static [&'static str], &'static str, &'static [&'static str]),
    /// Prettier: a config file, or a `prettier` key in `package.json`.
    Prettier,
}

#[derive(Clone, Copy, Debug)]
pub struct Provider {
    pub id: &'static str,
    pub display_name: &'static str,
    pub languages: &'static [&'static str],
    /// The program to run.
    binary: &'static str,
    /// Prefer the project's own copy in `node_modules/.bin`.
    prefer_project: bool,
    applies: Applies,
    pub install_hint: &'static str,
}

impl Provider {
    pub fn binary(&self) -> &'static str {
        self.binary
    }

    pub fn prefer_project(&self) -> bool {
        self.prefer_project
    }
}

/// What a remote host probe needs to look up for a given `language_id`:
/// - `exist_names`: config filenames whose mere existence matters
/// - `read_names`: filenames whose head (up to 64 KiB) must be read
/// - `binaries`: `(binary_name, prefer_project_node_modules)` candidates
#[derive(Clone, Debug, Default)]
pub struct HostProbeSpec {
    pub exist_names: Vec<&'static str>,
    pub read_names: Vec<&'static str>,
    pub binaries: Vec<(&'static str, bool)>,
}

/// Files and binaries a remote host must probe for `language_id` (plus
/// `.editorconfig`, always included in `read_names`).
pub fn host_probe_spec(language_id: &str) -> HostProbeSpec {
    let mut spec = HostProbeSpec::default();
    spec.read_names.push(".editorconfig");
    let push_unique = |list: &mut Vec<&'static str>, name: &'static str| {
        if !list.contains(&name) {
            list.push(name);
        }
    };
    for provider in PROVIDERS.iter().filter(|p| p.languages.contains(&language_id)) {
        if !spec.binaries.iter().any(|(b, _)| *b == provider.binary) {
            spec.binaries.push((provider.binary, provider.prefer_project));
        }
        match provider.applies {
            Applies::Installed => {}
            Applies::ConfigFile(names) => {
                for &name in names {
                    push_unique(&mut spec.exist_names, name);
                }
            }
            Applies::ConfigOrMarker(names, marked, _) => {
                for &name in names {
                    push_unique(&mut spec.exist_names, name);
                }
                push_unique(&mut spec.read_names, marked);
            }
            Applies::Prettier => {
                for &name in PRETTIER_CONFIGS {
                    push_unique(&mut spec.exist_names, name);
                }
                push_unique(&mut spec.read_names, "package.json");
            }
        }
    }
    spec
}

const PRETTIER_CONFIGS: &[&str] = &[
    ".prettierrc",
    ".prettierrc.json",
    ".prettierrc.json5",
    ".prettierrc.yaml",
    ".prettierrc.yml",
    ".prettierrc.toml",
    ".prettierrc.js",
    ".prettierrc.cjs",
    ".prettierrc.mjs",
    ".prettierrc.ts",
    ".prettierrc.mts",
    ".prettierrc.cts",
    "prettier.config.js",
    "prettier.config.cjs",
    "prettier.config.mjs",
    "prettier.config.ts",
    "prettier.config.mts",
    "prettier.config.cts",
];

/// Every formatter, in the order they are tried: those that need the
/// project to have opted in come first.
pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "prettier",
        display_name: "Prettier",
        languages: &[
            "javascript",
            "javascriptreact",
            "typescript",
            "typescriptreact",
            "json",
            "jsonc",
            "json5",
            "html",
            "css",
            "scss",
            "less",
            "markdown",
            "yaml",
            "graphql",
            "vue",
            "handlebars",
        ],
        binary: "prettier",
        prefer_project: true,
        applies: Applies::Prettier,
        install_hint: "Install Prettier in your project: npm install --save-dev prettier (or globally: npm install -g prettier)",
    },
    Provider {
        id: "ruff",
        display_name: "Ruff",
        languages: &["python"],
        binary: "ruff",
        prefer_project: false,
        applies: Applies::ConfigOrMarker(
            &["ruff.toml", ".ruff.toml"],
            "pyproject.toml",
            &["[tool.ruff]", "[tool.ruff."],
        ),
        install_hint: "Install Ruff: pip install ruff (or uv tool install ruff)",
    },
    Provider {
        id: "black",
        display_name: "Black",
        languages: &["python"],
        binary: "black",
        prefer_project: false,
        applies: Applies::ConfigOrMarker(&[], "pyproject.toml", &["[tool.black]"]),
        install_hint: "Install Black: pip install black",
    },
    Provider {
        id: "clang-format",
        display_name: "clang-format",
        languages: &["c", "cpp", "objective-c", "objective-cpp", "cuda"],
        binary: "clang-format",
        prefer_project: false,
        applies: Applies::ConfigFile(&[".clang-format", "_clang-format"]),
        install_hint: "Install clang-format: brew install clang-format",
    },
    Provider {
        id: "gofmt",
        display_name: "gofmt",
        languages: &["go"],
        binary: "gofmt",
        prefer_project: false,
        applies: Applies::Installed,
        install_hint: "Install Go: https://go.dev/dl/",
    },
    Provider {
        id: "rustfmt",
        display_name: "rustfmt",
        languages: &["rust"],
        binary: "rustfmt",
        prefer_project: false,
        applies: Applies::Installed,
        install_hint: "Install rustfmt: rustup component add rustfmt",
    },
    Provider {
        id: "dart-format",
        display_name: "dart format",
        languages: &["dart"],
        binary: "dart",
        prefer_project: false,
        applies: Applies::Installed,
        install_hint: "Install Dart: https://dart.dev/get-dart",
    },
    Provider {
        id: "terraform-fmt",
        display_name: "terraform fmt",
        languages: &["hcl", "terraform"],
        binary: "terraform",
        prefer_project: false,
        applies: Applies::Installed,
        install_hint: "Install Terraform: https://developer.hashicorp.com/terraform/install",
    },
    Provider {
        id: "shfmt",
        display_name: "shfmt",
        languages: &["shell", "shellscript", "bash"],
        binary: "shfmt",
        prefer_project: false,
        applies: Applies::Installed,
        install_hint: "Install shfmt: brew install shfmt (or go install mvdan.cc/sh/v3/cmd/shfmt@latest)",
    },
];

/// Languages that have a language server recipe and can therefore offer LSP
/// as a formatting provider. Matches tempest2's `LSP_SUPPORTED_LANGUAGES`.
pub const LSP_SUPPORTED_LANGUAGES: &[&str] = &[
    "typescript",
    "javascript",
    "typescriptreact",
    "javascriptreact",
    "python",
    "html",
    "css",
    "scss",
    "less",
    "json",
    "jsonc",
    "shell",
    "yaml",
    "dockerfile",
    "rust",
    "lua",
    "c",
    "cpp",
    "markdown",
    "go",
    "java",
];

/// The languages offered in Settings for per-language formatter selection.
/// Matches tempest2's `COMMON_LANGUAGES`.
pub const COMMON_LANGUAGES: &[&str] = &[
    "typescript",
    "javascript",
    "typescriptreact",
    "javascriptreact",
    "python",
    "go",
    "rust",
    "json",
    "html",
    "css",
    "markdown",
    "yaml",
    "shell",
    "c",
    "cpp",
];

/// Whether any currently running language server for a language advertises
/// `documentFormattingProvider`, used when listing eligible formatters in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspFormattingSupport {
    /// At least one ready server for this language advertises formatting.
    Yes,
    /// At least one ready server is running for this language and none advertise formatting.
    No,
    /// No ready server is running for this language yet; stay optimistic.
    Unknown,
}

impl From<Option<bool>> for LspFormattingSupport {
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Yes,
            Some(false) => Self::No,
            None => Self::Unknown,
        }
    }
}

/// A formatter choice offered in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatterOption {
    pub id: &'static str,
    pub display_name: &'static str,
}

pub const LSP_OPTION: FormatterOption = FormatterOption { id: "lsp", display_name: "LSP" };

/// Every formatter that handles `language_id`, in registry order.
///
/// The LSP tier is dropped only when a running server for this language is
/// known not to advertise `documentFormattingProvider` (e.g. pyright for
/// Python); when no server is running yet (`Unknown`), LSP is included.
pub fn eligible_for_language(language_id: &str, lsp: LspFormattingSupport) -> Vec<FormatterOption> {
    let mut options: Vec<FormatterOption> = PROVIDERS
        .iter()
        .filter(|provider| provider.languages.contains(&language_id))
        .map(|provider| FormatterOption { id: provider.id, display_name: provider.display_name })
        .collect();
    if LSP_SUPPORTED_LANGUAGES.contains(&language_id) && lsp != LspFormattingSupport::No {
        options.push(LSP_OPTION);
    }
    options
}

/// Formatters eligible as the global `formatting.defaultFormatter`: those
/// covering at least two of [`COMMON_LANGUAGES`], sorted by id.
/// Single-language tools (e.g. `gofmt`, `rustfmt`, `ruff`) are excluded.
pub fn global_default_options(
    lsp_support: impl Fn(&str) -> LspFormattingSupport,
) -> Vec<FormatterOption> {
    let mut counts: BTreeMap<&'static str, (FormatterOption, usize)> = BTreeMap::new();
    for language in COMMON_LANGUAGES {
        for option in eligible_for_language(language, lsp_support(language)) {
            counts.entry(option.id).and_modify(|(_, count)| *count += 1).or_insert((option, 1));
        }
    }
    counts.into_values().filter_map(|(option, count)| (count >= 2).then_some(option)).collect()
}

fn prune_formatting(config: &mut AppConfig) {
    if let Some(formatting) = &mut config.formatting {
        if formatting.languages.as_ref().is_some_and(BTreeMap::is_empty) {
            formatting.languages = None;
        }
        if *formatting == FormattingConfig::default() {
            config.formatting = None;
        }
    }
}

fn prune_save_actions(config: &mut AppConfig) {
    if config.editor_save_actions.as_ref().is_some_and(|a| *a == EditorSaveActionsConfig::default())
    {
        config.editor_save_actions = None;
    }
}

/// Set or clear global `formatting.formatOnSave`, dropping empty blocks as tempest2 does.
pub fn set_format_on_save(config: &mut AppConfig, enabled: bool) {
    config.formatting.get_or_insert_with(Default::default).format_on_save = enabled.then_some(true);
    prune_formatting(config);
}

/// Set or clear global `formatting.defaultFormatter`. Empty or `None` means automatic.
pub fn set_default_formatter(config: &mut AppConfig, provider_id: Option<&str>) {
    let provider = provider_id.map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned);
    config.formatting.get_or_insert_with(Default::default).default_formatter = provider;
    prune_formatting(config);
}

/// Set or clear `formatting.languages[language_id].defaultFormatter`.
/// Empty or `None` clears the override and drops the language entry if no other
/// fields (such as `formatOnSave`) remain on it.
pub fn set_language_formatter(
    config: &mut AppConfig,
    language_id: &str,
    provider_id: Option<&str>,
) {
    let provider = provider_id.map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned);
    if let Some(provider) = provider {
        let languages = config
            .formatting
            .get_or_insert_with(Default::default)
            .languages
            .get_or_insert_with(BTreeMap::new);
        languages.entry(language_id.to_owned()).or_default().default_formatter = Some(provider);
    } else if let Some(formatting) = &mut config.formatting
        && let Some(languages) = &mut formatting.languages
        && let Some(entry) = languages.get_mut(language_id)
    {
        entry.default_formatter = None;
        if *entry == LanguageFormattingConfig::default() {
            languages.remove(language_id);
        }
    }
    prune_formatting(config);
}

/// Remove a language entry from `formatting.languages`, dropping empty maps/blocks.
pub fn remove_language_formatting(config: &mut AppConfig, language_id: &str) {
    if let Some(formatting) = &mut config.formatting
        && let Some(languages) = &mut formatting.languages
    {
        languages.remove(language_id);
    }
    prune_formatting(config);
}

/// Set or clear `editorSaveActions.trimTrailingWhitespace`, dropping empty blocks.
pub fn set_trim_trailing_whitespace(config: &mut AppConfig, enabled: bool) {
    config.editor_save_actions.get_or_insert_with(Default::default).trim_trailing_whitespace =
        enabled.then_some(true);
    prune_save_actions(config);
}

/// Set or clear `editorSaveActions.insertFinalNewline`, dropping empty blocks.
pub fn set_insert_final_newline(config: &mut AppConfig, enabled: bool) {
    config.editor_save_actions.get_or_insert_with(Default::default).insert_final_newline =
        enabled.then_some(true);
    prune_save_actions(config);
}

/// The first of `names` found in the file's directory or one above it, up
/// to the worktree.
pub fn find_up(file: &Path, names: &[&str], worktree: Option<&Path>) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(current) = dir {
        if let Some(found) = names.iter().map(|name| current.join(name)).find(|path| path.is_file())
        {
            return Some(found);
        }
        if worktree == Some(current) {
            return None;
        }
        dir = current.parent();
    }
    None
}

/// The nearest file called `name` whose first 64 KB contain one of `markers`.
fn find_up_with_marker(
    file: &Path,
    name: &str,
    markers: &[&str],
    worktree: Option<&Path>,
) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(current) = dir {
        let candidate = current.join(name);
        let mut head = Vec::new();
        if let Ok(opened) = std::fs::File::open(&candidate)
            && opened.take(64 * 1024).read_to_end(&mut head).is_ok()
        {
            let text = String::from_utf8_lossy(&head);
            if markers.iter().any(|marker| text.contains(marker)) {
                return Some(candidate);
            }
        }
        if worktree == Some(current) {
            return None;
        }
        dir = current.parent();
    }
    None
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// What the settings, global then per repository, say about formatting a
/// language.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedFormatting {
    pub format_on_save: bool,
    pub format_on_paste: bool,
    pub format_on_type: bool,
    /// The formatter to use regardless of what would be picked.
    pub forced_provider: Option<String>,
    /// How long a format on save may hold the save up.
    pub timeout: Duration,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
}

impl Default for ResolvedFormatting {
    fn default() -> Self {
        Self {
            format_on_save: false,
            format_on_paste: false,
            format_on_type: false,
            forced_provider: None,
            timeout: Duration::from_millis(2000),
            trim_trailing_whitespace: false,
            insert_final_newline: false,
        }
    }
}

fn apply_formatting(
    resolved: &mut ResolvedFormatting,
    formatting: Option<&FormattingConfig>,
    language_id: &str,
) {
    let Some(formatting) = formatting else {
        return;
    };
    if let Some(flag) = formatting.format_on_save {
        resolved.format_on_save = flag;
    }
    if let Some(flag) = formatting.format_on_paste {
        resolved.format_on_paste = flag;
    }
    if let Some(flag) = formatting.format_on_type {
        resolved.format_on_type = flag;
    }
    if let Some(provider) = &formatting.default_formatter {
        resolved.forced_provider = Some(provider.clone());
    }
    if let Some(millis) =
        formatting.timeout_ms.filter(|millis| millis.is_finite() && *millis >= 0.0)
    {
        resolved.timeout = Duration::from_millis(millis as u64);
    }
    // A language's own settings win over the general ones beside them.
    if let Some(language) = formatting.languages.as_ref().and_then(|all| all.get(language_id)) {
        if let Some(flag) = language.format_on_save {
            resolved.format_on_save = flag;
        }
        if let Some(provider) = &language.default_formatter {
            resolved.forced_provider = Some(provider.clone());
        }
    }
}

fn apply_save_actions(
    resolved: &mut ResolvedFormatting,
    actions: Option<&EditorSaveActionsConfig>,
) {
    let Some(actions) = actions else {
        return;
    };
    if let Some(flag) = actions.trim_trailing_whitespace {
        resolved.trim_trailing_whitespace = flag;
    }
    if let Some(flag) = actions.insert_final_newline {
        resolved.insert_final_newline = flag;
    }
}

/// Merge the global settings, then the repository's over them.
pub fn resolve_formatting(
    config: &AppConfig,
    repo: Option<&RepoSettings>,
    language_id: &str,
) -> ResolvedFormatting {
    let mut resolved = ResolvedFormatting::default();
    apply_formatting(&mut resolved, config.formatting.as_ref(), language_id);
    apply_save_actions(&mut resolved, config.editor_save_actions.as_ref());
    if let Some(repo) = repo {
        apply_formatting(&mut resolved, repo.formatting.as_ref(), language_id);
        apply_save_actions(&mut resolved, repo.editor_save_actions.as_ref());
    }
    resolved
}

/// As [`resolve_formatting`], with the file's `.editorconfig` having the
/// last word on whitespace.
pub fn resolve_for_file(
    config: &AppConfig,
    repo: Option<&RepoSettings>,
    language_id: &str,
    file: &Path,
    worktree: Option<&Path>,
) -> ResolvedFormatting {
    let mut resolved = resolve_formatting(config, repo, language_id);
    let from_file = editorconfig::resolve(file, worktree);
    if let Some(flag) = from_file.trim_trailing_whitespace {
        resolved.trim_trailing_whitespace = flag;
    }
    if let Some(flag) = from_file.insert_final_newline {
        resolved.insert_final_newline = flag;
    }
    resolved
}

/// As [`resolve_for_file`], taking an already-resolved [`editorconfig::Settings`]
/// (e.g. read from an SSH host).
pub fn resolve_with_editorconfig(
    config: &AppConfig,
    repo: Option<&RepoSettings>,
    language_id: &str,
    from_file: editorconfig::Settings,
) -> ResolvedFormatting {
    let mut resolved = resolve_formatting(config, repo, language_id);
    if let Some(flag) = from_file.trim_trailing_whitespace {
        resolved.trim_trailing_whitespace = flag;
    }
    if let Some(flag) = from_file.insert_final_newline {
        resolved.insert_final_newline = flag;
    }
    resolved
}

/// Result of running an external formatter process on a local or remote host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatterExecResult {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Host filesystem and execution backend for checking applicability and running
/// external formatters without touching the local filesystem directly.
pub trait FormatterHost {
    fn find_binary(
        &self,
        binary: &str,
        worktree: Option<&str>,
        prefer_project: bool,
    ) -> Option<String>;
    fn is_file(&self, path: &Path) -> bool;
    fn read_head(&self, path: &Path, max_bytes: usize) -> Option<Vec<u8>>;
    fn run_formatter(
        &self,
        binary: &str,
        args: &[String],
        cwd: Option<&str>,
        input: &[u8],
        timeout: Duration,
    ) -> Result<FormatterExecResult, String>;
}

fn find_up_with(
    file: &Path,
    names: &[&str],
    worktree: Option<&Path>,
    host: &dyn FormatterHost,
) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(current) = dir {
        if let Some(found) =
            names.iter().map(|name| current.join(name)).find(|path| host.is_file(path))
        {
            return Some(found);
        }
        if worktree == Some(current) {
            return None;
        }
        dir = current.parent();
    }
    None
}

fn find_up_with_marker_host(
    file: &Path,
    name: &str,
    markers: &[&str],
    worktree: Option<&Path>,
    host: &dyn FormatterHost,
) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(current) = dir {
        let candidate = current.join(name);
        if let Some(head) = host.read_head(&candidate, 64 * 1024) {
            let text = String::from_utf8_lossy(&head);
            if markers.iter().any(|marker| text.contains(marker)) {
                return Some(candidate);
            }
        }
        if worktree == Some(current) {
            return None;
        }
        dir = current.parent();
    }
    None
}

/// Whether `provider` is installed on `host` and applies to `ctx`.
pub fn applies_with_host(
    host: &dyn FormatterHost,
    provider: &Provider,
    ctx: &FormatContext,
) -> bool {
    if !provider.languages.contains(&ctx.language_id)
        || host.find_binary(provider.binary, ctx.worktree_path, provider.prefer_project).is_none()
    {
        return false;
    }
    let file = Path::new(ctx.file_path);
    let worktree = ctx.worktree_path.map(Path::new);
    match provider.applies {
        Applies::Installed => true,
        Applies::ConfigFile(names) => find_up_with(file, names, worktree, host).is_some(),
        Applies::ConfigOrMarker(names, marked, markers) => {
            find_up_with(file, names, worktree, host).is_some()
                || find_up_with_marker_host(file, marked, markers, worktree, host).is_some()
        }
        Applies::Prettier => {
            find_up_with(file, PRETTIER_CONFIGS, worktree, host).is_some()
                || find_up_with(file, &["package.json"], worktree, host).is_some_and(|package| {
                    host.read_head(&package, 64 * 1024)
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                        .is_some_and(|package| package.get("prettier").is_some())
                })
        }
    }
}

/// The first formatter on `host` that applies to `ctx`.
pub fn pick_with_host(host: &dyn FormatterHost, ctx: &FormatContext) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|provider| applies_with_host(host, provider, ctx))
}

/// Run `provider` on `host` and turn its result into a [`FormatResult`].
pub fn run_with_host(
    host: &dyn FormatterHost,
    provider: &Provider,
    ctx: &FormatContext,
    timeout: Duration,
) -> FormatResult {
    let name = provider.display_name;
    let Some(binary) =
        host.find_binary(provider.binary, ctx.worktree_path, provider.prefer_project)
    else {
        return FormatResult::Error(format!("{} not on PATH", provider.binary));
    };
    let args = Formatters::arguments(provider, ctx);
    let result = match host.run_formatter(
        &binary,
        &args,
        ctx.worktree_path,
        ctx.content.as_bytes(),
        timeout,
    ) {
        Ok(result) => result,
        Err(error) => return FormatResult::Error(format!("{name} failed: {error}")),
    };
    if result.timed_out {
        return FormatResult::Error(format!("{name} timed out"));
    }
    if result.truncated {
        return FormatResult::Error(format!("{name} output exceeded the remote size limit"));
    }
    if result.code != Some(0) {
        let stderr =
            crate::redact::without_secrets_in_output(&String::from_utf8_lossy(&result.stderr));
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(crate::redact::without_secrets_in_output)
            .unwrap_or_else(|| {
                format!("exit {}", result.code.map_or("signal".to_owned(), |code| code.to_string()))
            });
        return FormatResult::Error(format!("{name} failed: {detail}"));
    }
    let Ok(stdout) = String::from_utf8(result.stdout) else {
        return FormatResult::Error(format!("{name} returned non-UTF-8 output"));
    };
    if stdout == ctx.content { FormatResult::Noop } else { FormatResult::FullText(stdout) }
}

/// Format a file on `host` with the configured formatter, or the first that applies.
pub fn format_with_host(
    host: &dyn FormatterHost,
    ctx: &FormatContext,
    forced_provider: Option<&str>,
    timeout: Duration,
) -> Outcome {
    let failed =
        |message: String| Outcome { formatter: None, result: FormatResult::Error(message) };
    let provider = match forced_provider {
        Some(id) => {
            let Some(provider) = PROVIDERS.iter().find(|provider| provider.id == id) else {
                return failed(format!("Configured formatter '{id}' is not registered."));
            };
            if !applies_with_host(host, provider, ctx) {
                return failed(format!(
                    "{} doesn't apply to this {} file. {}",
                    provider.display_name, ctx.language_id, provider.install_hint
                ));
            }
            provider
        }
        None => match pick_with_host(host, ctx) {
            Some(provider) => provider,
            None => return failed(format!("No formatter available for {}.", ctx.language_id)),
        },
    };
    Outcome {
        formatter: Some(provider.display_name),
        result: run_with_host(host, provider, ctx, timeout),
    }
}

/// The whitespace tidying done on save: trailing spaces and tabs removed
/// from each line, and exactly one newline at the end of a non-empty file.
pub fn tidy_whitespace(text: &str, trim_trailing: bool, final_newline: bool) -> String {
    let mut tidied = if trim_trailing {
        let lines: Vec<&str> = text
            .split('\n')
            .map(|line| match line.strip_suffix('\r') {
                Some(line) => line.trim_end_matches([' ', '\t']),
                None => line.trim_end_matches([' ', '\t']),
            })
            .collect();
        // Keep the file's own line endings.
        lines.join(if text.contains("\r\n") { "\r\n" } else { "\n" })
    } else {
        text.to_owned()
    };
    if final_newline && !tidied.is_empty() {
        let ending = if tidied.contains("\r\n") { "\r\n" } else { "\n" };
        let body = tidied.trim_end_matches(['\n', '\r']).len();
        tidied.truncate(body);
        tidied.push_str(ending);
    }
    tidied
}

/// Which formatter ran, and how it went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// `None` when no formatter could be chosen.
    pub formatter: Option<&'static str>,
    pub result: FormatResult,
}

/// Finds and runs formatters. `search_path` is the user's `PATH`.
pub struct Formatters {
    search_path: String,
}

impl Formatters {
    pub fn new(search_path: impl Into<String>) -> Formatters {
        Formatters { search_path: search_path.into() }
    }

    fn binary(&self, provider: &Provider, worktree: Option<&str>) -> Option<PathBuf> {
        let project = worktree
            .filter(|_| provider.prefer_project)
            .map(|worktree| Path::new(worktree).join("node_modules/.bin").join(provider.binary))
            .filter(|path| executable(path));
        project.or_else(|| {
            self.search_path
                .split(':')
                .filter(|dir| !dir.is_empty())
                .map(|dir| Path::new(dir).join(provider.binary))
                .find(|path| executable(path))
        })
    }

    /// Whether a formatter is installed and the file is its to format.
    pub fn applies(&self, provider: &Provider, ctx: &FormatContext) -> bool {
        if !provider.languages.contains(&ctx.language_id)
            || self.binary(provider, ctx.worktree_path).is_none()
        {
            return false;
        }
        let file = Path::new(ctx.file_path);
        let worktree = ctx.worktree_path.map(Path::new);
        match provider.applies {
            Applies::Installed => true,
            Applies::ConfigFile(names) => find_up(file, names, worktree).is_some(),
            Applies::ConfigOrMarker(names, marked, markers) => {
                find_up(file, names, worktree).is_some()
                    || find_up_with_marker(file, marked, markers, worktree).is_some()
            }
            Applies::Prettier => {
                find_up(file, PRETTIER_CONFIGS, worktree).is_some()
                    || find_up(file, &["package.json"], worktree).is_some_and(|package| {
                        std::fs::read(package)
                            .ok()
                            .and_then(|bytes| {
                                serde_json::from_slice::<serde_json::Value>(&bytes).ok()
                            })
                            .is_some_and(|package| package.get("prettier").is_some())
                    })
            }
        }
    }

    /// The first formatter that applies to the file.
    pub fn pick(&self, ctx: &FormatContext) -> Option<&'static Provider> {
        PROVIDERS.iter().find(|provider| self.applies(provider, ctx))
    }

    /// Every formatter for the file's language, and whether each applies.
    pub fn describe(&self, ctx: &FormatContext) -> Vec<(&'static Provider, bool)> {
        PROVIDERS
            .iter()
            .filter(|provider| provider.languages.contains(&ctx.language_id))
            .map(|provider| (provider, self.applies(provider, ctx)))
            .collect()
    }

    pub fn arguments(provider: &Provider, ctx: &FormatContext) -> Vec<String> {
        let file = ctx.file_path;
        match provider.id {
            "prettier" => vec!["--stdin-filepath".into(), file.into()],
            "ruff" => vec!["format".into(), format!("--stdin-filename={file}"), "-".into()],
            "black" => vec!["--quiet".into(), format!("--stdin-filename={file}"), "-".into()],
            "clang-format" => vec![format!("--assume-filename={file}")],
            "rustfmt" => vec!["--emit=stdout".into(), "--edition=2021".into()],
            "dart-format" => vec!["format".into(), "--output=show".into(), "-".into()],
            "terraform-fmt" => vec!["fmt".into(), "-".into()],
            "shfmt" => {
                let indent = if ctx.insert_spaces { ctx.tab_size } else { 0 };
                vec!["-i".into(), indent.to_string()]
            }
            _ => Vec::new(),
        }
    }

    fn run(&self, provider: &Provider, ctx: &FormatContext, timeout: Duration) -> FormatResult {
        let name = provider.display_name;
        let Some(binary) = self.binary(provider, ctx.worktree_path) else {
            return FormatResult::Error(format!("{} not on PATH", provider.binary));
        };
        let mut command = Command::new(binary);
        command
            .args(Self::arguments(provider, ctx))
            .env("PATH", &self.search_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group, so a timeout can stop all of it.
            .process_group(0);
        if let Some(worktree) = ctx.worktree_path {
            command.current_dir(worktree);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return FormatResult::Error(format!("{name} failed: {error}")),
        };
        // Feed and drain on threads of their own, so a formatter that
        // fills one pipe while we wait on another cannot stall us.
        let mut stdin = child.stdin.take();
        let content = ctx.content.to_owned();
        let feeder = std::thread::spawn(move || {
            if let Some(mut pipe) = stdin.take() {
                let _ = pipe.write_all(content.as_bytes());
            }
        });
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut text = String::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_string(&mut text);
                }
                text
            })
        };
        let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    // The whole group: a wrapper script's children hold the
                    // pipes open and would keep us waiting on them.
                    let _ = Command::new("/bin/kill")
                        .args(["-KILL", &format!("-{}", child.id())])
                        .status();
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break None,
            }
        };
        let _ = feeder.join();
        let (stdout, stderr) =
            (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
        match status {
            None => FormatResult::Error(format!("{name} timed out")),
            Some(status) if !status.success() => {
                let detail = stderr.trim().lines().next().map(str::to_owned).unwrap_or_else(|| {
                    format!(
                        "exit {}",
                        status.code().map_or("signal".to_owned(), |code| code.to_string())
                    )
                });
                FormatResult::Error(format!("{name} failed: {detail}"))
            }
            Some(_) if stdout == ctx.content => FormatResult::Noop,
            Some(_) => FormatResult::FullText(stdout),
        }
    }

    /// Format a file with the configured formatter, or the first that applies.
    pub fn format(
        &self,
        ctx: &FormatContext,
        forced_provider: Option<&str>,
        timeout: Duration,
    ) -> Outcome {
        let failed =
            |message: String| Outcome { formatter: None, result: FormatResult::Error(message) };
        let provider = match forced_provider {
            Some(id) => {
                let Some(provider) = PROVIDERS.iter().find(|provider| provider.id == id) else {
                    return failed(format!("Configured formatter '{id}' is not registered."));
                };
                if !self.applies(provider, ctx) {
                    return failed(format!(
                        "{} doesn't apply to this {} file. {}",
                        provider.display_name, ctx.language_id, provider.install_hint
                    ));
                }
                provider
            }
            None => match self.pick(ctx) {
                Some(provider) => provider,
                None => return failed(format!("No formatter available for {}.", ctx.language_id)),
            },
        };
        Outcome { formatter: Some(provider.display_name), result: self.run(provider, ctx, timeout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LanguageFormattingConfig;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    struct Project {
        dir: tempfile::TempDir,
    }

    impl Project {
        fn new() -> Project {
            Project { dir: tempfile::tempdir().unwrap() }
        }

        fn write(&self, path: &str, contents: &str) -> String {
            let path = self.dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path.to_string_lossy().into_owned()
        }

        /// A stand-in program on the search path.
        fn tool(&self, name: &str, script: &str) {
            let path = self.write(&format!("bin/{name}"), &format!("#!/bin/sh\n{script}\n"));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn formatters(&self) -> Formatters {
            Formatters::new(format!("{}:/bin:/usr/bin", self.dir.path().join("bin").display()))
        }

        fn worktree(&self) -> String {
            self.dir.path().join("ws").to_string_lossy().into_owned()
        }
    }

    fn ctx<'a>(
        file: &'a str,
        worktree: &'a str,
        language: &'a str,
        content: &'a str,
    ) -> FormatContext<'a> {
        FormatContext {
            file_path: file,
            worktree_path: Some(worktree),
            language_id: language,
            content,
            tab_size: 4,
            insert_spaces: true,
        }
    }

    const SOON: Duration = Duration::from_secs(5);

    #[test]
    fn a_formatter_applies_when_installed_and_the_project_opts_in() {
        let project = Project::new();
        let ws = project.worktree();
        let file = project.write("ws/src/app.py", "");
        let formatters = project.formatters();
        let python = ctx(&file, &ws, "python", "");
        assert!(formatters.pick(&python).is_none(), "nothing installed");

        project.tool("ruff", "cat");
        project.tool("black", "cat");
        assert!(formatters.pick(&python).is_none(), "installed, but the project has not opted in");
        project.write("ws/pyproject.toml", "[tool.black]\nline-length = 100\n");
        assert_eq!(formatters.pick(&python).unwrap().id, "black");
        project.write("ws/pyproject.toml", "[tool.black]\n[tool.ruff.lint]\n");
        assert_eq!(formatters.pick(&python).unwrap().id, "ruff", "ruff is tried first");
        let described: Vec<(&str, bool)> = formatters
            .describe(&python)
            .iter()
            .map(|(provider, applies)| (provider.id, *applies))
            .collect();
        assert_eq!(described, [("ruff", true), ("black", true)]);
        // A config above the worktree does not count.
        project.write("pyproject.toml", "[tool.ruff]\n");
        std::fs::remove_file(project.dir.path().join("ws/pyproject.toml")).unwrap();
        assert!(formatters.pick(&python).is_none());
        // Some need no opting in.
        project.tool("rustfmt", "cat");
        assert_eq!(formatters.pick(&ctx(&file, &ws, "rust", "")).unwrap().id, "rustfmt");
        assert!(formatters.pick(&ctx(&file, &ws, "plaintext", "")).is_none());
    }

    #[test]
    fn prettier_prefers_the_projects_own_copy_and_needs_a_config() {
        let project = Project::new();
        let ws = project.worktree();
        let file = project.write("ws/src/app.ts", "");
        let formatters = project.formatters();
        let typescript = ctx(&file, &ws, "typescript", "let  a");
        project.tool("prettier", "echo global");
        assert!(formatters.pick(&typescript).is_none(), "no config");
        project.write("ws/package.json", r#"{ "name": "x" }"#);
        assert!(formatters.pick(&typescript).is_none());
        project.write("ws/package.json", r#"{ "name": "x", "prettier": {} }"#);
        assert_eq!(formatters.pick(&typescript).unwrap().id, "prettier");
        assert_eq!(
            formatters.format(&typescript, None, SOON).result,
            FormatResult::FullText("global\n".into())
        );

        // The project's own copy is used when there is one, and told the file's name.
        let local =
            project.write("ws/node_modules/.bin/prettier", "#!/bin/sh\necho \"local $@\"\n");
        std::fs::set_permissions(local, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcome = formatters.format(&typescript, None, SOON);
        assert_eq!(outcome.formatter, Some("Prettier"));
        assert_eq!(
            outcome.result,
            FormatResult::FullText(format!("local --stdin-filepath {file}\n"))
        );
        std::fs::remove_file(project.dir.path().join("ws/package.json")).unwrap();
        project.write("ws/.prettierrc", "{}");
        assert!(formatters.pick(&typescript).is_some());
    }

    #[test]
    fn running_a_formatter() {
        let project = Project::new();
        let ws = project.worktree();
        let file = project.write("ws/main.go", "");
        let formatters = project.formatters();
        std::fs::create_dir_all(&ws).unwrap();

        project.tool("gofmt", "tr a-z A-Z");
        let go = ctx(&file, &ws, "go", "package main\n");
        assert_eq!(
            formatters.format(&go, None, SOON).result,
            FormatResult::FullText("PACKAGE MAIN\n".into())
        );
        let already = ctx(&file, &ws, "go", "ALREADY\n");
        assert_eq!(formatters.format(&already, None, SOON).result, FormatResult::Noop);

        // Failure: the first line of what it printed.
        project.tool("gofmt", "echo 'main.go:1:1: expected package' >&2; echo more >&2; exit 2");
        assert_eq!(
            formatters.format(&go, None, SOON).result,
            FormatResult::Error("gofmt failed: main.go:1:1: expected package".into())
        );
        project.tool("gofmt", "exit 3");
        assert_eq!(
            formatters.format(&go, None, SOON).result,
            FormatResult::Error("gofmt failed: exit 3".into())
        );
        project.tool("gofmt", "sleep 5");
        let started = Instant::now();
        assert_eq!(
            formatters.format(&go, None, Duration::from_millis(100)).result,
            FormatResult::Error("gofmt timed out".into())
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        // A large file passes through without stalling on a full pipe.
        project.tool("gofmt", "cat; echo");
        let big = "x".repeat(2 * 1024 * 1024);
        let result = formatters.format(&ctx(&file, &ws, "go", &big), None, SOON).result;
        assert_eq!(result, FormatResult::FullText(format!("{big}\n")));

        // shfmt is told how to indent.
        project.tool("shfmt", "echo \"$@\"");
        let shell = ctx(&file, &ws, "shell", "");
        assert_eq!(
            formatters.format(&shell, None, SOON).result,
            FormatResult::FullText("-i 4\n".into())
        );
        let tabs = FormatContext { insert_spaces: false, ..shell };
        assert_eq!(
            formatters.format(&tabs, None, SOON).result,
            FormatResult::FullText("-i 0\n".into())
        );
    }

    #[test]
    fn a_configured_formatter_is_used_or_explains_why_not() {
        let project = Project::new();
        let ws = project.worktree();
        let file = project.write("ws/a.py", "");
        let formatters = project.formatters();
        let python = ctx(&file, &ws, "python", "x");
        let message = |forced: Option<&str>| match formatters.format(&python, forced, SOON).result {
            FormatResult::Error(message) => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(message(None), "No formatter available for python.");
        assert_eq!(message(Some("yapf")), "Configured formatter 'yapf' is not registered.");
        assert_eq!(
            message(Some("black")),
            "Black doesn't apply to this python file. Install Black: pip install black"
        );
        project.tool("black", "echo formatted");
        project.write("ws/pyproject.toml", "[tool.black]\n");
        project.tool("ruff", "echo ruff");
        project.write("ws/ruff.toml", "");
        // Ruff would be picked, but Black is asked for.
        let outcome = formatters.format(&python, Some("black"), SOON);
        assert_eq!(
            (outcome.formatter, outcome.result),
            (Some("Black"), FormatResult::FullText("formatted\n".into()))
        );
    }

    #[test]
    fn settings_merge_global_then_repository_then_language() {
        let mut config = AppConfig::default();
        assert_eq!(resolve_formatting(&config, None, "rust"), ResolvedFormatting::default());

        config.formatting = Some(FormattingConfig {
            format_on_save: Some(true),
            default_formatter: Some("prettier".into()),
            timeout_ms: Some(750.0),
            languages: Some(BTreeMap::from([(
                "rust".to_owned(),
                LanguageFormattingConfig {
                    format_on_save: Some(false),
                    default_formatter: Some("rustfmt".into()),
                },
            )])),
            ..Default::default()
        });
        config.editor_save_actions = Some(EditorSaveActionsConfig {
            trim_trailing_whitespace: Some(true),
            insert_final_newline: None,
        });
        let typescript = resolve_formatting(&config, None, "typescript");
        assert!(
            typescript.format_on_save
                && typescript.trim_trailing_whitespace
                && !typescript.insert_final_newline
        );
        assert_eq!(typescript.forced_provider.as_deref(), Some("prettier"));
        assert_eq!(typescript.timeout, Duration::from_millis(750));
        let rust = resolve_formatting(&config, None, "rust");
        assert!(!rust.format_on_save);
        assert_eq!(rust.forced_provider.as_deref(), Some("rustfmt"));

        // The repository's settings go over the global ones.
        let repo = RepoSettings {
            formatting: Some(FormattingConfig { format_on_save: Some(true), ..Default::default() }),
            editor_save_actions: Some(EditorSaveActionsConfig {
                trim_trailing_whitespace: Some(false),
                insert_final_newline: Some(true),
            }),
            ..Default::default()
        };
        let rust = resolve_formatting(&config, Some(&repo), "rust");
        assert!(
            rust.format_on_save,
            "the repository's general setting comes after the global language one"
        );
        assert!(!rust.trim_trailing_whitespace && rust.insert_final_newline);
    }

    #[test]
    fn editorconfig_has_the_last_word_on_whitespace() {
        let project = Project::new();
        let file = project.write("ws/a.md", "");
        project.write(
            "ws/.editorconfig",
            "[*.md]\ntrim_trailing_whitespace = false\ninsert_final_newline = true\n",
        );
        let config = AppConfig {
            editor_save_actions: Some(EditorSaveActionsConfig {
                trim_trailing_whitespace: Some(true),
                insert_final_newline: Some(false),
            }),
            ..Default::default()
        };
        let ws = project.worktree();
        let resolved =
            resolve_for_file(&config, None, "markdown", Path::new(&file), Some(Path::new(&ws)));
        assert!(!resolved.trim_trailing_whitespace && resolved.insert_final_newline);
    }

    #[test]
    fn whitespace_tidying() {
        assert_eq!(tidy_whitespace("a  \n\tb\t \n\nc", true, false), "a\n\tb\n\nc");
        assert_eq!(tidy_whitespace("a \r\nb\t\r\n", true, false), "a\r\nb\r\n");
        assert_eq!(tidy_whitespace("a", false, true), "a\n");
        assert_eq!(tidy_whitespace("a\n\n\n", false, true), "a\n");
        assert_eq!(tidy_whitespace("a\r\nb", false, true), "a\r\nb\r\n");
        assert_eq!(tidy_whitespace("", true, true), "", "an empty file stays empty");
        assert_eq!(tidy_whitespace("a \n", false, false), "a \n");
    }

    #[test]
    fn eligible_formatters_for_language_respect_lsp_capability() {
        let ids = |lang: &str, lsp: LspFormattingSupport| -> Vec<&str> {
            eligible_for_language(lang, lsp).into_iter().map(|opt| opt.id).collect()
        };
        // Mirrors tempest2 formatter-service.test.ts: pyright does not format,
        // so LSP is dropped when a running server reports No, while Ruff and Black stay.
        assert_eq!(ids("python", LspFormattingSupport::No), ["ruff", "black"]);
        // When no server is running yet, stay optimistic and include LSP.
        assert_eq!(ids("python", LspFormattingSupport::Unknown), ["ruff", "black", "lsp"]);
        assert_eq!(ids("python", LspFormattingSupport::Yes), ["ruff", "black", "lsp"]);
        assert_eq!(ids("typescript", LspFormattingSupport::Unknown), ["prettier", "lsp"]);
        assert_eq!(ids("go", LspFormattingSupport::Unknown), ["gofmt", "lsp"]);
        assert_eq!(ids("rust", LspFormattingSupport::Unknown), ["rustfmt", "lsp"]);
        // Dart has no LSP recipe, so LSP is never offered for it.
        assert_eq!(ids("dart", LspFormattingSupport::Unknown), ["dart-format"]);
        assert!(ids("plaintext", LspFormattingSupport::Unknown).is_empty());
    }

    #[test]
    fn global_default_options_only_include_multi_language_formatters() {
        let ids: Vec<&str> = global_default_options(|_| LspFormattingSupport::Unknown)
            .into_iter()
            .map(|opt| opt.id)
            .collect();
        // Sorted by id; excludes single-language tools like gofmt, rustfmt, ruff, black, shfmt.
        assert_eq!(ids, ["clang-format", "lsp", "prettier"]);
        // If every running LSP server reports No, LSP drops out of global defaults too.
        let without_lsp: Vec<&str> = global_default_options(|_| LspFormattingSupport::No)
            .into_iter()
            .map(|opt| opt.id)
            .collect();
        assert_eq!(without_lsp, ["clang-format", "prettier"]);
    }

    #[test]
    fn formatting_mutations_match_tempest2_on_disk_shape() {
        use crate::config::normalize_config;
        use serde_json::json;

        let mut config = AppConfig::default();
        set_default_formatter(&mut config, Some("prettier"));
        set_language_formatter(&mut config, "python", Some("ruff"));
        set_format_on_save(&mut config, true);
        set_trim_trailing_whitespace(&mut config, true);
        set_insert_final_newline(&mut config, true);

        let disk = config.on_disk();
        assert_eq!(
            disk["formatting"],
            json!({
                "formatOnSave": true,
                "defaultFormatter": "prettier",
                "languages": {
                    "python": { "defaultFormatter": "ruff" }
                }
            })
        );
        assert_eq!(
            disk["editorSaveActions"],
            json!({
                "trimTrailingWhitespace": true,
                "insertFinalNewline": true
            })
        );
        assert_eq!(normalize_config(&disk), config);

        // Preserve sibling per-language fields (e.g. formatOnSave) when clearing defaultFormatter.
        config
            .formatting
            .as_mut()
            .unwrap()
            .languages
            .as_mut()
            .unwrap()
            .get_mut("python")
            .unwrap()
            .format_on_save = Some(false);
        set_language_formatter(&mut config, "python", Some(""));
        assert_eq!(
            config.on_disk()["formatting"]["languages"],
            json!({ "python": { "formatOnSave": false } })
        );

        // Removing the language and clearing the rest drops empty objects cleanly.
        remove_language_formatting(&mut config, "python");
        set_default_formatter(&mut config, None);
        set_format_on_save(&mut config, false);
        set_trim_trailing_whitespace(&mut config, false);
        set_insert_final_newline(&mut config, false);
        assert_eq!(config.formatting, None);
        assert_eq!(config.editor_save_actions, None);
        let cleaned = config.on_disk();
        assert!(cleaned.get("formatting").is_none());
        assert!(cleaned.get("editorSaveActions").is_none());
    }

    #[test]
    fn remote_formatter_stderr_redacts_secrets() {
        struct FailingHost(&'static [u8]);
        impl FormatterHost for FailingHost {
            fn find_binary(
                &self,
                _binary: &str,
                _worktree: Option<&str>,
                _prefer_project: bool,
            ) -> Option<String> {
                Some("/usr/bin/rustfmt".to_owned())
            }
            fn is_file(&self, _path: &Path) -> bool {
                false
            }
            fn read_head(&self, _path: &Path, _max_bytes: usize) -> Option<Vec<u8>> {
                None
            }
            fn run_formatter(
                &self,
                _binary: &str,
                _args: &[String],
                _cwd: Option<&str>,
                _input: &[u8],
                _timeout: Duration,
            ) -> Result<FormatterExecResult, String> {
                Ok(FormatterExecResult {
                    code: Some(1),
                    stdout: Vec::new(),
                    stderr: self.0.to_vec(),
                    timed_out: false,
                    truncated: false,
                })
            }
        }
        let ctx = FormatContext {
            file_path: "/srv/app/src/lib.rs",
            worktree_path: Some("/srv/app"),
            language_id: "rust",
            content: "fn main() {}\n",
            tab_size: 4,
            insert_spaces: true,
        };
        let outcome = format_with_host(
            &FailingHost(b"Authorization: Bearer demo-token-12345\nsecond line\n"),
            &ctx,
            Some("rustfmt"),
            Duration::from_secs(5),
        );
        assert_eq!(
            outcome.result,
            FormatResult::Error("rustfmt failed: Authorization: Bearer …".to_owned())
        );
        let cross_line = format_with_host(
            &FailingHost(b"rejected orchid-pass\nPASSWORD=orchid-pass\n"),
            &ctx,
            Some("rustfmt"),
            Duration::from_secs(5),
        );
        assert_eq!(cross_line.result, FormatResult::Error("rustfmt failed: rejected …".to_owned()));
        let indented_env = format_with_host(
            &FailingHost(b"  PASSWORD=orchid-91 cobalt-42\n"),
            &ctx,
            Some("rustfmt"),
            Duration::from_secs(5),
        );
        assert_eq!(
            indented_env.result,
            FormatResult::Error("rustfmt failed: PASSWORD=…".to_owned())
        );
    }
}
