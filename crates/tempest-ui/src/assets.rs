//! Icons. The component library brings its own; these are the others the
//! app draws, taken from the same Lucide set.

use std::sync::{Arc, OnceLock};

use gpui_kit::assets::Assets;
use gpui_kit::{AssetSource, Image, ImageFormat, Result, SharedString};

/// Tempest's application icon, embedded for the About dialog.
pub fn app_icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    Arc::clone(ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../../assets/icon.iconset/icon_128x128@2x.png").to_vec(),
        ))
    }))
}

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
        // The Worktree Manager.
        HardDrive,
        Trash,
        // Scheduled Work.
        Clock,
        Pencil,
        // PR Review's toolbars.
        GitMerge,
        Users,
        Rows2,
        StickyNote,
        FoldVertical,
        UnfoldVertical,
        Sparkles,
        CircleDot,
        Timer,
        MessageSquare,
        // Sidebar worktree ordering.
        ArrowUpDown,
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
