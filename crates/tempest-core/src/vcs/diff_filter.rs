//! Filtering generated, vendored, package, and build-output paths out of
//! worktree diff statistics, and parsing `git diff --numstat -z` records.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::{DiffStats, Tool};

/// Override from `.gitattributes` (`linguist-generated` / `linguist-vendored`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinguistAttrOverride {
    /// Explicitly marked generated or vendored (`set` or `true`).
    Exclude,
    /// Explicitly marked not generated/vendored (`unset` or `false`).
    Include,
    /// Neither attribute is set for this path.
    Unspecified,
}

/// Whether `lower_name` (an ASCII-lowercased basename) is a package-manager
/// lockfile.
pub fn is_lockfile_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "cargo.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "shrinkwrap.yaml"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "pipfile.lock"
            | "uv.lock"
            | "pdm.lock"
            | "gemfile.lock"
            | "go.sum"
            | "flake.lock"
            | "composer.lock"
            | "podfile.lock"
            | "package.resolved"
            | "gradle.lockfile"
            | "packages.lock.json"
            | "pubspec.lock"
            | "mix.lock"
    )
}

/// Whether a single directory component (matched case-insensitively) is a
/// package/dependency store, compilation output directory, or tool cache.
pub fn is_excluded_diff_dir(component: &str) -> bool {
    let lower = component.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        // Package & dependency directories
        "node_modules"
            | "bower_components"
            | "jspm_packages"
            | "vendor"
            | "pods"
            | "carthage"
            | ".yarn"
            | ".pnpm"
            | ".pnpm-store"
            | ".venv"
            | "venv"
            | "__pypackages__"
            // Compilation, bundle, and build output directories
            | "target"
            | "dist"
            | "build"
            | "out"
            | ".next"
            | ".nuxt"
            | ".output"
            | ".svelte-kit"
            | ".astro"
            | ".vite"
            | ".turbo"
            | ".parcel-cache"
            | ".cache"
            | ".angular"
            | ".expo"
            | ".vercel"
            | ".netlify"
            | ".serverless"
            | ".webpack"
            | "coverage"
            | ".nyc_output"
            | "__pycache__"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".tox"
            | ".nox"
            | ".gradle"
            | "deriveddata"
            | ".build"
            | "zig-cache"
            | ".zig-cache"
            | "zig-out"
            // VCS metadata
            | ".git"
            | ".jj"
    ) {
        return true;
    }
    lower.starts_with("cmake-build-") || lower.ends_with(".dsym") || lower.ends_with(".xcresult")
}

/// Whether `lower_name` (an ASCII-lowercased basename) is a compiled binary,
/// minified bundle, source map, or deterministic codegen artifact.
pub fn is_generated_or_compiled_file_name(lower_name: &str) -> bool {
    if matches!(lower_name, ".pnp.cjs" | ".pnp.js" | ".pnp.mjs" | ".pnp.loader.mjs") {
        return true;
    }

    if lower_name.ends_with(".min.js")
        || lower_name.ends_with(".min.mjs")
        || lower_name.ends_with(".min.cjs")
        || lower_name.ends_with(".min.css")
        || lower_name.ends_with(".bundle.js")
        || lower_name.ends_with(".bundle.mjs")
        || lower_name.ends_with(".bundle.cjs")
        || lower_name.ends_with(".bundle.css")
        || lower_name.ends_with(".js.map")
        || lower_name.ends_with(".mjs.map")
        || lower_name.ends_with(".cjs.map")
        || lower_name.ends_with(".css.map")
        || lower_name.ends_with(".ts.map")
        || lower_name.ends_with(".tsx.map")
        || lower_name.ends_with(".d.ts.map")
    {
        return true;
    }

    if lower_name.ends_with(".pb.go")
        || lower_name.ends_with(".pb.rs")
        || lower_name.ends_with("_pb2.py")
        || lower_name.ends_with("_pb2.pyi")
        || lower_name.ends_with("_pb2_grpc.py")
        || lower_name.ends_with(".pb.cc")
        || lower_name.ends_with(".pb.h")
        || lower_name.ends_with(".g.dart")
        || lower_name.ends_with(".freezed.dart")
        || lower_name.contains(".generated.")
        || lower_name.contains("_generated.")
    {
        return true;
    }

    let ext = lower_name.rsplit_once('.').map(|(_, ext)| ext);
    matches!(
        ext,
        Some(
            "pyc"
                | "pyo"
                | "pyd"
                | "class"
                | "jar"
                | "war"
                | "ear"
                | "o"
                | "a"
                | "lib"
                | "so"
                | "dylib"
                | "dll"
                | "exe"
                | "pdb"
                | "wasm"
                | "rlib"
                | "rmeta"
                | "tsbuildinfo"
        )
    )
}

/// Whether `path` (repository-relative, `/`-separated) belongs to a package
/// directory, compilation output directory, compiled/minified/sourcemap
/// artifact, or deterministic codegen output (excluding lockfiles, which are
/// classified separately by [`is_lockfile_name`]).
pub fn is_generated_or_build_path(path: &str) -> bool {
    let trimmed = path.strip_prefix("./").unwrap_or(path);
    if trimmed.is_empty() {
        return false;
    }
    let (dir_part, file_name) = match trimmed.rsplit_once('/') {
        Some((dirs, file)) => (Some(dirs), file),
        None => (None, trimmed),
    };
    if let Some(dirs) = dir_part
        && dirs.split('/').filter(|seg| !seg.is_empty() && *seg != ".").any(is_excluded_diff_dir)
    {
        return true;
    }
    let lower_path = trimmed.to_ascii_lowercase();
    if lower_path.contains(".generated.") || lower_path.contains("_generated.") {
        return true;
    }
    let lower_name = file_name.to_ascii_lowercase();
    is_generated_or_compiled_file_name(&lower_name)
}

/// Whether `path` (repository-relative, `/`-separated) should be excluded by
/// default from worktree [`DiffStats`] counts (packages, compilation outputs,
/// generated/minified/sourcemap files, and lockfiles).
pub fn is_excluded_from_diff_stats(path: &str) -> bool {
    let trimmed = path.strip_prefix("./").unwrap_or(path);
    if trimmed.is_empty() {
        return true;
    }
    let file_name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower_name = file_name.to_ascii_lowercase();
    is_lockfile_name(&lower_name) || is_generated_or_build_path(trimmed)
}

/// Combine `.gitattributes` (`linguist-generated` / `linguist-vendored`) with
/// the default path rules.
pub fn should_include_in_diff_stats(
    path: &str,
    overrides: Option<&HashMap<String, LinguistAttrOverride>>,
) -> bool {
    match overrides.and_then(|map| map.get(path)).copied() {
        Some(LinguistAttrOverride::Exclude) => false,
        Some(LinguistAttrOverride::Include) => true,
        None | Some(LinguistAttrOverride::Unspecified) => !is_excluded_from_diff_stats(path),
    }
}

/// Combine `.gitattributes` (`linguist-generated` / `linguist-vendored`) with
/// the default path rules on raw path bytes (supporting non-UTF-8 Unix filenames).
pub fn should_include_bytes_in_diff_stats(
    path: &[u8],
    overrides: Option<&HashMap<Vec<u8>, LinguistAttrOverride>>,
) -> bool {
    match overrides.and_then(|map| map.get(path)).copied() {
        Some(LinguistAttrOverride::Exclude) => false,
        Some(LinguistAttrOverride::Include) => true,
        None | Some(LinguistAttrOverride::Unspecified) => {
            let lossy = String::from_utf8_lossy(path);
            !is_excluded_from_diff_stats(&lossy)
        }
    }
}

/// Parse `git check-attr --stdin -z linguist-generated linguist-vendored` raw
/// stdout bytes (`<path>\0<attr>\0<value>\0` triples) keyed by raw path bytes.
pub fn parse_linguist_check_attr_z_bytes(raw: &[u8]) -> HashMap<Vec<u8>, LinguistAttrOverride> {
    let mut map = HashMap::new();
    if raw.is_empty() {
        return map;
    }
    let mut tokens = raw.split(|&b| b == 0);
    if raw.ends_with(&[0]) {
        let _ = tokens.next_back();
    }
    while let (Some(path_b), Some(attr_b), Some(val_b)) =
        (tokens.next(), tokens.next(), tokens.next())
    {
        let (Ok(attr), Ok(val)) = (std::str::from_utf8(attr_b), std::str::from_utf8(val_b)) else {
            continue;
        };
        if !matches!(attr, "linguist-generated" | "linguist-vendored") {
            continue;
        }
        let next = if val == "set" || val.eq_ignore_ascii_case("true") {
            LinguistAttrOverride::Exclude
        } else if val == "unset" || val.eq_ignore_ascii_case("false") {
            LinguistAttrOverride::Include
        } else {
            continue;
        };
        let entry = map.entry(path_b.to_vec()).or_insert(LinguistAttrOverride::Unspecified);
        match (*entry, next) {
            (LinguistAttrOverride::Exclude, _) | (_, LinguistAttrOverride::Exclude) => {
                *entry = LinguistAttrOverride::Exclude;
            }
            (_, LinguistAttrOverride::Include) => {
                *entry = LinguistAttrOverride::Include;
            }
            _ => {}
        }
    }
    map
}

/// Parse `git check-attr --stdin -z linguist-generated linguist-vendored` raw
/// stdout bytes (`<path>\0<attr>\0<value>\0` triples) for UTF-8 paths.
pub fn parse_linguist_check_attr_z(raw: &[u8]) -> HashMap<String, LinguistAttrOverride> {
    parse_linguist_check_attr_z_bytes(raw)
        .into_iter()
        .filter_map(|(k, v)| String::from_utf8(k).ok().map(|s| (s, v)))
        .collect()
}

/// What `git check-attr` prints for [`parse_linguist_check_attr_z_bytes`] when the
/// `.gitattributes` files are those of the commit `base`. `options` are git's
/// own, which go before the command, and `paths` is from [`encode_nul_byte_paths`].
pub(super) fn linguist_attrs_at(
    git: &Tool,
    options: &[&str],
    cwd: &Path,
    base: &str,
    paths: &[u8],
) -> Option<Vec<u8>> {
    let check = |from: &[&str], env: &[(&str, &OsStr)]| {
        let ask = ["--stdin", "-z", "linguist-generated", "linguist-vendored"];
        let args = [options, &["check-attr"], from, &ask].concat();
        git.run_with_env_raw(&args, cwd, env, Some(paths)).ok()
    };
    let (mut code, mut stdout, _) = check(&["--source", base], &[])?;
    // An option it does not know: a git before 2.40 has no `--source`. It can read
    // them from an index, so it is given one of that commit, in a folder that no
    // other account can read.
    if code == 129 {
        let private = Permissions::from_mode(0o700);
        let scratch = tempfile::Builder::new().permissions(private).tempdir().ok()?;
        let index = scratch.path().join("index");
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        let read_tree = [options, &["read-tree", base]].concat();
        if git.run_with_env_raw(&read_tree, cwd, &env, None).ok()?.0 != 0 {
            return None;
        }
        (code, stdout, _) = check(&["--cached"], &env)?;
    }
    (code == 0).then_some(stdout)
}

/// Build NUL-delimited stdin payload for `git check-attr --stdin -z` from `&str` paths.
pub fn encode_nul_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    encode_nul_byte_paths(paths.into_iter().map(str::as_bytes))
}

/// Build NUL-delimited stdin payload for `git check-attr --stdin -z` from raw byte paths.
pub fn encode_nul_byte_paths<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut buf = Vec::new();
    for path in paths {
        if !path.is_empty() {
            buf.extend_from_slice(path);
            buf.push(0);
        }
    }
    buf
}

/// Parse `git diff --numstat -z` raw stdout bytes, passing raw target path
/// bytes (including non-UTF-8 Unix filenames) to `keep`.
pub fn parse_numstat_z_bytes(raw: &[u8], mut keep: impl FnMut(&[u8]) -> bool) -> DiffStats {
    let mut stats = DiffStats::default();
    if raw.is_empty() {
        return stats;
    }
    let mut records = raw.split(|&b| b == 0);
    if raw.ends_with(&[0]) {
        let _ = records.next_back();
    }
    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        let mut fields = rec.splitn(3, |&b| b == b'\t');
        let (Some(added_b), Some(removed_b), Some(path_part)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let target_b = if path_part.is_empty() {
            let _old = records.next();
            let Some(new_path) = records.next() else {
                break;
            };
            new_path
        } else {
            path_part
        };
        if !keep(target_b) {
            continue;
        }
        stats.files_changed = stats.files_changed.saturating_add(1);
        if added_b != b"-"
            && removed_b != b"-"
            && let (Ok(added_s), Ok(removed_s)) =
                (std::str::from_utf8(added_b), std::str::from_utf8(removed_b))
            && let (Ok(added), Ok(removed)) = (added_s.parse::<u32>(), removed_s.parse::<u32>())
        {
            stats.additions = stats.additions.saturating_add(added);
            stats.deletions = stats.deletions.saturating_add(removed);
        }
    }
    stats
}

/// Parse `git diff --numstat -z` raw stdout bytes, counting only entries whose
/// target path satisfies `keep`. Non-UTF-8 paths fall back to default path rules.
pub fn parse_numstat_z(raw: &[u8], mut keep: impl FnMut(&str) -> bool) -> DiffStats {
    parse_numstat_z_bytes(raw, |target_b| match std::str::from_utf8(target_b) {
        Ok(target_path) => keep(target_path),
        Err(_) => {
            let lossy = String::from_utf8_lossy(target_b);
            !is_excluded_from_diff_stats(&lossy)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_packages_build_outputs_lockfiles_and_compiled_artifacts_without_false_positives() {
        // Excluded package & compilation directories (anywhere in path, case-insensitive).
        for excluded in [
            "node_modules/react/index.js",
            "packages/web/node_modules/lodash/fp.js",
            "vendor/github.com/pkg/errors/errors.go",
            "ios/Pods/AFNetworking/AFNetworking.h",
            ".yarn/cache/typescript-npm-5.0.zip",
            ".venv/lib/python3.12/site-packages/pip/__init__.py",
            "target/debug/deps/app.rs",
            "crates/foo/target/release/build/out.rs",
            "dist/index.js",
            "packages/ui/dist/styles.css",
            "build/output.js",
            "out/main.js",
            "apps/site/.next/server/chunks/123.js",
            ".turbo/cache/meta.json",
            "coverage/lcov.info",
            "src/__pycache__/util.cpython-312.pyc",
            "DerivedData/App/Build/Products/Debug/App",
            "cmake-build-debug/CMakeCache.txt",
            "App.app.dSYM/Contents/Info.plist",
            // Lockfiles
            "Cargo.lock",
            "package-lock.json",
            "packages/app/pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "go.sum",
            "uv.lock",
            "Podfile.lock",
            "Package.resolved",
            // Minified bundles, source maps, codegen, Yarn PnP, compiled binaries
            ".pnp.cjs",
            "static/vendor.min.js",
            "static/site.min.css",
            "static/app.bundle.js",
            "static/app.js.map",
            "static/types.d.ts.map",
            "api/v1/service.pb.go",
            "src/proto/msg.pb.rs",
            "src/schema.generated.ts",
            "src/models_generated.go",
            "lib/model.g.dart",
            "pkg/native.wasm",
            "lib/libfoo.dylib",
        ] {
            assert!(
                is_excluded_from_diff_stats(excluded),
                "expected `{excluded}` to be excluded from diff stats"
            );
        }

        // Real hand-written files whose basenames resemble build/target words must be kept.
        for kept in [
            "build.rs",
            "crates/tempest-app/build.rs",
            "scripts/build.sh",
            "pkg/service/BUILD",
            "pkg/service/BUILD.bazel",
            "src/target.rs",
            "src/vendor_client.rs",
            "src/fan_out.rs",
            "src/out.rs",
            "src/dist_metrics.rs",
            "src/lock.rs",
            "crates/tempest-core/Cargo.toml",
            "package.json",
            "README.md",
            "tests/snapshots/view.snap",
        ] {
            assert!(
                !is_excluded_from_diff_stats(kept),
                "expected `{kept}` to be counted in diff stats"
            );
        }
    }

    #[test]
    fn linguist_gitattributes_override_both_ways() {
        let raw = b"src/graphql/types.ts\0linguist-generated\0set\0\
                    src/graphql/types.ts\0linguist-vendored\0unspecified\0\
                    third_party/lib.c\0linguist-generated\0unspecified\0\
                    third_party/lib.c\0linguist-vendored\0true\0\
                    static/handwritten.min.js\0linguist-generated\0false\0\
                    static/handwritten.min.js\0linguist-vendored\0unspecified\0\
                    vendor/our_adapter.go\0linguist-generated\0unspecified\0\
                    vendor/our_adapter.go\0linguist-vendored\0unset\0\
                    both/conflict.js\0linguist-generated\0false\0\
                    both/conflict.js\0linguist-vendored\0true\0";
        let overrides = parse_linguist_check_attr_z(raw);
        assert!(!should_include_in_diff_stats("src/graphql/types.ts", Some(&overrides)));
        assert!(!should_include_in_diff_stats("third_party/lib.c", Some(&overrides)));
        assert!(should_include_in_diff_stats("static/handwritten.min.js", Some(&overrides)));
        assert!(should_include_in_diff_stats("vendor/our_adapter.go", Some(&overrides)));
        assert!(!should_include_in_diff_stats("both/conflict.js", Some(&overrides)));
        assert!(should_include_in_diff_stats("src/main.rs", Some(&overrides)));
    }

    #[test]
    fn parses_numstat_z_with_renames_tabs_binaries_and_filtering() {
        let raw = b"2\t0\tsrc/added.rs\0\
                    -\t-\tassets/icon.png\0\
                    -\t-\tdist/icon.png\0\
                    5000\t4000\tpackage-lock.json\0\
                    3\t1\tsrc/with\ttab.rs\0\
                    4\t2\t\0src/old name.rs\0src/new\tname.rs\0\
                    100\t0\t\0src/moved_to_dist.js\0dist/moved_to_dist.js\0\
                    5\t1\ta\xff.c\0\
                    900\t0\tdist/a\xff.js\0";
        let stats = parse_numstat_z(raw, |path| !is_excluded_from_diff_stats(path));
        assert_eq!(
            stats,
            DiffStats {
                // src/added.rs (2,0) + assets/icon.png (0,0) + src/with\ttab.rs (3,1)
                // + src/new\tname.rs (4,2) + non-UTF-8 a\xff.c (5,1)
                additions: 14,
                deletions: 4,
                files_changed: 5,
            }
        );
        assert!(is_excluded_from_diff_stats("tsconfig.tsbuildinfo"));
        assert!(is_excluded_from_diff_stats("api.generated.v2/client.ts"));
        assert!(!is_excluded_from_diff_stats("assets/triangle.obj"));
    }
}
