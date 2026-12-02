//! Icons. The component library brings its own; these are the others the
//! app draws, taken from the same Lucide set.

use gpui_kit::assets::Assets;
use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Layers,
        FolderTree,
        GitBranch,
        GitPullRequest,
        Columns2,
        Terminal,
        MessagesSquare,
        X,
        FileDiff,
        Keyboard,
        Image,
        FileCode,
        FolderGit2,
        LocateFixed,
        // The browser pane's Pick button and its Send bar.
        Crosshair,
        Send,
    ]
);

/// The component library's icons and the app's own.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
