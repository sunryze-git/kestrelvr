//! `cargo xtask release VERSION` dates the Unreleased section of `CHANGELOG.md`, sets the
//! workspace version, commits and tags. `cargo xtask release-notes VERSION` prints a version's
//! section, which the release workflow publishes.

use std::fs;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::{run, workspace_root};

const CHANGELOG: &str = "CHANGELOG.md";
const UNRELEASED: &str = "## [Unreleased]";
const REPOSITORY: &str = "https://github.com/sunryze-git/kestrelvr";

pub fn release(version: Option<&str>) -> Result<()> {
    let version = version.context("usage: cargo xtask release VERSION, such as 26.11")?;
    let cargo_version = cargo_version(version)?;
    let root = workspace_root();
    let tag = format!("v{version}");

    let status =
        output(Command::new("git").args(["status", "--porcelain", "--untracked-files=no"]))?;
    ensure!(
        status.is_empty(),
        "commit or stash the changes to tracked files first"
    );
    let existing = output(Command::new("git").args(["tag", "--list", &tag]))?;
    ensure!(existing.is_empty(), "the tag {tag} exists already");
    let previous =
        output(Command::new("git").args(["tag", "--list", "v*", "--sort=-creatordate"]))?
            .lines()
            .next()
            .map(|tag| tag.trim_start_matches('v').to_owned());

    let date = output(Command::new("date").args(["-u", "+%F"]))?;
    let changelog_path = root.join(CHANGELOG);
    let changelog = fs::read_to_string(&changelog_path)
        .with_context(|| format!("cannot read {}", changelog_path.display()))?;
    let changelog = stamp_changelog(&changelog, version, &date, previous.as_deref())?;
    fs::write(&changelog_path, changelog)?;

    let manifest_path = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    fs::write(
        &manifest_path,
        set_workspace_version(&manifest, &cargo_version)?,
    )?;
    run(Command::new("cargo")
        .args(["update", "--workspace"])
        .current_dir(root))?;

    run(Command::new("git")
        .args([
            "commit",
            "--quiet",
            "--message",
            &format!("Release {version}"),
        ])
        .args([CHANGELOG, "Cargo.toml", "Cargo.lock"])
        .current_dir(root))?;
    run(Command::new("git")
        .args([
            "tag",
            "--annotate",
            &tag,
            "--message",
            &format!("KestrelVR {version}"),
        ])
        .current_dir(root))?;
    println!("Tagged {tag}. Publish it with: git push origin HEAD {tag}");
    Ok(())
}

pub fn release_notes(version: Option<&str>) -> Result<()> {
    let version = version.context("usage: cargo xtask release-notes VERSION")?;
    let path = workspace_root().join(CHANGELOG);
    let changelog =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    print!("{}", section(&changelog, version)?);
    Ok(())
}

/// The Cargo version for a release version: `26.11` becomes `26.11.0`, and `26.11.1` stays.
fn cargo_version(version: &str) -> Result<String> {
    let parts: Vec<&str> = version.split('.').collect();
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let valid = matches!(parts.len(), 2 | 3)
        && parts.iter().all(|part| number(part))
        && parts[0].len() == 2
        && parts[1]
            .parse::<u32>()
            .is_ok_and(|month| (1..=12).contains(&month))
        && !parts[1].starts_with('0');
    ensure!(
        valid,
        "{version} is not a release version: give the year and month, such as 26.11, \
         and a third number for a bugfix release, such as 26.11.1"
    );
    Ok(if parts.len() == 2 {
        format!("{version}.0")
    } else {
        version.to_owned()
    })
}

/// Moves the Unreleased entries under a heading for `version`, and points the links at the
/// end of the file at the new tag.
fn stamp_changelog(
    changelog: &str,
    version: &str,
    date: &str,
    previous: Option<&str>,
) -> Result<String> {
    ensure!(
        !changelog.contains(&format!("## [{version}]")),
        "{CHANGELOG} has a section for {version} already"
    );
    let unreleased = section(changelog, "Unreleased")?;
    ensure!(
        !unreleased.trim().is_empty(),
        "{CHANGELOG} lists nothing under Unreleased"
    );
    let mut stamped = changelog.replacen(
        UNRELEASED,
        &format!("{UNRELEASED}\n\n## [{version}] - {date}"),
        1,
    );

    let unreleased_link = stamped
        .lines()
        .find(|line| line.starts_with("[Unreleased]: "))
        .context("CHANGELOG.md has no [Unreleased] link")?
        .to_owned();
    let version_link = match previous {
        Some(previous) => format!("[{version}]: {REPOSITORY}/compare/v{previous}...v{version}"),
        None => format!("[{version}]: {REPOSITORY}/releases/tag/v{version}"),
    };
    stamped = stamped.replacen(
        &unreleased_link,
        &format!("[Unreleased]: {REPOSITORY}/compare/v{version}...HEAD\n{version_link}"),
        1,
    );
    Ok(stamped)
}

/// The body of a version's section, without its heading.
fn section<'a>(changelog: &'a str, version: &str) -> Result<&'a str> {
    let heading = format!("## [{version}]");
    let start = changelog
        .lines()
        .find(|line| line.starts_with(&heading))
        .and_then(|line| changelog.find(line).map(|at| at + line.len()))
        .with_context(|| format!("{CHANGELOG} has no section for {version}"))?;
    let rest = &changelog[start..];
    let end = [rest.find("\n## ["), rest.find("\n[")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    Ok(rest[..end].trim_matches('\n'))
}

fn set_workspace_version(manifest: &str, version: &str) -> Result<String> {
    let start = manifest
        .find("[workspace.package]")
        .context("Cargo.toml has no [workspace.package]")?;
    let line_start = manifest[start..]
        .find("\nversion = ")
        .map(|at| start + at + 1)
        .context("[workspace.package] has no version")?;
    let line_end = manifest[line_start..]
        .find('\n')
        .map_or(manifest.len(), |at| line_start + at);
    Ok(format!(
        "{}version = \"{version}\"{}",
        &manifest[..line_start],
        &manifest[line_end..]
    ))
}

fn output(command: &mut Command) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .current_dir(workspace_root())
        .output()
        .with_context(|| format!("cannot run `{program}`"))?;
    if !output.status.success() {
        bail!(
            "`{program}` failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: &str = "# Changelog\n\nIntro.\n\n## [Unreleased]\n\n### Added\n\n- A thing.\n\n\
                          [Unreleased]: https://github.com/sunryze-git/kestrelvr/commits/main\n";

    #[test]
    fn takes_year_and_month_with_an_optional_patch() {
        assert_eq!(cargo_version("26.11").unwrap(), "26.11.0");
        assert_eq!(cargo_version("26.1").unwrap(), "26.1.0");
        assert_eq!(cargo_version("26.11.2").unwrap(), "26.11.2");
        for bad in [
            "26",
            "26.13",
            "26.0",
            "26.01",
            "2026.11",
            "26.11.x",
            "v26.11",
            "26.11.1.1",
        ] {
            assert!(cargo_version(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn stamps_the_first_release() {
        let after = stamp_changelog(BEFORE, "26.11", "2026-11-27", None).unwrap();
        assert_eq!(
            after,
            "# Changelog\n\nIntro.\n\n## [Unreleased]\n\n## [26.11] - 2026-11-27\n\n### Added\n\n\
             - A thing.\n\n\
             [Unreleased]: https://github.com/sunryze-git/kestrelvr/compare/v26.11...HEAD\n\
             [26.11]: https://github.com/sunryze-git/kestrelvr/releases/tag/v26.11\n"
        );
        assert_eq!(section(&after, "26.11").unwrap(), "### Added\n\n- A thing.");
        assert_eq!(section(&after, "Unreleased").unwrap(), "");
    }

    #[test]
    fn links_a_later_release_to_the_one_before() {
        let first = stamp_changelog(BEFORE, "26.11", "2026-11-27", None).unwrap();
        let next = first.replacen(
            "## [Unreleased]",
            "## [Unreleased]\n\n### Fixed\n\n- A bug.",
            1,
        );
        let after = stamp_changelog(&next, "26.11.1", "2026-11-30", Some("26.11")).unwrap();
        assert!(after.contains(
            "[Unreleased]: https://github.com/sunryze-git/kestrelvr/compare/v26.11.1...HEAD\n"
        ));
        assert!(after.contains(
            "[26.11.1]: https://github.com/sunryze-git/kestrelvr/compare/v26.11...v26.11.1\n"
        ));
        assert!(
            after.contains(
                "[26.11]: https://github.com/sunryze-git/kestrelvr/releases/tag/v26.11\n"
            )
        );
        assert_eq!(section(&after, "26.11.1").unwrap(), "### Fixed\n\n- A bug.");
        assert_eq!(section(&after, "26.11").unwrap(), "### Added\n\n- A thing.");
    }

    #[test]
    fn refuses_an_empty_or_repeated_release() {
        let empty = BEFORE.replace("### Added\n\n- A thing.\n\n", "");
        assert!(stamp_changelog(&empty, "26.11", "2026-11-27", None).is_err());
        let first = stamp_changelog(BEFORE, "26.11", "2026-11-27", None).unwrap();
        assert!(stamp_changelog(&first, "26.11", "2026-11-28", None).is_err());
    }

    #[test]
    fn sets_only_the_workspace_version() {
        let manifest = "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\n\
                        edition = \"2024\"\n\n[workspace.dependencies]\nfoo = { version = \"1\" }\n";
        assert_eq!(
            set_workspace_version(manifest, "26.11.0").unwrap(),
            manifest.replace("version = \"0.1.0\"", "version = \"26.11.0\"")
        );
    }
}
