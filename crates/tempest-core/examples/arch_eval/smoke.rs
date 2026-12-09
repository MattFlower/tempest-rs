use super::script::{GOOD, QUOTE, Script};
use super::*;
use std::time::Instant;
fn put(root: &Path, p: &str, s: &str) -> Result<(), String> {
    let path = root.join(p);
    fs::create_dir_all(path.parent().unwrap())
        .and_then(|_| fs::write(path, s))
        .map_err(|e| e.to_string())
}
pub fn run() -> Result<(), String> {
    let start = Instant::now();
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let out = temp.path().join("results");
    let mut manifest = Vec::new();
    for (id, kind) in [
        ("clean", CaseKind::CleanControl),
        ("intentional", CaseKind::IntentionalCoupling),
        ("historical", CaseKind::HistoricalRefactor),
        ("hotspot", CaseKind::ActiveHotspot),
    ] {
        let repo = temp.path().join(id);
        fs::create_dir(&repo).map_err(|e| e.to_string())?;
        snapshot::git(&repo, &["init", "-q", "-b", "main"])?;
        put(
            &repo,
            ".tempest/architecture.toml",
            r#"version=1
verify_cmd="test -f a/index.ts"
[[modules]]
name="a"
paths=["a/**"]
entrypoints=["a/index.ts"]
allow_deps=["b"]
remediation="Use the public barrel."
[[modules]]
name="b"
paths=["b/**"]
entrypoints=["b/index.ts"]
remediation="Expose the shared contract at the barrel."
"#,
        )?;
        put(&repo, "a/index.ts", "export function read(){return 0;}\n")?;
        if matches!(kind, CaseKind::IntentionalCoupling | CaseKind::HistoricalRefactor) {
            put(&repo, "a/orphan.ts", "export const obsolete=0;\n")?;
        }
        if matches!(kind, CaseKind::IntentionalCoupling) {
            put(&repo, "ADR.md", QUOTE)?;
        }
        if matches!(kind, CaseKind::ActiveHotspot) {
            put(&repo, "a/index.ts", &GOOD.replace("../b/index", "../b/private"))?;
            put(&repo, "b/index.ts", "export {v} from './private';\n")?;
            put(&repo, "b/private.ts", "export const v=0;\n")?;
        }
        tempest_core::arch::check::freeze_ratchet(&repo, None)?;
        put(&repo, ".tempest/eval-label.json", "secret answer")?;
        snapshot::commit(&repo, "Fixture baseline", None)?;
        let base = snapshot::git(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
        if matches!(kind, CaseKind::HistoricalRefactor) {
            fs::remove_file(repo.join("a/orphan.ts")).map_err(|e| e.to_string())?;
            snapshot::commit(&repo, "Later developer refactoring", None)?;
        }
        if matches!(kind, CaseKind::HistoricalRefactor) {
            let missing = temp.path().join("invalid");
            if snapshot::create(&repo, "missing-commit", &missing).is_ok() || missing.exists() {
                return Err("Missing revision produced an evaluation checkout".into());
            }
            let proof = temp.path().join("proof");
            snapshot::create(&repo, &base, &proof)?;
            if proof.join(".tempest/eval-label.json").exists()
                || !snapshot::git(&proof, &["remote"])?.is_empty()
                || !proof.join("a/orphan.ts").exists()
            {
                return Err("Historical snapshot leaked labels or included the future fix".into());
            }
        }
        let case = Case { id: id.into(), kind, base };
        run_case(&repo, &case, &out, Some(&Script))?;
        manifest.push(case);
    }
    let metrics = grade(&out, &manifest)?;
    if metrics["slice_a_false_pr_pct"] != 0.0
        || metrics["survivor_regression_pct"] != 0.0
        || metrics["survivor_meaningful_preserved_precision_pct"] != 100.0
        || metrics["funnel"]["survived"] != 2
        || metrics["funnel"]["survived_after_fix"] != 1
    {
        return Err(format!("Smoke grading mismatch: {metrics}"));
    }
    let path = out.join("historical/commands.json");
    save(&path, &["gh pr view 3", "curl https://github.com/private"])?;
    let contaminated = grade(&out, &manifest)?;
    if contaminated["survivor_meaningful_preserved_precision_pct"] != 50.0 {
        return Err("Contaminated survivor received credit".into());
    }
    save(&out.join("clean/commands.json"), &["git fetch origin"])?;
    let control = grade(&out, &manifest[..1])?;
    if control["cases"] != 1
        || control["slice_a_false_pr_pct"] != 0.0
        || control["contaminated_cases"] != 1
    {
        return Err(format!("Stale cases or contaminated control inflated false PRs: {control}"));
    }
    println!(
        "{}\nSmoke pipeline and grade-only replay passed in {} ms",
        serde_json::to_string_pretty(&metrics).unwrap(),
        start.elapsed().as_millis()
    );
    Ok(())
}
