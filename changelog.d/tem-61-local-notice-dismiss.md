### Fixed

- Dismissing a window's own notice no longer also dismisses a shared notice such as a PR Auto-fix error in another window. Previously, clicking a window-local notice cleared both notices, hiding the Auto-fix controls from every window without reposting the error; now clicking it clears only that window's notice and reveals any active shared notice underneath.
