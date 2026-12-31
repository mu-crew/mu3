use std::path::Path;
use std::process::Command;

/// `git -C <dir>` without the inherited `GIT_*` variables and the user's config. A `GIT_DIR` set by
/// a git hook would override `-C`, so that a fixture commits into the real repository.
pub fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=mu3 test"])
        .args(["-c", "user.email=mu3@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .arg("-C")
        .arg(dir);
    cmd
}

/// Run `git` in `dir`, require success, and return its trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_command(dir).args(args).output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
