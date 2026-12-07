//! Which language server serves which language, how to get it, and how to
//! start it.
//!
//! Versions are pinned on purpose: moving one is a code change. The
//! language ids are Tempest 2's (Monaco's), as `tempest-core::files` infers them.

/// A release asset's file name on each platform Tempest runs on; empty
/// where the project publishes none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Assets {
    pub macos_arm64: &'static str,
    pub macos_x64: &'static str,
    pub linux_arm64: &'static str,
    pub linux_x64: &'static str,
}

impl Assets {
    /// The same file everywhere.
    pub const fn everywhere(name: &'static str) -> Assets {
        Assets { macos_arm64: name, macos_x64: name, linux_arm64: name, linux_x64: name }
    }

    /// The one for this machine, if there is one.
    pub fn here(&self) -> Option<&'static str> {
        let arm = cfg!(target_arch = "aarch64");
        let name = match (cfg!(target_os = "macos"), arm) {
            (true, true) => self.macos_arm64,
            (true, false) => self.macos_x64,
            (false, true) => self.linux_arm64,
            (false, false) => self.linux_x64,
        };
        (!name.is_empty()).then_some(name)
    }
}

/// How a server's binary is obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installer {
    /// An npm package, installed into Tempest's own directory and run
    /// from its `node_modules/.bin/`.
    Npm {
        package: &'static str,
        version: &'static str,
        /// The bin name, which is not always the package's.
        binary: &'static str,
        /// Other packages needed at run time, installed with it.
        peers: &'static [(&'static str, &'static str)],
    },
    /// An asset of a GitHub release, downloaded and unpacked into the
    /// recipe's own directory.
    Github {
        /// `owner/name`.
        repo: &'static str,
        tag: &'static str,
        /// The asset's file name on each platform.
        assets: Assets,
        extract: Extract,
        /// Where the binary is, relative to the recipe's directory, once
        /// unpacked.
        binary: &'static str,
    },
    /// Built by a toolchain the user has (`go install`), into Tempest's
    /// directory.
    Toolchain {
        version: &'static str,
        /// The program that must be on `PATH`.
        toolchain: &'static str,
        /// What to tell the user when it is not.
        hint: &'static str,
        args: &'static [&'static str],
        /// Environment for the install. `$LSP_INSTALL_DIR` stands for
        /// Tempest's install directory.
        env: &'static [(&'static str, &'static str)],
        /// The binary, relative to the install directory.
        binary: &'static str,
    },
    /// Something the user installs themselves; found on `PATH`.
    System { binary: &'static str },
}

/// What to do with a downloaded release asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extract {
    /// It is the binary.
    None,
    /// A gzipped binary.
    Gunzip,
    /// A `.tar.gz` archive.
    Untar,
    /// A `.zip` archive.
    Unzip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recipe {
    /// The name shown in the status popover and kept in the manifest.
    pub name: &'static str,
    pub language_ids: &'static [&'static str],
    pub installer: Installer,
    /// Arguments after the binary, usually the flag that selects stdio.
    pub args: &'static [&'static str],
}

impl Recipe {
    /// The version the manifest records for this recipe, if it has one.
    pub fn version(&self) -> Option<&'static str> {
        match self.installer {
            Installer::Npm { version, .. } | Installer::Toolchain { version, .. } => Some(version),
            Installer::Github { tag, .. } => Some(tag),
            Installer::System { .. } => None,
        }
    }

    /// The executable name to look for on an SSH host's `PATH` (or in the
    /// project's `node_modules/.bin` for npm-based servers).
    /// Managed installers do not run on SSH hosts, so servers must be
    /// installed on the host itself.
    pub fn host_binary(&self) -> &'static str {
        match self.installer {
            Installer::System { binary } | Installer::Npm { binary, .. } => binary,
            Installer::Toolchain { binary, .. } => binary.rsplit('/').next().unwrap_or(binary),
            Installer::Github { binary, .. } => {
                let base = binary.rsplit('/').next().unwrap_or(binary);
                // GitHub release assets on macOS may carry an OS suffix
                // (`marksman-macos`), while on PATH the binary is `marksman`.
                base.strip_suffix("-macos").unwrap_or(base)
            }
        }
    }

    /// Whether to check `<workspace>/node_modules/.bin/<binary>` before `PATH`
    /// when resolving this server on an SSH host.
    pub fn prefer_project_node_modules(&self) -> bool {
        matches!(self.installer, Installer::Npm { .. })
    }
}

const fn npm(
    name: &'static str,
    language_ids: &'static [&'static str],
    package: &'static str,
    version: &'static str,
    binary: &'static str,
    args: &'static [&'static str],
) -> Recipe {
    Recipe {
        name,
        language_ids,
        installer: Installer::Npm { package, version, binary, peers: &[] },
        args,
    }
}

/// One package, three servers: opening HTML, CSS and JSON installs it once.
const VSCODE_SERVERS: (&str, &str) = ("vscode-langservers-extracted", "4.10.0");

pub const RECIPES: &[Recipe] = &[
    // typescript-language-server wraps tsserver, so TypeScript comes with it.
    Recipe {
        name: "typescript-language-server",
        language_ids: &["typescript", "javascript", "typescriptreact", "javascriptreact"],
        installer: Installer::Npm {
            package: "typescript-language-server",
            version: "6.1.0",
            binary: "typescript-language-server",
            peers: &[("typescript", "6.0.3")],
        },
        args: &["--stdio"],
    },
    // The package ships a checker and a language server; this is the server.
    npm("pyright", &["python"], "pyright", "1.1.414", "pyright-langserver", &["--stdio"]),
    npm(
        "vscode-html-language-server",
        &["html"],
        VSCODE_SERVERS.0,
        VSCODE_SERVERS.1,
        "vscode-html-language-server",
        &["--stdio"],
    ),
    npm(
        "vscode-css-language-server",
        &["css", "scss", "less"],
        VSCODE_SERVERS.0,
        VSCODE_SERVERS.1,
        "vscode-css-language-server",
        &["--stdio"],
    ),
    npm(
        "vscode-json-language-server",
        &["json", "jsonc"],
        VSCODE_SERVERS.0,
        VSCODE_SERVERS.1,
        "vscode-json-language-server",
        &["--stdio"],
    ),
    npm(
        "bash-language-server",
        &["shell"],
        "bash-language-server",
        "5.8.1",
        "bash-language-server",
        &["start"],
    ),
    npm(
        "yaml-language-server",
        &["yaml"],
        "yaml-language-server",
        "2.0.0",
        "yaml-language-server",
        &["--stdio"],
    ),
    // The package's bin is `docker-langserver`, not its own name.
    npm(
        "dockerfile-language-server",
        &["dockerfile"],
        "dockerfile-language-server-nodejs",
        "0.15.0",
        "docker-langserver",
        &["--stdio"],
    ),
    Recipe {
        name: "rust-analyzer",
        language_ids: &["rust"],
        installer: Installer::Github {
            repo: "rust-lang/rust-analyzer",
            tag: "2026-11-23",
            assets: Assets {
                macos_arm64: "rust-analyzer-aarch64-apple-darwin.gz",
                macos_x64: "rust-analyzer-x86_64-apple-darwin.gz",
                linux_arm64: "rust-analyzer-aarch64-unknown-linux-gnu.gz",
                linux_x64: "rust-analyzer-x86_64-unknown-linux-gnu.gz",
            },
            extract: Extract::Gunzip,
            binary: "rust-analyzer",
        },
        args: &[],
    },
    // The launcher finds `main.lua` beside itself, so the tree stays whole.
    Recipe {
        name: "lua-language-server",
        language_ids: &["lua"],
        installer: Installer::Github {
            repo: "LuaLS/lua-language-server",
            tag: "3.19.2",
            assets: Assets {
                macos_arm64: "lua-language-server-3.19.2-darwin-arm64.tar.gz",
                macos_x64: "lua-language-server-3.19.2-darwin-x64.tar.gz",
                linux_arm64: "lua-language-server-3.19.2-linux-arm64.tar.gz",
                linux_x64: "lua-language-server-3.19.2-linux-x64.tar.gz",
            },
            extract: Extract::Untar,
            binary: "bin/lua-language-server",
        },
        args: &[],
    },
    // On a Mac one fat binary for both architectures; on Linux, Intel only.
    // In a version-named directory.
    Recipe {
        name: "clangd",
        language_ids: &["c", "cpp"],
        installer: Installer::Github {
            repo: "clangd/clangd",
            tag: "23.1.0",
            assets: Assets {
                macos_arm64: "clangd-mac-23.1.0.zip",
                macos_x64: "clangd-mac-23.1.0.zip",
                linux_arm64: "",
                linux_x64: "clangd-linux-23.1.0.zip",
            },
            extract: Extract::Unzip,
            binary: "clangd_23.1.0/bin/clangd",
        },
        args: &[],
    },
    Recipe {
        name: "marksman",
        language_ids: &["markdown"],
        installer: Installer::Github {
            repo: "artempyanykh/marksman",
            tag: "2026-02-08",
            assets: Assets {
                macos_arm64: "marksman-macos",
                macos_x64: "marksman-macos",
                linux_arm64: "marksman-linux-arm64",
                linux_x64: "marksman-linux-x64",
            },
            extract: Extract::None,
            // Kept under the Mac's name, which earlier versions installed it as.
            binary: "marksman-macos",
        },
        args: &["server"],
    },
    // GOBIN keeps the result out of the user's own Go bin directory.
    Recipe {
        name: "gopls",
        language_ids: &["go"],
        installer: Installer::Toolchain {
            version: "v0.24.0",
            toolchain: "go",
            hint: "Install Go 1.27 or newer from https://go.dev/dl/",
            args: &["install", "golang.org/x/tools/gopls@v0.24.0"],
            env: &[("GOBIN", "$LSP_INSTALL_DIR/bin")],
            binary: "bin/gopls",
        },
        args: &[],
    },
    // jdtls is large, not on GitHub releases and needs a JDK: the user
    // installs it (`brew install jdtls`).
    Recipe {
        name: "jdtls",
        language_ids: &["java"],
        installer: Installer::System { binary: "jdtls" },
        args: &[],
    },
];

/// The recipe for a language, if any server is known for it.
pub fn recipe_for_language(language_id: &str) -> Option<&'static Recipe> {
    RECIPES.iter().find(|recipe| recipe.language_ids.contains(&language_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_find_their_servers() {
        let name = |language: &str| recipe_for_language(language).map(|recipe| recipe.name);
        assert_eq!(name("rust"), Some("rust-analyzer"));
        assert_eq!(name("typescript"), Some("typescript-language-server"));
        assert_eq!(name("javascript"), Some("typescript-language-server"));
        assert_eq!(name("scss"), Some("vscode-css-language-server"));
        assert_eq!(name("shell"), Some("bash-language-server"));
        assert_eq!(name("cpp"), Some("clangd"));
        assert_eq!(name("java"), Some("jdtls"));
        assert_eq!(name("plaintext"), None);
        assert_eq!(name("ini"), None);
    }

    #[test]
    fn every_recipe_is_named_once_and_no_language_is_claimed_twice() {
        let mut names = std::collections::HashSet::new();
        let mut languages = std::collections::HashSet::new();
        for recipe in RECIPES {
            assert!(names.insert(recipe.name), "{} appears twice", recipe.name);
            assert!(!recipe.language_ids.is_empty());
            for language in recipe.language_ids {
                assert!(languages.insert(*language), "{language} is claimed twice");
            }
        }
        assert_eq!(recipe_for_language("rust").unwrap().version(), Some("2026-11-23"));
        assert_eq!(recipe_for_language("java").unwrap().version(), None);
    }

    #[test]
    fn every_release_has_a_build_for_both_macs_and_intel_linux() {
        for recipe in RECIPES {
            if let Installer::Github { assets, .. } = recipe.installer {
                for name in [assets.macos_arm64, assets.macos_x64, assets.linux_x64] {
                    assert!(!name.is_empty(), "{}: {assets:?}", recipe.name);
                }
                assert!(!assets.linux_x64.contains("darwin") && !assets.linux_x64.contains("mac"));
            }
        }
    }
}
