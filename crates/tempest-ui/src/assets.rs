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
        BookOpenText,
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
        // Change Reviews.
        FileSearch,
        // PR Triage.
        ListChecks,
        // Architecture's Gardener.
        Sprout,
        // Claude Cloud Sessions.
        Cloud,
        // Browser downloads.
        Download,
        // Port forwarding / server indicators.
        Server,
        // Sidebar worktree ordering.
        ArrowUpDown,
        // Title bar notification silence toggle.
        BellOff,
        // Sidebar repository Linear auto-pickup toggle.
        Zap,
        ZapOff,
        // Architecture's dependency graph zoom.
        ZoomIn,
        ZoomOut,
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

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource;
    use gpui_kit::assets::IconName;

    use super::{AppAssets, ExtraIcons};

    #[test]
    fn activity_bar_and_extra_icons_load_from_app_assets() {
        for icon in [
            // Activity bar icons (including Change Reviews and Claude Cloud Sessions).
            IconName::Layers,
            IconName::FolderTree,
            IconName::GitBranch,
            IconName::Bell,
            IconName::GitPullRequest,
            IconName::ListChecks,
            IconName::FileSearch,
            IconName::Network,
            IconName::HardDrive,
            IconName::Columns2,
            IconName::Cpu,
            IconName::Clock,
            IconName::Cloud,
            IconName::Terminal,
            IconName::Settings,
            // Other app icons bundled in ExtraIcons.
            IconName::BellOff,
            IconName::Zap,
            IconName::ZapOff,
            IconName::BookOpenText,
            IconName::Sprout,
            IconName::Download,
            IconName::Search,
            IconName::Server,
            IconName::ZoomIn,
            IconName::ZoomOut,
        ] {
            let path = icon.path();
            let loaded = AppAssets.load(path.as_ref()).ok().flatten();
            assert!(
                loaded.is_some_and(|bytes| !bytes.is_empty()),
                "icon `{path}` is not bundled in AppAssets"
            );
        }
    }

    #[test]
    fn app_assets_lists_and_loads_all_extra_icons() {
        let extra_paths = ExtraIcons.list("icons").expect("ExtraIcons::list should succeed");
        let all_paths = AppAssets.list("icons").expect("AppAssets::list should succeed");
        assert!(extra_paths.iter().any(|p| p.as_ref() == "icons/file-search.svg"));
        for path in extra_paths {
            assert!(
                all_paths.contains(&path),
                "AppAssets::list should include extra icon `{path}`"
            );
            let loaded = AppAssets.load(path.as_ref()).ok().flatten();
            assert!(
                loaded.is_some_and(|bytes| !bytes.is_empty()),
                "AppAssets::load should return non-empty bytes for `{path}`"
            );
        }
    }
}
