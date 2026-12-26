//! Files and folders that the user does not want to sync on this device.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::names::{self, fold};

/// More rules than anybody needs. Every rule is tried on every name.
const MAX_RULES: usize = 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exclusions {
    pub size: SizeRule,
    pub names: Vec<NameRule>,
}

/// Which files are left out by size, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeRule {
    pub enabled: bool,
    pub kind: SizeKind,
    pub first: u64,
    /// Only for ranges.
    pub second: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SizeKind {
    #[default]
    Bigger,
    Smaller,
    /// From the first to the second size.
    Between,
    /// Smaller than the first or bigger than the second size.
    Outside,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameRule {
    pub enabled: bool,
    pub applies_to: AppliesTo,
    /// Not used for extensions.
    pub criteria: Criteria,
    pub target: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppliesTo {
    FilesAndFolders,
    Files,
    Folders,
    /// Files with this extension.
    Extension,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Criteria {
    Equals,
    BeginsWith,
    EndsWith,
    Contains,
}

impl SizeRule {
    fn matches(&self, size: u64) -> bool {
        self.enabled
            && match self.kind {
                SizeKind::Bigger => size > self.first,
                SizeKind::Smaller => size < self.first,
                SizeKind::Between => (self.first..=self.second).contains(&size),
                SizeKind::Outside => !(self.first..=self.second).contains(&size),
            }
    }
}

impl NameRule {
    /// `name` is already folded.
    fn matches(&self, name: &str, is_folder: bool) -> bool {
        let applies = match self.applies_to {
            AppliesTo::FilesAndFolders => true,
            AppliesTo::Folders => is_folder,
            AppliesTo::Files | AppliesTo::Extension => !is_folder,
        };
        if !self.enabled || !applies {
            return false;
        }
        let target = fold(&self.target);
        if self.applies_to == AppliesTo::Extension {
            let stem = name.strip_suffix(&target).and_then(|s| s.strip_suffix('.'));
            // A leading dot marks a hidden file, not an extension.
            return stem.is_some_and(|stem| !stem.is_empty());
        }
        match self.criteria {
            Criteria::Equals => name == target,
            Criteria::BeginsWith => name.starts_with(&target),
            Criteria::EndsWith => name.ends_with(&target),
            Criteria::Contains => name.contains(&target),
        }
    }
}

impl Exclusions {
    /// For a new setup: temporary files, and what Windows creates for its own use.
    pub fn defaults() -> Self {
        let name = |enabled, criteria, target: &str| NameRule {
            enabled,
            applies_to: AppliesTo::FilesAndFolders,
            criteria,
            target: target.into(),
        };
        Self {
            size: SizeRule::default(),
            names: vec![
                name(true, Criteria::Equals, "Thumbs.db"),
                name(true, Criteria::Equals, "desktop.ini"),
                name(true, Criteria::BeginsWith, "~"),
                // Off, because files such as `.gitignore` are often wanted.
                name(false, Criteria::BeginsWith, "."),
                name(true, Criteria::Contains, "~."),
                NameRule {
                    applies_to: AppliesTo::Extension,
                    ..name(true, Criteria::Equals, "crdownload")
                },
            ],
        }
    }

    /// Brings rules from the user into their usual form, or says what is wrong.
    pub fn check(mut self) -> Result<Self> {
        ensure!(self.names.len() <= MAX_RULES, "there are too many rules");
        for rule in &mut self.names {
            if rule.applies_to == AppliesTo::Extension {
                rule.target = rule.target.trim().trim_start_matches('.').into();
            }
            ensure!(!rule.target.trim().is_empty(), "a rule has no text");
            ensure!(
                !rule.target.contains(['/', '\\']),
                "\"{}\" is not a name: rules are for names, not for paths",
                rule.target
            );
        }
        let is_range = matches!(self.size.kind, SizeKind::Between | SizeKind::Outside);
        ensure!(
            !self.size.enabled || !is_range || self.size.first <= self.size.second,
            "the first size is larger than the second one"
        );
        Ok(self)
    }

    /// Whether a file or folder with this name is left out.
    pub fn has_name(&self, name: &str, is_folder: bool) -> bool {
        let name = fold(name);
        self.names.iter().any(|rule| rule.matches(&name, is_folder))
    }

    /// Whether the name of a file or empty folder, or of a folder it is in, is left out.
    pub fn has_path(&self, path: &str) -> bool {
        if !self.names.iter().any(|rule| rule.enabled) {
            return false;
        }
        let is_folder = names::is_folder(path);
        let mut parts = path.trim_end_matches('/').split('/').rev();
        let last = parts.next().unwrap_or_default();
        self.has_name(last, is_folder) || parts.any(|folder| self.has_name(folder, true))
    }

    /// Whether files of this size are left out.
    pub fn has_size(&self, size: u64) -> bool {
        self.size.matches(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(applies_to: AppliesTo, criteria: Criteria, target: &str) -> Exclusions {
        let rule = NameRule {
            enabled: true,
            applies_to,
            criteria,
            target: target.into(),
        };
        Exclusions {
            names: vec![rule],
            ..Exclusions::default()
        }
    }

    #[test]
    fn names_match_as_described() {
        use AppliesTo::*;
        use Criteria::*;
        let cases = [
            (FilesAndFolders, Equals, "Thumbs.db", "a/thumbs.DB", true),
            (FilesAndFolders, Equals, "Thumbs.db", "Thumbs.db/b", true),
            (FilesAndFolders, Equals, "Thumbs.db", "Thumbs.db2", false),
            (Files, Equals, "x", "x", true),
            (Files, Equals, "x", "x/", false),
            (Files, Equals, "x", "x/y", false),
            (Folders, Equals, "x", "x", false),
            (Folders, Equals, "x", "x/", true),
            (Folders, Equals, "x", "a/X/b/c.txt", true),
            (FilesAndFolders, BeginsWith, ".", "a/.git/config", true),
            (FilesAndFolders, BeginsWith, ".", "a.b/c.d", false),
            (FilesAndFolders, EndsWith, "~", "a/b~", true),
            (FilesAndFolders, EndsWith, "~", "a/~b", false),
            (FilesAndFolders, Contains, "Ä~", "aä~b", true),
            (Extension, Equals, "tmp", "a/b.TMP", true),
            (Extension, Equals, "tar.gz", "b.tar.gz", true),
            (Extension, Equals, "tmp", "tmp", false),
            (Extension, Equals, "tmp", ".tmp", false),
            (Extension, Equals, "tmp", "atmp", false),
            (Extension, Equals, "tmp", "b.tmp/c", false),
        ];
        for (applies_to, criteria, target, path, expected) in cases {
            let rules = rule(applies_to, criteria, target);
            assert_eq!(rules.has_path(path), expected, "{rules:?} {path}");
            let mut off = rules;
            off.names[0].enabled = false;
            assert!(!off.has_path(path));
        }
    }

    #[test]
    fn sizes_match_as_described() {
        let matching = |kind, enabled| {
            let rule = SizeRule {
                enabled,
                kind,
                first: 10,
                second: 20,
            };
            let sizes = [9, 10, 11, 19, 20, 21].into_iter();
            sizes.filter(|s| rule.matches(*s)).collect::<Vec<_>>()
        };
        assert_eq!(matching(SizeKind::Bigger, true), [11, 19, 20, 21]);
        assert_eq!(matching(SizeKind::Smaller, true), [9]);
        assert_eq!(matching(SizeKind::Between, true), [10, 11, 19, 20]);
        assert_eq!(matching(SizeKind::Outside, true), [9, 21]);
        assert!(matching(SizeKind::Outside, false).is_empty());
    }

    #[test]
    fn rules_are_checked() {
        let extension = rule(AppliesTo::Extension, Criteria::Equals, " .tmp");
        assert_eq!(extension.check().unwrap().names[0].target, "tmp");
        for bad in ["", " ", "a/b", "a\\b"] {
            let rules = rule(AppliesTo::Files, Criteria::Equals, bad);
            assert!(rules.check().is_err(), "{bad:?}");
        }
        assert!(Exclusions::defaults().check().is_ok());
        let mut range = Exclusions::default();
        range.size.first = 2;
        range.size.kind = SizeKind::Between;
        assert!(range.clone().check().is_ok());
        range.size.enabled = true;
        assert!(range.check().is_err());
    }
}
