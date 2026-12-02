//! The scripts a worktree offers to run: those in its `package.json`,
//! and the usual Maven and Gradle tasks when it is such a project.
//!
//! Discovery reads build files as text. It makes no attempt to evaluate
//! them: what is found is what is written down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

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

/// The `scripts` of `package.json`, run with whichever package manager
/// the lock file says the project uses.
pub fn package_scripts(worktree: &Path) -> Vec<Script> {
    let Ok(raw) = std::fs::read(worktree.join("package.json")) else {
        return Vec::new();
    };
    let Ok(package) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(scripts) = package["scripts"].as_object() else {
        return Vec::new();
    };
    let has = |file: &str| worktree.join(file).exists();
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
    let Ok(raw) = std::fs::read_to_string(worktree.join("pom.xml")) else {
        return Vec::new();
    };
    let runner = if worktree.join("mvnw").exists() { "./mvnw" } else { "mvn" };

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
    let Some(raw) = ["build.gradle", "build.gradle.kts"]
        .iter()
        .find_map(|name| std::fs::read_to_string(worktree.join(name)).ok())
    else {
        return Vec::new();
    };
    let runner = if worktree.join("gradlew").exists() { "./gradlew" } else { "gradle" };

    // Without comments. A `//` after a colon is part of a URL, not a comment.
    static BLOCK_COMMENT: OnceLock<Regex> = OnceLock::new();
    static LINE_COMMENT: OnceLock<Regex> = OnceLock::new();
    let text = regex(&BLOCK_COMMENT, r"(?s)/\*.*?\*/").replace_all(&raw, "");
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

/// What a script is launched with: the command for a login shell, and the
/// environment that tells it about the worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub command: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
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
                vec!["/bin/zsh".to_owned(), "-l".to_owned(), file.to_string_lossy().into_owned()]
            }
            (None, Some(text)) => {
                vec!["/bin/zsh".to_owned(), "-l".to_owned(), "-c".to_owned(), text.to_owned()]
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
    fn a_script_is_launched_in_a_login_shell_told_about_the_worktree() {
        let remotes = vec!["me/app".to_owned(), "upstream/app".to_owned()];
        let params = BTreeMap::from([("TARGET".to_owned(), "staging".to_owned())]);
        let home = Path::new("/Users/me");
        let inline =
            launch("/ws/app", "fix-login", &remotes, Some("make deploy"), None, &params, home)
                .unwrap();
        assert_eq!(inline.command, ["/bin/zsh", "-l", "-c", "make deploy"]);
        assert_eq!(inline.cwd, "/ws/app");
        assert_eq!(inline.env["REMOTE_REPOS"], "me/app upstream/app");
        assert_eq!(inline.env["WORKTREE_NAME"], "fix-login");
        assert_eq!(inline.env["WORKSPACE_NAME"], "fix-login");
        assert_eq!(inline.env["TARGET"], "staging");
        // A script file wins over inline text.
        let none = BTreeMap::new();
        let file =
            launch("/ws/app", "x", &[], Some("ignored"), Some("/ws/app/run.sh"), &none, home)
                .unwrap();
        assert_eq!(file.command, ["/bin/zsh", "-l", "/ws/app/run.sh"]);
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
            assert_eq!(launched.command, ["/bin/zsh", "-l", file], "{kept}");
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
        assert_eq!(launched.unwrap().command, ["/bin/zsh", "-l", path.as_ref()]);
    }
}
