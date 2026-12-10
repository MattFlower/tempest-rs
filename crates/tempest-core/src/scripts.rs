//! The scripts a worktree offers to run: those in its `package.json`,
//! the recipes of its justfile, and the usual Maven and Gradle tasks
//! when it is such a project.
//!
//! Discovery reads build files as text. It makes no attempt to evaluate
//! them: what is found is what is written down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::config::{CustomScript, ScriptParameter};
use crate::secrets::is_valid_env_var_name;
use crate::types::ScriptOutputBehavior;

/// Something that can be run in the worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    pub name: String,
    /// The shell command that runs it.
    pub command: String,
}

fn script(runner: &str, name: &str) -> Script {
    Script { name: name.to_owned(), command: format!("{runner} {name}") }
}

/// A script that is run by its name, where the name is whatever the
/// project's author chose. It is one word to the shell, whatever is in
/// it: `build preview`, or something with a `;`.
fn named_script(runner: &str, name: &str) -> Script {
    let plain = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_-.:/@+=".contains(c));
    let word = if plain { name.to_owned() } else { format!("'{}'", name.replace('\'', "'\\''")) };
    // `--` so that a name beginning with a dash is not read as an option.
    let separator = if name.starts_with('-') { "-- " } else { "" };
    Script { name: name.to_owned(), command: format!("{runner} {separator}{word}") }
}

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a valid pattern"))
}

/// The build files a worktree's scripts are found in, besides its
/// justfile (see [`is_justfile_name`]).
pub const BUILD_FILES: [&str; 4] = ["package.json", "pom.xml", "build.gradle", "build.gradle.kts"];
/// The files whose mere presence says how they are run: a package
/// manager's lock file, a build tool's wrapper.
pub const MARKER_FILES: [&str; 6] =
    ["bun.lock", "bun.lockb", "yarn.lock", "pnpm-lock.yaml", "mvnw", "gradlew"];

/// Whether a file of that name is a justfile: `just` takes `justfile`,
/// in any case, or `.justfile`.
pub fn is_justfile_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("justfile") || name.eq_ignore_ascii_case(".justfile")
}

/// Whether the text of a file of that name is what scripts are found from.
pub fn is_build_file(name: &str) -> bool {
    BUILD_FILES.contains(&name) || is_justfile_name(name)
}

/// What scripts are found from: the text of a worktree's build files and
/// which of the marker files it has, and the system of the machine it is
/// on. Read here with [`BuildFiles::read_local`], or from a folder on
/// another machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildFiles {
    /// The text of each build file there is (see [`is_build_file`]), by name.
    pub texts: BTreeMap<String, String>,
    /// Those of [`MARKER_FILES`] (and of the build files) that are there.
    pub present: std::collections::BTreeSet<String>,
    /// The system the scripts run on, as `just` names it (`macos`,
    /// `linux`, ...), when known.
    pub os: Option<String>,
}

impl BuildFiles {
    /// Read a worktree on this machine. Blocks.
    pub fn read_local(worktree: &Path) -> Self {
        let mut files = BuildFiles { os: Some(std::env::consts::OS.to_owned()), ..Self::default() };
        for name in BUILD_FILES {
            if let Ok(text) = std::fs::read_to_string(worktree.join(name)) {
                files.texts.insert(name.to_owned(), text);
                files.present.insert(name.to_owned());
            }
        }
        // A justfile by the name it has, whatever its case. Only a file:
        // reading a named pipe would wait for a writer.
        for entry in std::fs::read_dir(worktree).into_iter().flatten().flatten() {
            if let Some(name) = entry.file_name().to_str().filter(|name| is_justfile_name(name))
                && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file())
                && let Ok(text) = std::fs::read_to_string(entry.path())
            {
                files.texts.insert(name.to_owned(), text);
                files.present.insert(name.to_owned());
            }
        }
        for name in MARKER_FILES {
            if worktree.join(name).exists() {
                files.present.insert(name.to_owned());
            }
        }
        files
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.texts.get(name).map(String::as_str)
    }

    fn has(&self, name: &str) -> bool {
        self.present.contains(name)
    }
}

/// What is in the current directory, for a folder on another machine,
/// where it is run by `/bin/sh` in that folder: first `os:` and the
/// system's name, then which of the files named as its arguments are
/// there, and its justfile, one name a line. [`read_listing`] reads it.
pub const PRESENT_FILES_SCRIPT: &str = r#"printf 'os:%s\n' "$(uname -s 2>/dev/null)"; for f in "$@" [Jj][Uu][Ss][Tt][Ff][Ii][Ll][Ee] .[Jj][Uu][Ss][Tt][Ff][Ii][Ll][Ee]; do if [ -e "$f" ]; then printf '%s\n' "$f"; fi; done"#;

/// What [`PRESENT_FILES_SCRIPT`] printed: the system, as `just` names it,
/// and the build and marker files that are there. Anything else is
/// passed over.
pub fn read_listing(listing: &str) -> (Option<String>, Vec<&str>) {
    let mut os = None;
    let mut names = Vec::new();
    for line in listing.lines() {
        if let Some(system) = line.strip_prefix("os:") {
            let system = system.trim();
            os = (!system.is_empty()).then(|| match system {
                "Darwin" => "macos".to_owned(),
                other => other.to_ascii_lowercase(),
            });
        } else if is_build_file(line) || MARKER_FILES.contains(&line) {
            names.push(line);
        }
    }
    (os, names)
}

/// The `scripts` of `package.json`, run with whichever package manager
/// the lock file says the project uses.
pub fn package_scripts(worktree: &Path) -> Vec<Script> {
    package_scripts_in(&BuildFiles::read_local(worktree))
}

/// [`package_scripts`], from build files already read.
pub fn package_scripts_in(files: &BuildFiles) -> Vec<Script> {
    let Some(raw) = files.text("package.json") else {
        return Vec::new();
    };
    let Ok(package) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(scripts) = package["scripts"].as_object() else {
        return Vec::new();
    };
    let has = |file: &str| files.has(file);
    let runner = if has("bun.lock") || has("bun.lockb") {
        "bun"
    } else if has("yarn.lock") {
        "yarn"
    } else if has("pnpm-lock.yaml") {
        "pnpm"
    } else {
        "npm"
    };
    scripts.keys().map(|name| named_script(&format!("{runner} run"), name)).collect()
}

/// Maven's lifecycle phases, and the goals of well-known plugins the
/// `pom.xml` uses. The wrapper is preferred when the project has one.
pub fn maven_scripts(worktree: &Path) -> Vec<Script> {
    maven_scripts_in(&BuildFiles::read_local(worktree))
}

/// [`maven_scripts`], from build files already read.
pub fn maven_scripts_in(files: &BuildFiles) -> Vec<Script> {
    let Some(raw) = files.text("pom.xml").map(str::to_owned) else {
        return Vec::new();
    };
    let runner = if files.has("mvnw") { "./mvnw" } else { "mvn" };

    // Without comments, so a plugin that is commented out is not offered.
    // Repeated until nothing changes, for comment markers inside comments.
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    let comment = regex(&COMMENT, r"(?s)<!--.*?-->");
    let mut text = raw;
    loop {
        let stripped = comment.replace_all(&text, "").into_owned();
        if stripped == text {
            break;
        }
        text = stripped;
    }

    static PLUGIN: OnceLock<Regex> = OnceLock::new();
    static ARTIFACT: OnceLock<Regex> = OnceLock::new();
    let plugin = regex(&PLUGIN, r"(?s)<plugin\b[^>]*>(.*?)</plugin>");
    let artifact = regex(&ARTIFACT, r"<artifactId>\s*([^<]+?)\s*</artifactId>");
    let mut plugins: Vec<String> = Vec::new();
    for block in plugin.captures_iter(&text) {
        if let Some(id) = artifact.captures(&block[1]).map(|found| found[1].trim().to_owned())
            && !plugins.contains(&id)
        {
            plugins.push(id);
        }
    }

    // The lifecycle covers building and testing; these are the entry
    // points particular plugins add.
    let goals_of = |plugin: &str| -> &'static [&'static str] {
        match plugin {
            "spring-boot-maven-plugin" => &["spring-boot:run"],
            "quarkus-maven-plugin" => &["quarkus:dev"],
            "jetty-maven-plugin" => &["jetty:run"],
            "tomcat-maven-plugin" => &["tomcat:run"],
            "tomcat7-maven-plugin" => &["tomcat7:run"],
            "jib-maven-plugin" => &["jib:dockerBuild"],
            "flyway-maven-plugin" => &["flyway:migrate", "flyway:info"],
            "liquibase-maven-plugin" => &["liquibase:update"],
            "exec-maven-plugin" => &["exec:java"],
            _ => &[],
        }
    };
    let phases = ["clean", "compile", "test", "package", "verify", "install", "clean install"];
    phases
        .into_iter()
        .chain(plugins.iter().flat_map(|plugin| goals_of(plugin).iter().copied()))
        .map(|name| script(runner, name))
        .collect()
}

/// Gradle's lifecycle tasks, the tasks of well-known plugins the build
/// file applies, and the tasks it defines itself.
pub fn gradle_scripts(worktree: &Path) -> Vec<Script> {
    gradle_scripts_in(&BuildFiles::read_local(worktree))
}

/// [`gradle_scripts`], from build files already read.
pub fn gradle_scripts_in(files: &BuildFiles) -> Vec<Script> {
    let Some(raw) = ["build.gradle", "build.gradle.kts"].iter().find_map(|name| files.text(name))
    else {
        return Vec::new();
    };
    let runner = if files.has("gradlew") { "./gradlew" } else { "gradle" };

    // Without comments. A `//` after a colon is part of a URL, not a comment.
    static BLOCK_COMMENT: OnceLock<Regex> = OnceLock::new();
    static LINE_COMMENT: OnceLock<Regex> = OnceLock::new();
    let text = regex(&BLOCK_COMMENT, r"(?s)/\*.*?\*/").replace_all(raw, "");
    let text = regex(&LINE_COMMENT, r"(?m)(^|[^:])//.*$").replace_all(&text, "$1").into_owned();

    let tasks_of = |plugin: &str| -> &'static [&'static str] {
        match plugin {
            "org.springframework.boot" | "spring-boot" => &["bootRun", "bootJar"],
            "application" => &["run", "installDist", "distZip"],
            "io.quarkus" | "quarkus" => &["quarkusDev", "quarkusBuild"],
            "com.android.application" => &["installDebug", "assembleDebug", "assembleRelease"],
            "com.android.library" => &["assembleDebug", "assembleRelease"],
            "org.jetbrains.kotlin.jvm" | "kotlin" => &["compileKotlin", "compileTestKotlin"],
            "org.flywaydb.flyway" => &["flywayMigrate", "flywayInfo"],
            "org.liquibase.gradle" => &["update"],
            "com.github.johnrengelman.shadow" | "com.gradleup.shadow" => &["shadowJar"],
            "com.diffplug.spotless" | "spotless" => &["spotlessApply", "spotlessCheck"],
            "com.bmuschko.docker-remote-api" => &["dockerBuildImage"],
            "com.google.cloud.tools.jib" => &["jib", "jibDockerBuild"],
            "io.micronaut.application" => &["run"],
            _ => &[],
        }
    };

    // Plugin ids, from `plugins { id 'x' }`, bare names in that block,
    // `kotlin("jvm")`, and the older `apply plugin: 'x'`.
    static PLUGINS_BLOCK: OnceLock<Regex> = OnceLock::new();
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    static KOTLIN: OnceLock<Regex> = OnceLock::new();
    static APPLY: OnceLock<Regex> = OnceLock::new();
    let mut plugins: Vec<String> = Vec::new();
    let mut add = |id: String| {
        if !plugins.contains(&id) {
            plugins.push(id);
        }
    };
    for block in regex(&PLUGINS_BLOCK, r"(?s)plugins\s*\{.*?\}").find_iter(&text) {
        let block = block.as_str();
        for found in regex(&QUOTED, r#"['"]([^'"]+)['"]"#).captures_iter(block) {
            add(found[1].to_owned());
        }
        for found in regex(&KOTLIN, r#"kotlin\s*\(\s*['"]([^'"]+)['"]\s*\)"#).captures_iter(block) {
            add(format!("org.jetbrains.kotlin.{}", &found[1]));
        }
    }
    for found in regex(&APPLY, r#"apply\s+plugin\s*:\s*['"]([^'"]+)['"]"#).captures_iter(&text) {
        add(found[1].to_owned());
    }

    // The build's own tasks, in the forms people write them in, typed
    // registrations (`tasks.register<Copy>("x")`) included.
    // Tasks made up at configuration time are beyond reading the file.
    static REGISTER: OnceLock<Regex> = OnceLock::new();
    static TASK: OnceLock<Regex> = OnceLock::new();
    let registered =
        regex(&REGISTER, r#"tasks\.register\s*(?:<[^>]*>)?\s*\(\s*['"]([A-Za-z_]\w*)['"]"#)
            .captures_iter(&text)
            .map(|found| found[1].to_owned());
    let declared = regex(&TASK, r"(?m)^\s*task\s+([A-Za-z_]\w*)\b")
        .captures_iter(&text)
        .map(|found| found[1].to_owned());
    let own: Vec<String> = registered.chain(declared).collect();

    let lifecycle =
        ["clean", "build", "assemble", "check", "test", "jar", "javadoc", "tasks", "dependencies"];
    let mut names: Vec<String> = Vec::new();
    let all = lifecycle
        .iter()
        .map(|task| task.to_string())
        .chain(
            plugins.iter().flat_map(|plugin| tasks_of(plugin).iter().map(|task| task.to_string())),
        )
        .chain(own);
    for name in all {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.iter().map(|name| script(runner, name)).collect()
}

/// The recipes of the worktree's justfile, run with `just`.
pub fn just_scripts(worktree: &Path) -> Vec<Script> {
    just_scripts_in(&BuildFiles::read_local(worktree))
}

/// [`just_scripts`], from build files already read.
///
/// Left out: private recipes (a name starting with `_`, or marked
/// `[private]`), those for another system (`[linux]` on a Mac), those
/// that need arguments, which Run has no way to give, and what is in
/// modules and imported files. Of a recipe defined more than once, the
/// last definition counts, as it does with `set allow-duplicate-recipes`.
/// Nothing is offered when there is more than one justfile (`justfile`
/// and `.justfile`), which `just` refuses to choose between.
pub fn just_scripts_in(files: &BuildFiles) -> Vec<Script> {
    let mut justfiles = files.texts.iter().filter(|(name, _)| is_justfile_name(name));
    let (Some((_, text)), None) = (justfiles.next(), justfiles.next()) else {
        return Vec::new();
    };
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Each recipe once, where it is first defined, and whether it is offered.
    let mut recipes: Vec<(&str, bool)> = Vec::new();
    // The attributes of the recipe to come.
    let mut attributes: Vec<&str> = Vec::new();
    while !rest.is_empty() {
        let (item, after) = just_item(rest);
        rest = after;
        // A line of a recipe's body, a comment, or nothing.
        if item.starts_with([' ', '\t']) || item.starts_with('#') || item.trim().is_empty() {
            continue;
        }
        if let Some(list) = item.strip_prefix('[') {
            attributes.extend(attribute_names(list));
            continue;
        }
        let attributes = std::mem::take(&mut attributes);
        let Some((name, needs_arguments)) = recipe_header(item) else {
            continue;
        };
        if !runs_on(&attributes, files.os.as_deref()) {
            continue;
        }
        let offered =
            !needs_arguments && !name.starts_with('_') && !attributes.contains(&"private");
        match recipes.iter_mut().find(|(known, _)| *known == name) {
            Some(recipe) => recipe.1 = offered,
            None => recipes.push((name, offered)),
        }
    }
    recipes
        .into_iter()
        .filter(|(_, offered)| *offered)
        .map(|(name, _)| named_script("just", name))
        .collect()
}

/// The quotes a justfile's strings are written in, longest first.
const JUST_QUOTES: [&str; 6] = ["'''", "\"\"\"", "```", "'", "\"", "`"];

/// When `text` starts with a string, what follows it; `Some(None)` when
/// the string is not closed.
fn after_string(text: &str) -> Option<Option<&str>> {
    let quote = JUST_QUOTES.iter().find(|quote| text.starts_with(*quote))?;
    let escapes = quote.starts_with('"');
    let mut rest = &text[quote.len()..];
    loop {
        if let Some(after) = rest.strip_prefix(quote) {
            return Some(Some(after));
        }
        let mut chars = rest.chars();
        match chars.next() {
            None => return Some(None),
            Some('\\') if escapes => {
                chars.next();
            }
            Some(_) => {}
        }
        rest = chars.as_str();
    }
}

/// `text` without the spaces, and backslashed line breaks, it starts with.
fn skip_space(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        match text.strip_prefix('\\').filter(|rest| rest.starts_with(['\n', '\r'])) {
            Some(rest) => text = rest,
            None => return text,
        }
    }
}

/// How far a name (of a recipe, parameter or attribute) goes.
fn name_end(text: &str) -> usize {
    text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(text.len())
}

/// The first item of a justfile and what follows it. A line that is
/// indented, a recipe's body, is an item; one that is not goes on over
/// line breaks in strings and brackets, and after a backslash, as a long
/// default value or assignment does. Comments are passed over.
fn just_item(text: &str) -> (&str, &str) {
    let split = |at: usize| (&text[..at], text.get(at + 1..).unwrap_or(""));
    if text.starts_with([' ', '\t']) {
        return split(text.find('\n').unwrap_or(text.len()));
    }
    let mut depth = 0usize;
    let mut rest = text;
    loop {
        match after_string(rest) {
            Some(Some(after)) => {
                rest = after;
                continue;
            }
            Some(None) => return (text, ""),
            None => {}
        }
        let mut chars = rest.chars();
        match chars.next() {
            None => return (text, ""),
            Some('\n') if depth == 0 => return split(text.len() - rest.len()),
            // A line ending in a backslash goes on on the next.
            Some('\\') if chars.as_str().starts_with(['\n', '\r']) => {
                chars.next();
            }
            Some('#') => {
                rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
                continue;
            }
            Some('(' | '[' | '{') => depth += 1,
            Some(')' | ']' | '}') => depth = depth.saturating_sub(1),
            Some(_) => {}
        }
        rest = chars.as_str();
    }
}

/// The names of the attributes in `[a, b('x'), c: 'y']`, from after the `[`.
fn attribute_names(list: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = list;
    let mut depth = 0usize;
    let mut expecting_name = true;
    loop {
        if let Some(after) = after_string(rest) {
            let Some(after) = after else { break };
            rest = after;
            continue;
        }
        if expecting_name {
            let trimmed = rest.trim_start();
            let end = name_end(trimmed);
            if end > 0 {
                names.push(&trimmed[..end]);
                rest = &trimmed[end..];
                expecting_name = false;
                continue;
            }
        }
        let mut chars = rest.chars();
        match chars.next() {
            None => break,
            Some('(') => depth += 1,
            Some(')') => depth = depth.saturating_sub(1),
            Some(',') if depth == 0 => expecting_name = true,
            Some(']') if depth == 0 => break,
            Some(_) => {}
        }
        rest = chars.as_str();
    }
    names
}

/// Whether a recipe with these attributes is run on `os`: one with no
/// system named is run everywhere, and so is any where the system is
/// not known.
fn runs_on(attributes: &[&str], os: Option<&str>) -> bool {
    const SYSTEMS: [&str; 9] = [
        "linux",
        "macos",
        "windows",
        "unix",
        "openbsd",
        "freebsd",
        "netbsd",
        "dragonfly",
        "android",
    ];
    let mut named = attributes.iter().filter(|attribute| SYSTEMS.contains(attribute)).peekable();
    let Some(os) = os else {
        return true;
    };
    named.peek().is_none()
        || named.any(|system| *system == os || (*system == "unix" && os != "windows"))
}

/// The name of the recipe a justfile item defines, and whether it needs
/// arguments to run. Assignments (`x := 1`), settings, aliases, imports
/// and modules are not recipes.
fn recipe_header(item: &str) -> Option<(&str, bool)> {
    let item = item.strip_prefix('@').unwrap_or(item);
    let end = name_end(item);
    let name = &item[..end];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        return None;
    }
    let mut rest = &item[end..];
    let mut needs_arguments = false;
    loop {
        rest = skip_space(rest);
        if let Some(after) = rest.strip_prefix(':') {
            return (!after.starts_with('=')).then_some((name, needs_arguments));
        }
        // A parameter: `+` (one or more) or `*` (any number), `$` to
        // export it, its name, and `=` and a default value.
        let variadic = rest.chars().next().filter(|c| matches!(c, '+' | '*'));
        if variadic.is_some() {
            rest = skip_space(&rest[1..]);
        }
        if let Some(after) = rest.strip_prefix('$') {
            rest = skip_space(after);
        }
        let end = name_end(rest);
        if end == 0 {
            return None;
        }
        rest = skip_space(&rest[end..]);
        if let Some(after) = rest.strip_prefix('=') {
            rest = after_value(skip_space(after))?;
        } else if variadic != Some('*') {
            needs_arguments = true;
        }
    }
}

/// What follows a parameter's default value: a string (`x'~'` too, a
/// string the shell expands), an expression in parentheses, a function
/// call, or a variable's name.
fn after_value(text: &str) -> Option<&str> {
    if let Some(after) = after_string(text.strip_prefix('x').unwrap_or(text)) {
        return after;
    }
    let end = name_end(text);
    let rest = &text[end..];
    if !rest.starts_with('(') {
        return (end > 0).then_some(rest);
    }
    let mut depth = 0usize;
    let mut rest = rest;
    loop {
        if let Some(after) = after_string(rest) {
            rest = after?;
            continue;
        }
        let mut chars = rest.chars();
        match chars.next()? {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(chars.as_str());
                }
            }
            _ => {}
        }
        rest = chars.as_str();
    }
}

/// What a script is launched with: the command for a login shell, and the
/// environment that tells it about the worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub command: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
}

impl Launch {
    /// Seed `PATH` with Tempest's resolved search path unless the script's
    /// parameters already override `PATH` (matching tempest2's env ordering).
    pub fn with_default_path(mut self, path: &str) -> Self {
        if !path.is_empty() {
            self.env.entry("PATH".to_owned()).or_insert_with(|| path.to_owned());
        }
        self
    }
}

/// How to run a script: inline text, or a script file. `None` when
/// neither is given. `remote_repos` are the `owner/name` of the
/// repository's remotes; `params` are the script's own parameters.
///
/// A script file is named to zsh by where it is (`script_file`), which
/// is the file Edit opens: a path that begins with `/` is never read as
/// an option, as a file called `-n` would be, and a `~` kept from before
/// is the home directory, which zsh would not make of an argument.
pub fn launch(
    worktree_path: &str,
    worktree_name: &str,
    remote_repos: &[String],
    script: Option<&str>,
    script_path: Option<&str>,
    params: &BTreeMap<String, String>,
    home: &Path,
) -> Option<Launch> {
    let command =
        match (script_path.filter(|path| !path.is_empty()), script.filter(|text| !text.is_empty()))
        {
            (Some(path), _) => {
                let file = script_file(path, worktree_path, home);
                let shell = crate::shell::login_shell().to_owned();
                vec![shell, "-l".to_owned(), file.to_string_lossy().into_owned()]
            }
            (None, Some(text)) => {
                let shell = crate::shell::login_shell().to_owned();
                vec![shell, "-l".to_owned(), "-c".to_owned(), text.to_owned()]
            }
            (None, None) => return None,
        };
    let mut env = BTreeMap::from([
        ("REMOTE_REPOS".to_owned(), remote_repos.join(" ")),
        ("WORKTREE_NAME".to_owned(), worktree_name.to_owned()),
        // Its name from before worktrees were called that; tempest2 sets only this.
        ("WORKSPACE_NAME".to_owned(), worktree_name.to_owned()),
    ]);
    env.extend(params.clone());
    Some(Launch { command, cwd: worktree_path.to_owned(), env })
}

/// How to run a script in a folder on another machine: like [`launch`],
/// with the user's login shell there in place of zsh here, so that its
/// start-up files set `PATH` as they do in a terminal on that machine.
/// Nothing of this Mac's environment goes with it: no `PATH` is seeded.
///
/// A script file is found as it would be here, with what stands for the
/// home directory (a `~`, or this Mac's home directory, which a `~` was
/// turned into when the script was saved) taken as the home directory
/// there. The command is for `/bin/sh` on the host, which starts the
/// login shell; the cwd is the folder there.
pub fn host_launch(
    remote_worktree: &str,
    worktree_name: &str,
    remote_repos: &[String],
    script: Option<&str>,
    script_path: Option<&str>,
    params: &BTreeMap<String, String>,
    local_home: &Path,
) -> Option<Launch> {
    use crate::agents::shell_quote;
    const LOGIN_SHELL: &str = r#"exec "${SHELL:-/bin/sh}" -l"#;
    let line =
        match (script_path.filter(|path| !path.is_empty()), script.filter(|text| !text.is_empty()))
        {
            (Some(path), _) => {
                format!("{LOGIN_SHELL} {}", host_script_file(path, remote_worktree, local_home))
            }
            (None, Some(text)) => format!("{LOGIN_SHELL} -c {}", shell_quote(text)),
            (None, None) => return None,
        };
    let mut env = BTreeMap::from([
        ("REMOTE_REPOS".to_owned(), remote_repos.join(" ")),
        ("WORKTREE_NAME".to_owned(), worktree_name.to_owned()),
        ("WORKSPACE_NAME".to_owned(), worktree_name.to_owned()),
    ]);
    env.extend(params.clone());
    Some(Launch {
        command: vec!["/bin/sh".to_owned(), "-c".to_owned(), line],
        cwd: remote_worktree.to_owned(),
        env,
    })
}

/// A script file's path on another machine, as a word for `/bin/sh`
/// there: under `"$HOME"` when it is under the home directory, as it is
/// when absolute, and in the folder otherwise.
fn host_script_file(script_path: &str, remote_worktree: &str, local_home: &Path) -> String {
    use crate::agents::shell_quote;
    let typed = script_path.trim();
    let home = local_home.to_string_lossy();
    let home = home.trim_end_matches('/');
    let under_home = if typed == "~" {
        Some("")
    } else if let Some(rest) = typed.strip_prefix("~/") {
        Some(rest)
    } else if !home.is_empty() {
        typed.strip_prefix(home).and_then(|rest| match rest {
            "" => Some(""),
            rest => rest.strip_prefix('/'),
        })
    } else {
        None
    };
    match under_home {
        Some("") => r#""$HOME""#.to_owned(),
        Some(rest) => format!(r#""$HOME"/{}"#, shell_quote(rest.trim_start_matches('/'))),
        None if typed.starts_with('/') => shell_quote(typed),
        None => shell_quote(&crate::hosts::join_remote_path(remote_worktree, typed)),
    }
}

/// What a script file made here starts as.
pub const NEW_SCRIPT_FILE: &str = "#!/bin/zsh\n\n";

/// A script file's path as it is kept (`scriptPath`, as tempest2 keeps
/// it): what was typed, with a leading `~` made the home directory. The
/// path is handed to zsh as an argument, where `~` would not be
/// expanded.
pub fn kept_script_path(typed: &str, home: &Path) -> String {
    let typed = typed.trim();
    let home = home.to_string_lossy();
    match typed.strip_prefix('~') {
        Some("") => home.into_owned(),
        Some(rest) if rest.starts_with('/') => format!("{}{rest}", home.trim_end_matches('/')),
        _ => typed.to_owned(),
    }
}

/// Where a script's file is, for editing it and for running it alike: a
/// leading `~` is the home directory (settings kept by tempest2 may
/// still have one), an absolute path is as given, and any other is in
/// the worktree, which is where the script is run from.
pub fn script_file(script_path: &str, worktree_path: &str, home: &Path) -> PathBuf {
    let path = PathBuf::from(kept_script_path(script_path, home));
    if path.is_absolute() { path } else { Path::new(worktree_path).join(path) }
}

/// Make a script's file, with the directories above it, if it is not
/// there yet. One that exists is left exactly as it is. Blocks.
pub fn ensure_script_file(file: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).open(file) {
        Ok(mut made) => made.write_all(NEW_SCRIPT_FILE.as_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Unsaved inputs for a custom script being added or edited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomScriptDraft<'a> {
    pub name: &'a str,
    pub from_file: bool,
    pub command: &'a str,
    pub file_path: &'a str,
    /// `(display_name, env_var_name)` pairs as typed in the form.
    pub parameters: &'a [(String, String)],
    pub output_behavior: ScriptOutputBehavior,
}

/// Whether the draft has a script or file path to run.
pub fn draft_has_script(draft: &CustomScriptDraft<'_>) -> bool {
    if draft.from_file {
        !draft.file_path.trim().is_empty()
    } else {
        !draft.command.trim().is_empty()
    }
}

/// Whether the draft has anything filled in (used when deciding if an open
/// new-script form should be validated on dialog Save).
pub fn draft_is_empty(draft: &CustomScriptDraft<'_>) -> bool {
    draft.name.trim().is_empty()
        && !draft_has_script(draft)
        && draft.parameters.is_empty()
        && draft.output_behavior == ScriptOutputBehavior::KeepOpen
}

/// Validate a script's parameters as `(display_name, env_var_name)` pairs.
pub fn validate_parameters(raw: &[(String, String)]) -> Result<Vec<ScriptParameter>, String> {
    let mut parameters = Vec::with_capacity(raw.len());
    for (raw_display, raw_name) in raw {
        let display_name = raw_display.trim();
        let name = raw_name.trim();
        if display_name.is_empty() {
            return Err("Every parameter needs a display name".to_owned());
        }
        if name.is_empty() {
            return Err("Every parameter needs an environment variable name".to_owned());
        }
        if !is_valid_env_var_name(name) {
            return Err(format!("“{name}” cannot be the name of a parameter"));
        }
        if parameters.iter().any(|known: &ScriptParameter| known.name == name) {
            return Err(format!("{name} is asked for twice"));
        }
        parameters
            .push(ScriptParameter { name: name.to_owned(), display_name: display_name.to_owned() });
    }
    Ok(parameters)
}

/// Validate a custom script draft and build its `CustomScript` entry.
/// When editing an existing script, pass `existing` so its `id`,
/// `show_output` and `run_mode` are preserved; otherwise `new_id` is used.
pub fn build_custom_script(
    draft: &CustomScriptDraft<'_>,
    existing: Option<&CustomScript>,
    new_id: String,
    home: &Path,
) -> Result<CustomScript, String> {
    let name = draft.name.trim().to_owned();
    let runs = if draft.from_file {
        kept_script_path(draft.file_path, home)
    } else {
        draft.command.to_owned()
    };
    let has_runs = if draft.from_file { !runs.is_empty() } else { !runs.trim().is_empty() };
    if name.is_empty() || !has_runs {
        return Err(if draft.from_file {
            "A script needs both a name and a file".to_owned()
        } else {
            "A script needs both a name and a command".to_owned()
        });
    }
    let parameters = validate_parameters(draft.parameters)?;
    Ok(CustomScript {
        id: existing.map(|script| script.id.clone()).unwrap_or(new_id),
        name,
        script: if draft.from_file { String::new() } else { runs.clone() },
        script_path: draft.from_file.then_some(runs),
        parameters: (!parameters.is_empty()).then_some(parameters),
        show_output: existing.and_then(|script| script.show_output),
        run_mode: existing.and_then(|script| script.run_mode),
        output_behavior: (draft.output_behavior != ScriptOutputBehavior::KeepOpen)
            .then_some(draft.output_behavior),
    })
}

/// Insert a new custom script or replace the one with `editing_id` in place,
/// preserving its position, `id`, `show_output` and `run_mode`.
pub fn upsert_custom_script(
    scripts: &mut Option<Vec<CustomScript>>,
    editing_id: Option<&str>,
    draft: &CustomScriptDraft<'_>,
    new_id: String,
    home: &Path,
) -> Result<(), String> {
    let existing_index =
        editing_id.and_then(|id| scripts.as_ref()?.iter().position(|script| script.id == id));
    let existing = existing_index.and_then(|index| scripts.as_ref()?.get(index));
    let built = build_custom_script(draft, existing, new_id, home)?;
    let list = scripts.get_or_insert_with(Vec::new);
    match existing_index {
        Some(index) => list[index] = built,
        None => list.push(built),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in files {
            std::fs::write(dir.path().join(name), contents).unwrap();
        }
        dir
    }

    fn names(scripts: &[Script]) -> Vec<&str> {
        scripts.iter().map(|script| script.name.as_str()).collect()
    }

    #[test]
    fn a_scripts_name_is_one_word_to_the_shell() {
        let command = |name: &str| named_script("npm run", name).command;
        assert_eq!(command("build:prod"), "npm run build:prod");
        assert_eq!(command("build preview"), "npm run 'build preview'");
        assert_eq!(command("x; rm -rf ~"), "npm run 'x; rm -rf ~'");
        assert_eq!(command("it's"), "npm run 'it'\\''s'");
        assert_eq!(command("--help"), "npm run -- --help");
    }

    #[test]
    fn package_scripts_use_the_projects_package_manager() {
        let package = r#"{ "name": "x", "scripts": { "dev": "vite", "test": "vitest", "build:all": "tsc" } }"#;
        let npm = project(&[("package.json", package)]);
        let scripts = package_scripts(npm.path());
        assert_eq!(names(&scripts), ["dev", "test", "build:all"], "in the order they are written");
        assert_eq!(scripts[0].command, "npm run dev");
        for (lock, runner) in [
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("yarn.lock", "yarn"),
            ("pnpm-lock.yaml", "pnpm"),
        ] {
            let dir = project(&[("package.json", package), (lock, "")]);
            assert_eq!(package_scripts(dir.path())[2].command, format!("{runner} run build:all"));
        }
        assert!(package_scripts(project(&[]).path()).is_empty());
        assert!(package_scripts(project(&[("package.json", "{ not json")]).path()).is_empty());
        assert!(
            package_scripts(project(&[("package.json", r#"{ "scripts": [] }"#)]).path()).is_empty()
        );
    }

    #[test]
    fn maven_offers_the_lifecycle_and_known_plugin_goals() {
        let pom = r#"<project><build><plugins>
            <plugin><groupId>org.springframework.boot</groupId>
              <artifactId> spring-boot-maven-plugin </artifactId></plugin>
            <!-- <plugin><artifactId>jetty-maven-plugin</artifactId></plugin> -->
            <plugin><artifactId>flyway-maven-plugin</artifactId></plugin>
            <plugin><artifactId>some-other-plugin</artifactId></plugin>
            <plugin><artifactId>flyway-maven-plugin</artifactId></plugin>
        </plugins></build></project>"#;
        let dir = project(&[("pom.xml", pom)]);
        let scripts = maven_scripts(dir.path());
        assert_eq!(
            names(&scripts),
            [
                "clean",
                "compile",
                "test",
                "package",
                "verify",
                "install",
                "clean install",
                "spring-boot:run",
                "flyway:migrate",
                "flyway:info"
            ]
        );
        assert_eq!(scripts[6].command, "mvn clean install");
        // The wrapper, when the project has one.
        let wrapped = project(&[("pom.xml", "<project/>"), ("mvnw", "")]);
        assert_eq!(maven_scripts(wrapped.path())[0].command, "./mvnw clean");
        assert!(maven_scripts(project(&[]).path()).is_empty());
    }

    #[test]
    fn gradle_offers_lifecycle_plugin_and_the_builds_own_tasks() {
        let build = r#"
            plugins {
                id 'org.springframework.boot' version '3.2.0'
                id("com.diffplug.spotless")
                application
                // id 'io.quarkus'
            }
            /* apply plugin: 'com.android.application' */
            apply plugin: 'org.flywaydb.flyway'
            repositories { maven { url "https://repo.example.com/x" } }
            tasks.register("seedDatabase") { doLast { } }
            task deployDocs { }
            tasks.register<Copy>("copyAssets") { }
            task  seedDatabase(type: Exec) { }
        "#;
        let dir = project(&[("build.gradle", build)]);
        let scripts = gradle_scripts(dir.path());
        assert_eq!(
            names(&scripts),
            [
                "clean",
                "build",
                "assemble",
                "check",
                "test",
                "jar",
                "javadoc",
                "tasks",
                "dependencies",
                "bootRun",
                "bootJar",
                "spotlessApply",
                "spotlessCheck",
                "flywayMigrate",
                "flywayInfo",
                "seedDatabase",
                "copyAssets",
                "deployDocs"
            ]
        );
        assert_eq!(scripts[9].command, "gradle bootRun");

        // Kotlin build files, the kotlin("jvm") shorthand, and the wrapper.
        let kts = project(&[
            ("build.gradle.kts", "plugins {\n  kotlin(\"jvm\") version \"2.0\"\n}\n"),
            ("gradlew", ""),
        ]);
        let scripts = gradle_scripts(kts.path());
        assert!(names(&scripts).contains(&"compileKotlin"));
        assert_eq!(scripts[0].command, "./gradlew clean");
        assert!(gradle_scripts(project(&[]).path()).is_empty());
    }

    #[test]
    fn just_offers_the_recipes_that_need_no_arguments() {
        let justfile = r#"
set shell := ["bash", "-c"]
set dotenv-load
export RUST_LOG := "info"
version := `git describe`
banner := '''
fake: not a recipe
'''
alias b := build
import 'extra.just'
mod tools

# The first recipe is the default.
default: build

# Build it.
build *flags:
    cargo build {{flags}}
    echo done:

@test filter='' $RUST_BACKTRACE="1": build
    cargo test {{filter}}

deploy target:
    ./deploy.sh {{target}}

publish +crates:
    cargo publish

serve port=(8000 + 80) host="0.0.0.0":
    python -m http.server {{port}}

_helper:
    echo hidden

[private]
# A doc comment between the attribute and the recipe.
secret:
    echo hidden

[group('ci'), no-cd]
lint-all:
    cargo clippy

[linux]
build:
    echo again
"#;
        let dir = project(&[("justfile", justfile)]);
        let scripts = just_scripts(dir.path());
        assert_eq!(names(&scripts), ["default", "build", "test", "serve", "lint-all"]);
        assert_eq!(scripts[3].command, "just serve");
        assert_eq!(scripts[4].command, "just lint-all");

        let dotted = project(&[(".justfile", "check:\n    true\n")]);
        assert_eq!(names(&just_scripts(dotted.path())), ["check"]);
        assert!(just_scripts(project(&[]).path()).is_empty());
        assert!(just_scripts(project(&[("justfile", "x := 1\n")]).path()).is_empty());

        let on = |os: &str, justfile: &str| -> Vec<String> {
            let files = BuildFiles {
                texts: BTreeMap::from([("justfile".to_owned(), justfile.to_owned())]),
                os: Some(os.to_owned()),
                ..BuildFiles::default()
            };
            just_scripts_in(&files).into_iter().map(|script| script.name).collect()
        };
        // Only those for the system they run on.
        let systems = "[linux]\npackage:\n    a\n[macos]\npackage:\n    b\n\
                       [linux]\nlinux-only:\n    c\n[unix]\nanywhere:\n    d\n";
        assert_eq!(on("macos", systems), ["package", "anywhere"]);
        assert_eq!(on("linux", systems), ["package", "linux-only", "anywhere"]);
        // An attribute's arguments are not attributes.
        assert_eq!(on("macos", "[group('private')]\nbuild:\n    a\n"), ["build"]);
        // Spaces in a parameter, and a header over several lines.
        assert_eq!(
            on(
                "macos",
                "build target = 'debug' * flags:\n    a\nshow text=('a'\n    + 'b'):\n    b\n"
            ),
            ["build", "show"]
        );
        // Comments and strings over several lines say nothing of recipes.
        assert!(on("macos", "# ```\n[private]\n# ```\ndeploy:\n    a\n").is_empty());
        assert_eq!(on("macos", "message := '\nticket-4815:\n'\nbuild:\n    a\n"), ["build"]);
        // A byte order mark before an attribute.
        assert!(on("macos", "\u{feff}[private]\ndeploy:\n    a\n").is_empty());
        // Function calls, strings the shell expands, and backslashed line breaks.
        assert_eq!(
            on(
                "macos",
                "serve port=env('PORT', '8000') dir=x'~':\n    a\nbuild \\\n  profile='debug':\n    b\n\
                 message := \\\n  '\nticket-4815:\n'\nlint:\n    c\n"
            ),
            ["serve", "build", "lint"]
        );
        // `just` will not choose between two justfiles, so neither is read.
        let both = project(&[("justfile", "build:\n    a\n"), (".justfile", "lint:\n    b\n")]);
        assert!(just_scripts(both.path()).is_empty());
        // A named pipe is not read: that would wait for a writer.
        let pipe = project(&[]);
        let made = std::process::Command::new("mkfifo").arg(pipe.path().join("justfile")).status();
        if made.is_ok_and(|status| status.success()) {
            assert!(just_scripts(pipe.path()).is_empty());
        }
        // The last definition counts.
        let twice = "set allow-duplicate-recipes\ndeploy:\n    a\n[private]\ndeploy:\n    b\n";
        assert!(on("macos", twice).is_empty());
    }

    #[test]
    fn build_files_read_here_or_listed_there_give_the_same_scripts() {
        let package = r#"{ "scripts": { "dev": "vite" } }"#;
        let dir = project(&[
            ("package.json", package),
            ("yarn.lock", ""),
            ("build.gradle.kts", "plugins { application }"),
            ("gradlew", ""),
            // A case `just` takes, though none of the usual ones.
            ("JUSTFILE", "dev:\n    vite\n"),
        ]);
        let here = BuildFiles::read_local(dir.path());
        // What a host says: which files are there (the listing script,
        // run by `/bin/sh` in the folder), then the text of the build files.
        let listed = std::process::Command::new("/bin/sh")
            .args(["-c", PRESENT_FILES_SCRIPT, "_"])
            .args(BUILD_FILES)
            .args(MARKER_FILES)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let listing = String::from_utf8(listed.stdout).unwrap();
        let (os, present) = read_listing(&listing);
        let mut there = BuildFiles { os, ..BuildFiles::default() };
        for name in present {
            there.present.insert(name.to_owned());
            if is_build_file(name) {
                let text = std::fs::read_to_string(dir.path().join(name)).unwrap();
                there.texts.insert(name.to_owned(), text);
            }
        }
        assert_eq!(here, there);
        assert_eq!(package_scripts_in(&there)[0].command, "yarn run dev");
        assert_eq!(gradle_scripts_in(&there)[0].command, "./gradlew clean");
        assert_eq!(just_scripts_in(&there)[0].command, "just dev");
        assert!(maven_scripts_in(&there).is_empty());
        assert!(package_scripts_in(&BuildFiles::default()).is_empty());
        assert!(just_scripts_in(&BuildFiles::default()).is_empty());
    }

    #[test]
    fn a_script_on_a_host_runs_in_the_login_shell_there() {
        let home = Path::new("/Users/me");
        let params = BTreeMap::from([("TARGET".to_owned(), "prod".to_owned())]);
        let repos = vec!["acme/app".to_owned()];
        let launch = |script: Option<&str>, path: Option<&str>| {
            host_launch("/srv/app", "feature", &repos, script, path, &params, home)
        };
        let inline = launch(Some("npm run dev"), None).unwrap();
        assert_eq!(
            inline.command,
            ["/bin/sh", "-c", r#"exec "${SHELL:-/bin/sh}" -l -c 'npm run dev'"#]
        );
        assert_eq!(inline.cwd, "/srv/app");
        assert_eq!(inline.env["REMOTE_REPOS"], "acme/app");
        assert_eq!(inline.env["WORKTREE_NAME"], "feature");
        assert_eq!(inline.env["WORKSPACE_NAME"], "feature");
        assert_eq!(inline.env["TARGET"], "prod");
        assert!(!inline.env.contains_key("PATH"), "nothing of this Mac's PATH");

        let file = |path: &str| launch(None, Some(path)).unwrap().command[2].clone();
        let run = r#"exec "${SHELL:-/bin/sh}" -l"#;
        assert_eq!(file("scripts/go.sh"), format!("{run} '/srv/app/scripts/go.sh'"));
        assert_eq!(file("/opt/go.sh"), format!("{run} '/opt/go.sh'"));
        assert_eq!(file("~/bin/go.sh"), format!(r#"{run} "$HOME"/'bin/go.sh'"#));
        assert_eq!(file("/Users/me/bin/go.sh"), format!(r#"{run} "$HOME"/'bin/go.sh'"#));
        assert_eq!(file("/Users/meow/go.sh"), format!("{run} '/Users/meow/go.sh'"));
        assert_eq!(file("it's.sh"), format!(r#"{run} '/srv/app/it'\''s.sh'"#));
        // A file wins over inline text, as here; neither is nothing to run.
        assert!(launch(Some("x"), Some("go.sh")).unwrap().command[2].ends_with("go.sh'"));
        assert!(launch(None, None).is_none());
        assert!(launch(Some(""), Some("")).is_none());
    }

    #[test]
    fn a_host_scripts_line_runs_what_it_says() {
        // `/bin/sh` reads the line as a host's would; a stand-in login
        // shell shows what it is handed.
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf '[%s]' \"$@\"\n").unwrap();
        std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let ran = |launch: Launch| {
            let out = std::process::Command::new(&launch.command[0])
                .args(&launch.command[1..])
                .env("SHELL", &shell)
                .env("HOME", "/home/far")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let params = BTreeMap::new();
        let home = Path::new("/Users/me");
        let text = "echo \"it's\" $HOME; ls";
        let inline = host_launch("/srv", "w", &[], Some(text), None, &params, home).unwrap();
        assert_eq!(ran(inline), format!("[-l][-c][{text}]"));
        let file = host_launch("/srv", "w", &[], None, Some("~/a b.sh"), &params, home).unwrap();
        assert_eq!(ran(file), "[-l][/home/far/a b.sh]");
    }

    #[test]
    fn a_script_is_launched_in_a_login_shell_told_about_the_worktree() {
        let remotes = vec!["me/app".to_owned(), "upstream/app".to_owned()];
        let params = BTreeMap::from([("TARGET".to_owned(), "staging".to_owned())]);
        let home = Path::new("/Users/me");
        let inline =
            launch("/ws/app", "fix-login", &remotes, Some("make deploy"), None, &params, home)
                .unwrap();
        assert_eq!(inline.command, [crate::shell::login_shell(), "-l", "-c", "make deploy"]);
        assert_eq!(inline.cwd, "/ws/app");
        assert_eq!(inline.env["REMOTE_REPOS"], "me/app upstream/app");
        assert_eq!(inline.env["WORKTREE_NAME"], "fix-login");
        assert_eq!(inline.env["WORKSPACE_NAME"], "fix-login");
        assert_eq!(inline.env["TARGET"], "staging");
        // Resolved PATH is seeded unless a parameter overrides PATH.
        let seeded = inline.clone().with_default_path("/opt/homebrew/bin:/usr/bin");
        assert_eq!(seeded.env["PATH"], "/opt/homebrew/bin:/usr/bin");
        let custom_path = BTreeMap::from([("PATH".to_owned(), "/custom/bin".to_owned())]);
        let overridden =
            launch("/ws/app", "fix-login", &remotes, Some("env"), None, &custom_path, home)
                .unwrap()
                .with_default_path("/opt/homebrew/bin:/usr/bin");
        assert_eq!(overridden.env["PATH"], "/custom/bin");
        // A script file wins over inline text.
        let none = BTreeMap::new();
        let file =
            launch("/ws/app", "x", &[], Some("ignored"), Some("/ws/app/run.sh"), &none, home)
                .unwrap();
        assert_eq!(file.command, [crate::shell::login_shell(), "-l", "/ws/app/run.sh"]);
        assert_eq!(launch("/ws/app", "x", &[], None, None, &none, home), None);
        assert_eq!(launch("/ws/app", "x", &[], Some(""), Some(""), &none, home), None);
    }

    #[test]
    fn a_script_file_is_run_from_where_it_is_edited() {
        let home = Path::new("/Users/me");
        for (kept, file) in [
            // A name zsh would take for an option is a path to it.
            ("-n", "/ws/app/-n"),
            ("--version", "/ws/app/--version"),
            ("scripts/run.sh", "/ws/app/scripts/run.sh"),
            // As tempest2 kept them: the home directory, not a directory
            // called `~` in the worktree.
            ("~/scripts/build.sh", "/Users/me/scripts/build.sh"),
            ("~", "/Users/me"),
            ("/opt/run.sh", "/opt/run.sh"),
            // Another user's home is not ours to guess.
            ("~other/run.sh", "/ws/app/~other/run.sh"),
        ] {
            assert_eq!(script_file(kept, "/ws/app", home), Path::new(file), "{kept}");
            let launched =
                launch("/ws/app", "x", &[], None, Some(kept), &BTreeMap::new(), home).unwrap();
            assert_eq!(launched.command, [crate::shell::login_shell(), "-l", file], "{kept}");
            assert_eq!(launched.cwd, "/ws/app");
        }
    }

    #[test]
    fn a_script_file_is_found_and_made_where_its_path_says() {
        let home = Path::new("/Users/me");
        assert_eq!(kept_script_path(" ~/bin/run.sh ", home), "/Users/me/bin/run.sh");
        assert_eq!(kept_script_path("~", home), "/Users/me");
        assert_eq!(kept_script_path("/opt/run.sh", home), "/opt/run.sh");
        assert_eq!(kept_script_path("scripts/run.sh", home), "scripts/run.sh");
        // Another user's home is not ours to guess.
        assert_eq!(kept_script_path("~other/run.sh", home), "~other/run.sh");

        assert_eq!(script_file("/opt/run.sh", "/ws/app", home), Path::new("/opt/run.sh"));
        assert_eq!(
            script_file("scripts/run.sh", "/ws/app", home),
            Path::new("/ws/app/scripts/run.sh")
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scripts/deploy.sh");
        ensure_script_file(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), NEW_SCRIPT_FILE);
        // One that is there is not written over.
        std::fs::write(&file, "echo mine\n").unwrap();
        ensure_script_file(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "echo mine\n");
        // And the launch runs the file as tempest2 does.
        let path = file.to_string_lossy();
        let launched = launch("/ws/app", "x", &[], Some(""), Some(&path), &BTreeMap::new(), home);
        assert_eq!(launched.unwrap().command, [crate::shell::login_shell(), "-l", path.as_ref()]);
    }

    #[test]
    fn custom_script_parameters_are_validated() {
        let pair = |display: &str, name: &str| (display.to_owned(), name.to_owned());
        assert_eq!(validate_parameters(&[]), Ok(vec![]));
        assert_eq!(
            validate_parameters(&[
                pair(" Branch name ", " BRANCH_NAME "),
                pair("Ticket", "TICKET"),
            ]),
            Ok(vec![
                ScriptParameter {
                    name: "BRANCH_NAME".to_owned(),
                    display_name: "Branch name".to_owned(),
                },
                ScriptParameter { name: "TICKET".to_owned(), display_name: "Ticket".to_owned() },
            ])
        );
        assert!(validate_parameters(&[pair("", "TICKET")]).is_err());
        assert!(validate_parameters(&[pair("Ticket", "")]).is_err());
        assert!(validate_parameters(&[pair("Bad", "two words")]).is_err());
        assert!(validate_parameters(&[pair("First", "DUP"), pair("Second", "DUP")]).is_err());
    }

    #[test]
    fn custom_scripts_can_be_added_and_edited_in_place() {
        use crate::types::ScriptRunMode;

        let home = Path::new("/Users/me");
        let mut scripts: Option<Vec<CustomScript>> = None;

        // Add an inline multiline script with a parameter.
        let params = vec![("Target env".to_owned(), "TARGET_ENV".to_owned())];
        let draft = CustomScriptDraft {
            name: " Deploy ",
            from_file: false,
            command: "echo deploying\n./deploy.sh $TARGET_ENV",
            file_path: "",
            parameters: &params,
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        assert!(draft_has_script(&draft));
        assert!(!draft_is_empty(&draft));
        upsert_custom_script(&mut scripts, None, &draft, "id-1".to_owned(), home).unwrap();
        assert_eq!(
            scripts.as_ref().unwrap()[0].output_behavior,
            Some(ScriptOutputBehavior::CloseOnComplete)
        );

        // Add a second script so we can verify in-place replacement keeps order.
        let second = CustomScriptDraft {
            name: "Lint",
            from_file: false,
            command: "npm run lint",
            file_path: "",
            parameters: &[],
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        upsert_custom_script(&mut scripts, None, &second, "id-2".to_owned(), home).unwrap();
        assert_eq!(scripts.as_ref().unwrap()[1].output_behavior, None);

        // Simulate tempest2 metadata on the first script.
        scripts.as_mut().unwrap()[0].show_output = Some(true);
        scripts.as_mut().unwrap()[0].run_mode = Some(ScriptRunMode::BottomPane);

        // Edit the first script in place: switch to a file script with ~ expansion and drop params.
        let edited = CustomScriptDraft {
            name: "Deploy (file)",
            from_file: true,
            command: "ignored inline",
            file_path: " ~/bin/deploy.sh ",
            parameters: &[],
            output_behavior: ScriptOutputBehavior::NotifyOnly,
        };
        upsert_custom_script(&mut scripts, Some("id-1"), &edited, "unused".to_owned(), home)
            .unwrap();

        let list = scripts.as_ref().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "id-1");
        assert_eq!(list[0].name, "Deploy (file)");
        assert_eq!(list[0].script, "");
        assert_eq!(list[0].script_path.as_deref(), Some("/Users/me/bin/deploy.sh"));
        assert_eq!(list[0].parameters, None);
        assert_eq!(list[0].show_output, Some(true));
        assert_eq!(list[0].run_mode, Some(ScriptRunMode::BottomPane));
        assert_eq!(list[0].output_behavior, Some(ScriptOutputBehavior::NotifyOnly));
        assert_eq!(list[1].id, "id-2");
        assert_eq!(list[1].output_behavior, None);

        // Missing name or script is refused with a mode-specific message.
        let missing_cmd = CustomScriptDraft {
            name: "Empty",
            from_file: false,
            command: "   \n ",
            file_path: "",
            parameters: &[],
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        assert!(!draft_has_script(&missing_cmd));
        assert_eq!(
            upsert_custom_script(&mut scripts, None, &missing_cmd, "id-3".to_owned(), home),
            Err("A script needs both a name and a command".to_owned())
        );

        let missing_file = CustomScriptDraft {
            name: "Empty file",
            from_file: true,
            command: "echo ignored",
            file_path: "  ",
            parameters: &[],
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        assert!(!draft_has_script(&missing_file));
        assert_eq!(
            upsert_custom_script(&mut scripts, None, &missing_file, "id-4".to_owned(), home),
            Err("A script needs both a name and a file".to_owned())
        );

        let blank = CustomScriptDraft {
            name: " ",
            from_file: false,
            command: " ",
            file_path: "",
            parameters: &[],
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        assert!(draft_is_empty(&blank));

        let non_default_behavior =
            CustomScriptDraft { output_behavior: ScriptOutputBehavior::CloseOnComplete, ..blank };
        assert!(!draft_is_empty(&non_default_behavior));
    }
}
