//! Self-contained assets: every skill and prompt file is embedded in the binary, and
//! `mu3 init` installs them (no hooks, no settings edits) for the detected harnesses.
//!
//! Install policy
//! * The shared Agent Skill dir `~/.agents/skills/mu3/` is always installed (Pi reads skills
//!   from there).
//! * Per-harness dirs are installed for every harness whose config dir exists under `$HOME`,
//!   plus any harness named explicitly via `--harness`.
//! * Every file is compared byte-for-byte first, so re-running is idempotent and only
//!   changed files are rewritten.

use std::borrow::Cow;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::error::{Mu3Error, Result};

/// A file embedded in the binary: path relative to its install root, plus its bytes.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    pub rel: &'static str,
    pub content: &'static str,
}

/// `SKILL.md` + `recipes/*.md`, relative to a `.../skills/mu3/` dir.
pub const SKILL_FILES: &[Asset] = &[
    Asset {
        rel: "SKILL.md",
        content: include_str!("../skills/mu3/SKILL.md"),
    },
    Asset {
        rel: "recipes/adversarial-review.md",
        content: include_str!("../skills/mu3/recipes/adversarial-review.md"),
    },
    Asset {
        rel: "recipes/brief.md",
        content: include_str!("../skills/mu3/recipes/brief.md"),
    },
    Asset {
        rel: "recipes/catch-up.md",
        content: include_str!("../skills/mu3/recipes/catch-up.md"),
    },
    Asset {
        rel: "recipes/cleanup.md",
        content: include_str!("../skills/mu3/recipes/cleanup.md"),
    },
    Asset {
        rel: "recipes/course-correct.md",
        content: include_str!("../skills/mu3/recipes/course-correct.md"),
    },
    Asset {
        rel: "recipes/findings.md",
        content: include_str!("../skills/mu3/recipes/findings.md"),
    },
    Asset {
        rel: "recipes/merge.md",
        content: include_str!("../skills/mu3/recipes/merge.md"),
    },
    Asset {
        rel: "recipes/models.md",
        content: include_str!("../skills/mu3/recipes/models.md"),
    },
    Asset {
        rel: "recipes/orchestrator-loop.md",
        content: include_str!("../skills/mu3/recipes/orchestrator-loop.md"),
    },
    Asset {
        rel: "recipes/recovery.md",
        content: include_str!("../skills/mu3/recipes/recovery.md"),
    },
    Asset {
        rel: "recipes/remote-workers.md",
        content: include_str!("../skills/mu3/recipes/remote-workers.md"),
    },
    Asset {
        rel: "recipes/split.md",
        content: include_str!("../skills/mu3/recipes/split.md"),
    },
    Asset {
        rel: "recipes/test-health.md",
        content: include_str!("../skills/mu3/recipes/test-health.md"),
    },
    Asset {
        rel: "recipes/visuals.md",
        content: include_str!("../skills/mu3/recipes/visuals.md"),
    },
];

/// `mu3-*.md` slash prompts, relative to a harness prompts dir.
pub const PROMPT_FILES: &[Asset] = &[
    Asset {
        rel: "mu3-catch-up.md",
        content: include_str!("../prompts/mu3-catch-up.md"),
    },
    Asset {
        rel: "mu3-cleanup.md",
        content: include_str!("../prompts/mu3-cleanup.md"),
    },
    Asset {
        rel: "mu3-next.md",
        content: include_str!("../prompts/mu3-next.md"),
    },
    Asset {
        rel: "mu3-review.md",
        content: include_str!("../prompts/mu3-review.md"),
    },
    Asset {
        rel: "mu3-status.md",
        content: include_str!("../prompts/mu3-status.md"),
    },
    Asset {
        rel: "mu3-ultracode.md",
        content: include_str!("../prompts/mu3-ultracode.md"),
    },
];

/// Retired prompt names removed in the 14→6 trim; `mu3 init` prunes these and `mu3 doctor`
/// flags them so upgrades do not leave stale slash commands or Grok/Muse prompt-skills behind.
pub const RETIRED_PROMPTS: &[&str] = &[
    "mu3-debug",
    "mu3-join",
    "mu3-land",
    "mu3-research",
    "mu3-split",
    "mu3-sweep",
    "mu3-tournament",
    "mu3-until",
];

/// Harnesses `mu3 init` knows about (same set as `run reserve --harness`).
pub const HARNESSES: &[&str] = &["pi", "claude", "codex", "muse", "grok"];

/// Shared Agent Skill dir (relative to `$HOME`); Pi reads skills from here.
pub const SHARED_SKILL_DIR: &str = ".agents/skills/mu3";

/// How a prompt's argument reads in a user-invoked skill (Grok/Muse have no `$@` substitution).
const PROMPT_ARGUMENT: &str = "the text the user gave with this skill";

/// Where one harness keeps its config (detection), skill and prompts (all relative to `$HOME`).
struct Layout {
    config_dir: &'static str,
    skill_dir: Option<&'static str>,
    prompt_dir: Option<&'static str>,
    /// Per-prompt skills (`<parent>/mu3-foo/SKILL.md`), like terminal `mu` ships for Grok.
    prompt_skill_parent: Option<&'static str>,
}

fn layout(harness: &str) -> Option<Layout> {
    Some(match harness {
        "pi" => Layout {
            config_dir: ".pi/agent",
            skill_dir: None,
            prompt_dir: Some(".pi/agent/prompts"),
            prompt_skill_parent: None,
        },
        "claude" => Layout {
            config_dir: ".claude",
            skill_dir: Some(".claude/skills/mu3"),
            prompt_dir: Some(".claude/commands"),
            prompt_skill_parent: None,
        },
        "codex" => Layout {
            config_dir: ".codex",
            skill_dir: Some(".codex/skills/mu3"),
            prompt_dir: Some(".codex/prompts"),
            prompt_skill_parent: None,
        },
        "muse" => Layout {
            config_dir: ".muse",
            skill_dir: Some(".muse/skills/mu3"),
            prompt_dir: None,
            prompt_skill_parent: Some(".muse/skills"),
        },
        "grok" => Layout {
            config_dir: ".grok",
            skill_dir: Some(".grok/skills/mu3"),
            prompt_dir: None,
            prompt_skill_parent: Some(".grok/skills"),
        },
        _ => return None,
    })
}

/// `$HOME`, which must be set and non-empty.
pub fn home_dir() -> Result<PathBuf> {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h)),
        _ => Err(Mu3Error::InvalidInput(
            "$HOME is not set; cannot locate harness directories".into(),
        )),
    }
}

/// Harnesses whose config dir exists under `home`.
pub fn detect_harnesses(home: &Path) -> Vec<&'static str> {
    HARNESSES
        .iter()
        .copied()
        .filter(|h| layout(h).is_some_and(|l| home.join(l.config_dir).is_dir()))
        .collect()
}

/// Parse `--harness` values (`pi,claude,...,all`) into a de-duplicated list in canonical order.
pub fn parse_harnesses(items: &[String]) -> Result<Vec<&'static str>> {
    let mut want = [false; HARNESSES.len()];
    for raw in items {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if name == "all" {
            want = [true; HARNESSES.len()];
        } else if let Some(i) = HARNESSES.iter().position(|h| *h == name) {
            want[i] = true;
        } else {
            return Err(Mu3Error::InvalidInput(format!(
                "unknown harness '{name}' (expected one of: {}, all)",
                HARNESSES.join("|")
            )));
        }
    }
    Ok(HARNESSES
        .iter()
        .copied()
        .zip(want)
        .filter(|(_, w)| *w)
        .map(|(h, _)| h)
        .collect())
}

/// One file `mu3 init` manages: where it goes and what it must contain.
#[derive(Debug, Clone)]
pub struct Planned {
    pub path: PathBuf,
    pub content: Cow<'static, str>,
}

fn expand_prompt_argument_placeholders(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(pos) = rest.find("${@:-") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 5..];
        if let Some(close) = after.find('}') {
            let default = &after[..close];
            out.push_str(PROMPT_ARGUMENT);
            out.push_str(", else ");
            out.push_str(default);
            rest = &after[close + 1..];
        } else {
            out.push_str("${@:-");
            rest = after;
        }
    }
    out.push_str(rest);
    out.replace("$@", PROMPT_ARGUMENT)
}

/// One shipped slash prompt as a user-invoked skill (`disable-model-invocation`), for Grok/Muse.
pub fn render_prompt_as_skill(name: &str, content: &'static str) -> Option<Cow<'static, str>> {
    let rest = content.strip_prefix("---\n")?;
    let (front, body) = rest.split_once("\n---\n")?;
    let description = front.lines().find_map(|line| {
        let (key, val) = line.split_once(':')?;
        (key.trim() == "description").then(|| val.trim().trim_matches('"'))
    })?;
    if description.is_empty() {
        return None;
    }
    let body = expand_prompt_argument_placeholders(body);
    let head = format!(
        "---\nname: {name}\ndescription: \"{description}\"\ndisable-model-invocation: true\n---\n"
    );
    Some(Cow::Owned(format!("{head}{body}")))
}

/// Render a prompt template for a specific harness: Pi uses `$@` / `${@:-default}`,
/// while Claude Code and Codex expand `$ARGUMENTS`.
fn render_prompt(harness: &str, content: &'static str) -> Cow<'static, str> {
    if !matches!(harness, "claude" | "codex") {
        return Cow::Borrowed(content);
    }
    let mut out = String::with_capacity(content.len() + 16);
    let mut rest = content;
    while let Some(pos) = rest.find("${@:-") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 5..];
        if let Some(close) = after.find('}') {
            let default = &after[..close];
            out.push_str("$ARGUMENTS (default: ");
            out.push_str(default);
            out.push(')');
            rest = &after[close + 1..];
        } else {
            out.push_str("${@:-");
            rest = after;
        }
    }
    out.push_str(rest);
    Cow::Owned(out.replace("$@", "$ARGUMENTS"))
}

/// Files of the shared Agent Skill dir.
pub fn shared_skill_files(home: &Path) -> Vec<Planned> {
    SKILL_FILES
        .iter()
        .map(|a| Planned {
            path: home.join(SHARED_SKILL_DIR).join(a.rel),
            content: Cow::Borrowed(a.content),
        })
        .collect()
}

/// Skill copies, slash prompts, and prompt-skills for one harness (not `~/.agents/skills/mu3`).
pub fn harness_install_files(home: &Path, harness: &str) -> Vec<Planned> {
    let Some(l) = layout(harness) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    if let Some(dir) = l.skill_dir {
        files.extend(SKILL_FILES.iter().map(|a| Planned {
            path: home.join(dir).join(a.rel),
            content: Cow::Borrowed(a.content),
        }));
    }
    if let Some(dir) = l.prompt_dir {
        files.extend(PROMPT_FILES.iter().map(|a| Planned {
            path: home.join(dir).join(a.rel),
            content: render_prompt(harness, a.content),
        }));
    }
    if let Some(parent) = l.prompt_skill_parent {
        for a in PROMPT_FILES {
            let skill_name = a.rel.strip_suffix(".md").unwrap_or(a.rel);
            let content = render_prompt_as_skill(skill_name, a.content).unwrap_or_else(|| {
                panic!(
                    "embedded prompt {:?} must have frontmatter description",
                    a.rel
                )
            });
            files.push(Planned {
                path: home.join(parent).join(skill_name).join("SKILL.md"),
                content,
            });
        }
    }
    files
}

/// Retired prompt files / prompt-skill directories that may remain from older `mu3 init` runs.
pub fn harness_retired_paths(home: &Path, harness: &str) -> Vec<PathBuf> {
    let Some(l) = layout(harness) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    if let Some(dir) = l.prompt_dir {
        for name in RETIRED_PROMPTS {
            paths.push(home.join(dir).join(format!("{name}.md")));
        }
    }
    if let Some(parent) = l.prompt_skill_parent {
        for name in RETIRED_PROMPTS {
            paths.push(home.join(parent).join(name));
        }
    }
    paths
}

/// Retired prompt paths across all requested harnesses.
pub fn retired_paths(home: &Path, harnesses: &[&str]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for h in harnesses {
        paths.extend(harness_retired_paths(home, h));
    }
    paths
}

/// Every file to install: the shared skill dir plus each requested harness's skill/prompts.
pub fn plan(home: &Path, harnesses: &[&str]) -> Vec<Planned> {
    let mut files = shared_skill_files(home);
    for h in harnesses {
        files.extend(harness_install_files(home, h));
    }
    files
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Missing,
    Outdated,
    Current,
}

/// Compare the bytes on disk with the embedded content.
pub fn classify(path: &Path, content: &str) -> Result<FileState> {
    match fs::read(path) {
        Ok(bytes) if bytes == content.as_bytes() => Ok(FileState::Current),
        Ok(_) => Ok(FileState::Outdated),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileState::Missing),
        Err(e) => Err(e.into()),
    }
}

/// Write `content` to `path` via a same-dir temp file + rename, so a crash never leaves a
/// half-written skill behind.
fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Mu3Error::InvalidInput(format!("no parent dir for {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = parent.join(format!(".{name}.mu3-tmp-{}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Outcome of [`install`] + [`prune`]. In a dry run `written`/`updated`/`removed` stay empty
/// and the `would_*` lists carry the plan instead.
#[derive(Debug, Default)]
pub struct InstallReport {
    pub written: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub would_write: Vec<PathBuf>,
    pub would_update: Vec<PathBuf>,
    pub would_remove: Vec<PathBuf>,
    pub unchanged: usize,
}

/// Remove (or, with `dry_run`, only plan to remove) any existing retired prompt files or
/// prompt-skill directories in `paths`.
pub fn prune(paths: &[PathBuf], dry_run: bool, rep: &mut InstallReport) -> Result<()> {
    for p in paths {
        let Ok(meta) = fs::symlink_metadata(p) else {
            continue;
        };
        if dry_run {
            rep.would_remove.push(p.clone());
        } else if meta.is_dir() {
            fs::remove_dir_all(p)?;
            rep.removed.push(p.clone());
        } else {
            fs::remove_file(p)?;
            rep.removed.push(p.clone());
        }
    }
    Ok(())
}

/// Install (or, with `dry_run`, only plan) every file in `files`.
pub fn install(files: &[Planned], dry_run: bool) -> Result<InstallReport> {
    let mut rep = InstallReport::default();
    for f in files {
        match classify(&f.path, &f.content)? {
            FileState::Current => rep.unchanged += 1,
            FileState::Missing if dry_run => rep.would_write.push(f.path.clone()),
            FileState::Outdated if dry_run => rep.would_update.push(f.path.clone()),
            FileState::Missing => {
                write_atomic(&f.path, &f.content)?;
                rep.written.push(f.path.clone());
            }
            FileState::Outdated => {
                write_atomic(&f.path, &f.content)?;
                rep.updated.push(f.path.clone());
            }
        }
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_every_skill_and_prompt_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut disk_skills: Vec<String> = vec!["SKILL.md".into()];
        for entry in fs::read_dir(root.join("skills/mu3/recipes")).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name.ends_with(".md") {
                disk_skills.push(format!("recipes/{name}"));
            }
        }
        disk_skills.sort();
        let mut embedded_skills: Vec<String> =
            SKILL_FILES.iter().map(|a| a.rel.to_string()).collect();
        embedded_skills.sort();
        assert_eq!(embedded_skills, disk_skills, "skills/mu3/ vs SKILL_FILES");

        let mut disk_prompts: Vec<String> = fs::read_dir(root.join("prompts"))
            .unwrap()
            .filter_map(|e| {
                let n = e.unwrap().file_name().into_string().unwrap();
                n.ends_with(".md").then_some(n)
            })
            .collect();
        disk_prompts.sort();
        let mut embedded_prompts: Vec<String> =
            PROMPT_FILES.iter().map(|a| a.rel.to_string()).collect();
        embedded_prompts.sort();
        assert_eq!(embedded_prompts, disk_prompts, "prompts/ vs PROMPT_FILES");

        // Claude/Codex prompts rewrite $@ / ${@:-...} to $ARGUMENTS; Pi keeps $@.
        let claude = render_prompt("claude", "Goal: $@\nTarget: ${@:-repo}");
        assert_eq!(
            claude,
            "Goal: $ARGUMENTS\nTarget: $ARGUMENTS (default: repo)"
        );
        let pi = render_prompt("pi", "Goal: $@");
        assert_eq!(pi, "Goal: $@");

        for prompt in PROMPT_FILES {
            let name = prompt.rel.strip_suffix(".md").unwrap();
            let skill = render_prompt_as_skill(name, prompt.content)
                .unwrap_or_else(|| panic!("prompt {} failed render_prompt_as_skill", prompt.rel));
            assert!(skill.contains("disable-model-invocation: true"));
            assert!(!skill.contains("$@"), "unexpanded $@ in {}", prompt.rel);
            assert!(
                !skill.contains("${@:-"),
                "unexpanded ${{@:- in {}",
                prompt.rel
            );
        }
        for retired in RETIRED_PROMPTS {
            let rel = format!("{retired}.md");
            assert!(
                !PROMPT_FILES.iter().any(|p| p.rel == rel),
                "RETIRED_PROMPTS overlaps active PROMPT_FILES: {rel}"
            );
        }
        let sample = include_str!("../prompts/mu3-review.md");
        let skill = render_prompt_as_skill("mu3-review", sample).unwrap();
        assert!(skill.contains(&format!(
            "Target: {PROMPT_ARGUMENT}, else the uncommitted changes in this repo"
        )));
    }

    #[test]
    fn parses_harness_lists() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_harnesses(&v(&["claude", "pi", "pi"])).unwrap(),
            vec!["pi", "claude"]
        );
        assert_eq!(parse_harnesses(&v(&["all"])).unwrap().len(), 5);
        assert!(parse_harnesses(&v(&["vim"])).is_err());
    }
}
