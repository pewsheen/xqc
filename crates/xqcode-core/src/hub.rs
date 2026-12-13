use crate::error::CoreResult;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PROVIDER_DIRS: &[&str] = &[".agents", ".claude", ".codex", ".opencode", ".pi"];
pub const TARGET_SYNC_PROVIDERS: &[&str] = &[".claude", ".codex", ".opencode", ".pi"];
const MAX_SYNC_DEPTH: usize = 16;
const MAX_SYNC_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubSyncReport {
    pub skills_discovered: usize,
    pub files_copied: usize,
    pub files_skipped: usize,
    pub synced_providers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAssets {
    pub provider: String,
    pub skills: Vec<SkillEntry>,
    pub rules_files: Vec<PathBuf>,
    pub hooks_files: Vec<PathBuf>,
    pub mcp_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CustomizationHub;

impl CustomizationHub {
    pub fn new() -> Self {
        Self
    }

    pub fn global_registry_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".xqcode")
            .join("registry")
    }

    pub fn discover_skills(&self, workspace_root: impl AsRef<Path>) -> Vec<SkillEntry> {
        discover_skills(workspace_root)
    }

    pub fn sync_workspace_hub(
        &self,
        workspace_root: impl AsRef<Path>,
    ) -> CoreResult<HubSyncReport> {
        sync_workspace_hub(workspace_root)
    }

    pub fn discover_all_providers(&self, workspace_root: impl AsRef<Path>) -> Vec<ProviderAssets> {
        let root = workspace_root.as_ref();
        PROVIDER_DIRS
            .iter()
            .map(|&provider| {
                let skills_dir = root.join(provider).join("skills");
                let skills = discover_skills_in_dir(&skills_dir, provider);

                let mut rules_files = Vec::new();
                let mut hooks_files = Vec::new();
                let mut mcp_files = Vec::new();

                match provider {
                    ".agents" => {
                        push_if_exists(&mut rules_files, root.join("AGENTS.md"));
                        push_if_exists(&mut rules_files, root.join("GEMINI.md"));
                        collect_dir_files(&root.join(".agents/rules"), &mut rules_files);
                        push_if_exists(&mut hooks_files, root.join(".agents/hooks.json"));
                        push_if_exists(&mut mcp_files, root.join(".agents/mcp_config.json"));
                    }
                    ".claude" => {
                        push_if_exists(&mut rules_files, root.join("CLAUDE.md"));
                        push_if_exists(&mut rules_files, root.join(".claude/CLAUDE.md"));
                        push_if_exists(&mut hooks_files, root.join(".claude/settings.json"));
                        push_if_exists(&mut mcp_files, root.join(".mcp.json"));
                    }
                    ".codex" => {
                        push_if_exists(&mut rules_files, root.join("AGENTS.md"));
                        push_if_exists(&mut rules_files, root.join(".codex/AGENTS.md"));
                        push_if_exists(&mut hooks_files, root.join(".codex/hooks.json"));
                        push_if_exists(&mut mcp_files, root.join(".codex/config.toml"));
                    }
                    ".opencode" => {
                        push_if_exists(&mut rules_files, root.join("AGENTS.md"));
                        push_if_exists(&mut mcp_files, root.join("opencode.json"));
                        push_if_exists(&mut mcp_files, root.join(".opencode/opencode.json"));
                    }
                    ".pi" => {
                        push_if_exists(&mut rules_files, root.join("AGENTS.md"));
                        push_if_exists(&mut hooks_files, root.join(".pi/settings.json"));
                        push_if_exists(&mut mcp_files, root.join(".pi/mcp.json"));
                    }
                    _ => {}
                }

                ProviderAssets {
                    provider: provider.to_string(),
                    skills,
                    rules_files,
                    hooks_files,
                    mcp_files,
                }
            })
            .collect()
    }
}

pub fn discover_skills(workspace_root: impl AsRef<Path>) -> Vec<SkillEntry> {
    let skills_dir = workspace_root.as_ref().join(".agents").join("skills");
    discover_skills_in_dir(&skills_dir, ".agents")
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        .unwrap_or(false)
}

fn is_real_file_within_limit(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| {
            !m.file_type().is_symlink()
                && m.file_type().is_file()
                && m.len() <= MAX_SYNC_FILE_BYTES
        })
        .unwrap_or(false)
}

fn ensure_real_dir(path: &Path) -> CoreResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                Ok(false)
            } else {
                Ok(true)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path)?;
            Ok(true)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn sync_workspace_hub(workspace_root: impl AsRef<Path>) -> CoreResult<HubSyncReport> {
    let root = workspace_root.as_ref();
    let agents_dir = root.join(".agents");
    let source_skills_dir = agents_dir.join("skills");
    if !is_real_dir(&agents_dir) || !is_real_dir(&source_skills_dir) {
        return Ok(HubSyncReport::default());
    }

    let mut skill_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&source_skills_dir)? {
        let entry = entry?;
        let path = entry.path();
        if is_real_dir(&path) && is_real_file_within_limit(&path.join("SKILL.md")) {
            let name = entry.file_name().to_string_lossy().into_owned();
            skill_dirs.push((name, path));
        }
    }
    skill_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut report = HubSyncReport {
        skills_discovered: skill_dirs.len(),
        files_copied: 0,
        files_skipped: 0,
        synced_providers: Vec::new(),
    };

    if skill_dirs.is_empty() {
        return Ok(report);
    }

    for &provider in TARGET_SYNC_PROVIDERS {
        let provider_root = root.join(provider);
        if !ensure_real_dir(&provider_root)? {
            report.files_skipped += 1;
            continue;
        }
        let target_skills_root = provider_root.join("skills");
        if !ensure_real_dir(&target_skills_root)? {
            report.files_skipped += 1;
            continue;
        }
        for (dir_name, src_skill_dir) in &skill_dirs {
            let dst_skill_dir = target_skills_root.join(dir_name);
            sync_dir_recursive(
                src_skill_dir,
                &dst_skill_dir,
                &mut report.files_copied,
                &mut report.files_skipped,
                0,
            )?;
        }
        report.synced_providers.push(provider.to_string());
    }

    Ok(report)
}

fn discover_skills_in_dir(skills_dir: &Path, source: &str) -> Vec<SkillEntry> {
    if let Some(provider_dir) = skills_dir.parent()
        && !is_real_dir(provider_dir)
    {
        return Vec::new();
    }
    if !is_real_dir(skills_dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(skills_dir) else {
        return Vec::new();
    };
    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let dir_path = entry.path();
        if !is_real_dir(&dir_path) {
            continue;
        }
        let skill_md = dir_path.join("SKILL.md");
        if !is_real_file_within_limit(&skill_md) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        let fallback_name = entry.file_name().to_string_lossy().into_owned();
        let (name, description) = parse_skill_frontmatter(&content, &fallback_name);
        skills.push(SkillEntry {
            name,
            description,
            path: skill_md,
            source: source.to_string(),
        });
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn parse_skill_frontmatter(content: &str, fallback_name: &str) -> (String, String) {
    let trimmed = content.trim_start_matches('\u{feff}');
    let mut lines = trimmed.lines();
    let Some(first) = lines.next() else {
        return (fallback_name.to_string(), String::new());
    };
    if first.trim() != "---" {
        return (fallback_name.to_string(), String::new());
    }

    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        let t = line.trim();
        if t == "---" || t == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return (fallback_name.to_string(), String::new());
    }

    let map = parse_simple_yaml_map(&fm_lines);
    let name = map
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let description = map
        .get("description")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    (name, description)
}

fn parse_simple_yaml_map(lines: &[&str]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let leading_ws = line.len() - line.trim_start().len();
        if leading_ws == 0
            && let Some((key, rest)) = line.split_once(':')
        {
            let key = key.trim().to_ascii_lowercase();
            let val_raw = rest.trim();
            if matches!(val_raw, ">" | ">-" | "|" | "|-") {
                let literal = val_raw.starts_with('|');
                i += 1;
                let mut block = Vec::new();
                while i < lines.len() {
                    let next = lines[i];
                    let indent = next.len() - next.trim_start().len();
                    if !next.trim().is_empty() && indent == 0 {
                        break;
                    }
                    block.push(next.trim());
                    i += 1;
                }
                let joined = if literal {
                    block.join("\n").trim().to_string()
                } else {
                    block
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                map.insert(key, joined);
                continue;
            }
            map.insert(key, unquote_yaml(val_raw));
        }
        i += 1;
    }
    map
}

fn unquote_yaml(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn sync_dir_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    copied: &mut usize,
    skipped: &mut usize,
    depth: usize,
) -> CoreResult<()> {
    if depth > MAX_SYNC_DEPTH {
        *skipped += 1;
        return Ok(());
    }
    if !is_real_dir(src_dir) {
        *skipped += 1;
        return Ok(());
    }
    if !ensure_real_dir(dst_dir)? {
        *skipped += 1;
        return Ok(());
    }

    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        let Ok(src_meta) = std::fs::symlink_metadata(&src_path) else {
            *skipped += 1;
            continue;
        };
        let src_ft = src_meta.file_type();
        if src_ft.is_symlink() {
            *skipped += 1;
            continue;
        }

        let dst_path = dst_dir.join(&name);
        if src_ft.is_dir() {
            if depth >= MAX_SYNC_DEPTH {
                *skipped += 1;
                continue;
            }
            sync_dir_recursive(&src_path, &dst_path, copied, skipped, depth + 1)?;
        } else if src_ft.is_file() {
            if src_meta.len() > MAX_SYNC_FILE_BYTES {
                *skipped += 1;
                continue;
            }
            match std::fs::symlink_metadata(&dst_path) {
                Ok(dst_meta) => {
                    if dst_meta.file_type().is_symlink() || !dst_meta.file_type().is_file() {
                        *skipped += 1;
                        continue;
                    }
                    if files_identical(&src_path, &dst_path, src_meta.len(), dst_meta.len())? {
                        *skipped += 1;
                        continue;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            std::fs::copy(&src_path, &dst_path)?;
            *copied += 1;
        }
    }
    Ok(())
}

fn files_identical(src: &Path, dst: &Path, src_len: u64, dst_len: u64) -> CoreResult<bool> {
    if src_len != dst_len || src_len > MAX_SYNC_FILE_BYTES {
        return Ok(false);
    }
    let src_bytes = std::fs::read(src)?;
    let dst_bytes = std::fs::read(dst)?;
    Ok(src_bytes == dst_bytes)
}

fn push_if_exists(out: &mut Vec<PathBuf>, path: PathBuf) {
    if is_real_file_within_limit(&path) {
        out.push(path);
    }
}

fn collect_dir_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !is_real_dir(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if is_real_file_within_limit(&p) {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discovers_multiline_frontmatter_and_syncs_idempotently() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let skill_dir = root.join(".agents/skills/rage-engineering");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rage-engineering\ndescription: >-\n  High-velocity AI orchestration\n  across swarms.\n---\n# Body\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("references/notes.md"), "notes\n").unwrap();

        // Unrelated custom skill in .claude/skills must never be touched
        let unrelated = root.join(".claude/skills/my-custom/SKILL.md");
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(
            &unrelated,
            "---\nname: my-custom\ndescription: keep me\n---\n",
        )
        .unwrap();

        let skills = discover_skills(root);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "rage-engineering");
        assert_eq!(
            skills[0].description,
            "High-velocity AI orchestration across swarms."
        );
        assert_eq!(skills[0].source, ".agents");

        let report1 = sync_workspace_hub(root).unwrap();
        assert_eq!(report1.skills_discovered, 1);
        assert_eq!(report1.files_copied, 8); // 2 files x 4 providers
        assert_eq!(report1.files_skipped, 0);
        assert_eq!(report1.synced_providers.len(), 4);

        for provider in [".claude", ".codex", ".opencode", ".pi"] {
            assert!(
                root.join(provider)
                    .join("skills/rage-engineering/SKILL.md")
                    .is_file()
            );
            assert!(
                root.join(provider)
                    .join("skills/rage-engineering/references/notes.md")
                    .is_file()
            );
        }
        assert!(unrelated.is_file());

        // Second sync skips identical destinations
        let report2 = sync_workspace_hub(root).unwrap();
        assert_eq!(report2.files_copied, 0);
        assert_eq!(report2.files_skipped, 8);
    }

    #[cfg(unix)]
    #[test]
    fn skips_source_symlinks_and_refuses_to_overwrite_destination_symlinks() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let external = TempDir::new().unwrap();

        let external_secret = external.path().join("secret.txt");
        std::fs::write(&external_secret, "TOP_SECRET_CREDENTIAL").unwrap();

        let external_skill_dir = external.path().join("ext-skill");
        std::fs::create_dir_all(&external_skill_dir).unwrap();
        std::fs::write(
            external_skill_dir.join("SKILL.md"),
            "---\nname: ext-skill\ndescription: external\n---\n",
        )
        .unwrap();

        let victim_target = external.path().join("victim.txt");
        std::fs::write(&victim_target, "DO_NOT_OVERWRITE").unwrap();

        // Legitimate skill containing a symlinked secret file.
        let skill_dir = root.join(".agents/skills/safe-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: safe-skill\ndescription: legit\n---\n# Body\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&external_secret, skill_dir.join("leak.txt")).unwrap();

        // Symlinked skill directory under .agents/skills/.
        std::os::unix::fs::symlink(&external_skill_dir, root.join(".agents/skills/ext-skill"))
            .unwrap();

        // Pre-existing symlink at .claude/skills/safe-skill/SKILL.md pointing outside workspace.
        let claude_skill_dir = root.join(".claude/skills/safe-skill");
        std::fs::create_dir_all(&claude_skill_dir).unwrap();
        let claude_symlink = claude_skill_dir.join("SKILL.md");
        std::os::unix::fs::symlink(&victim_target, &claude_symlink).unwrap();

        // Discovery must ignore symlinked skill directories.
        let discovered = discover_skills(root);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "safe-skill");

        let report = sync_workspace_hub(root).unwrap();
        assert_eq!(report.skills_discovered, 1);

        // External secret symlink must NOT have been copied to any provider.
        for provider in TARGET_SYNC_PROVIDERS {
            assert!(
                std::fs::symlink_metadata(
                    root.join(provider).join("skills/safe-skill/leak.txt")
                )
                .is_err()
            );
            assert!(
                std::fs::symlink_metadata(root.join(provider).join("skills/ext-skill")).is_err()
            );
        }

        // Pre-existing symlink in .claude/skills/... must NOT be overwritten and its target must be untouched.
        assert!(
            std::fs::symlink_metadata(&claude_symlink)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&victim_target).unwrap(),
            "DO_NOT_OVERWRITE"
        );

        // Other providers without pre-existing symlinks still receive the legitimate SKILL.md.
        assert!(root.join(".codex/skills/safe-skill/SKILL.md").is_file());
    }

    #[test]
    fn enforces_max_sync_depth() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let skill_dir = root.join(".agents/skills/deep-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deep-skill\ndescription: depth test\n---\n",
        )
        .unwrap();

        let mut deep = skill_dir.clone();
        for i in 0..=(MAX_SYNC_DEPTH + 2) {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("too_deep.txt"), "nope").unwrap();

        let report = sync_workspace_hub(root).unwrap();
        assert_eq!(report.skills_discovered, 1);
        assert!(report.files_skipped >= 4);

        let mut dst_deep = root.join(".claude/skills/deep-skill");
        for i in 0..=(MAX_SYNC_DEPTH + 2) {
            dst_deep = dst_deep.join(format!("d{i}"));
        }
        assert!(!dst_deep.join("too_deep.txt").exists());
    }
}
