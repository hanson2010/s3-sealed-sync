//! Rules about file names. Paths are relative and use `/` on every platform.

/// Folder inside the synced folder for the program's own files. Never synced.
pub const OWN_FOLDER: &str = ".s3-sealed-sync";

/// Longest file or folder name, in bytes. This is the Linux limit; Windows allows more.
const MAX_NAME: usize = 255;

/// Whether the path is an empty folder, which is synced like a file of its own. Its path ends
/// with `/`. Folders that hold something need no entry.
pub fn is_folder(path: &str) -> bool {
    path.ends_with('/')
}

/// Whether every supported platform can store this path. Also refuses paths that would
/// lead outside the synced folder or into the program's own folder.
pub fn is_portable(path: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    fold(path.split('/').next().unwrap_or_default()) != OWN_FOLDER
        && path.split('/').all(is_portable_name)
}

fn is_portable_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    // An ending dot also covers "." and "..".
    !(name.is_empty()
        || name.len() > MAX_NAME
        || name.ends_with(['.', ' '])
        || name.contains(|c: char| c.is_control() || r#"<>:"\|?*"#.contains(c))
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || numbered("COM")
        || numbered("LPT"))
}

/// Paths with equal results are the same file on Windows.
pub fn fold(path: &str) -> String {
    path.to_lowercase()
}

/// Name for the local version when both sides changed, for example
/// `notes (conflict, laptop, 2026-12-26 14-05-09).txt`.
pub fn conflict_copy(path: &str, device: &str, when: &str, taken: impl Fn(&str) -> bool) -> String {
    let clean = |text: &str, max: usize| -> String {
        let text: String = text
            .chars()
            .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
            .collect();
        cut(&text, max).trim().to_owned()
    };
    let (device, when) = (clean(device, 60), clean(when, 40));
    let (folder, name) = match path.rfind('/') {
        Some(at) => path.split_at(at + 1),
        None => ("", path),
    };
    // A leading dot marks a hidden file, not an extension.
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 && name.len() - at <= 20 => name.split_at(at),
        _ => (name, ""),
    };
    (1..)
        .map(|n| {
            let number = if n == 1 {
                String::new()
            } else {
                format!(", {n}")
            };
            let end = format!(" (conflict, {device}, {when}{number}){extension}");
            format!("{folder}{}{end}", cut(stem, MAX_NAME - end.len()))
        })
        .find(|name| !taken(name))
        .expect("some number is free")
}

/// Whether the name was made by [`conflict_copy`].
pub fn is_conflict_copy(path: &str) -> bool {
    let name = &path[path.rfind('/').map_or(0, |at| at + 1)..];
    let end = name.rfind(" (conflict, ").map(|at| &name[at..]);
    end.is_some_and(|end| end.contains(')') && end.matches(", ").count() >= 2)
}

/// The longest start of `text` that fits in `max` bytes.
fn cut(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_paths() {
        for good in [
            "a.txt",
            "Docs/résumé.txt",
            "日本/ファイル",
            ".hidden",
            "console.txt",
            "COM10",
            "com.txt",
            "a..b",
            "docs/.s3-sealed-sync",
            "empty/folder/",
        ] {
            assert!(is_portable(good), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../up",
            "a/../b",
            "a//b",
            "/",
            "a//",
            "nul/",
            ".s3-sealed-sync/",
            "./a",
            "C:/x",
            "a\\b",
            "what?",
            "dot.",
            "space ",
            "a\nb",
            "nul",
            "NUL.txt",
            "nul .txt",
            "docs/com1.log",
            "LPT9",
            ".s3-sealed-sync/state",
            ".S3-Sealed-Sync/state",
        ] {
            assert!(!is_portable(bad), "{bad:?}");
        }
        assert!(is_portable(&"a".repeat(255)));
        assert!(!is_portable(&"é".repeat(128)));
    }

    #[test]
    fn conflict_copy_names() {
        let copy = |path| conflict_copy(path, "laptop", "2026-12-26 14-05-09", |_| false);
        assert_eq!(
            copy("docs/notes.txt"),
            "docs/notes (conflict, laptop, 2026-12-26 14-05-09).txt"
        );
        assert_eq!(
            copy(".profile"),
            ".profile (conflict, laptop, 2026-12-26 14-05-09)"
        );
        assert_eq!(
            copy("a.b/c"),
            "a.b/c (conflict, laptop, 2026-12-26 14-05-09)"
        );

        let second = conflict_copy("a.txt", "pc", "now", |n| n == "a (conflict, pc, now).txt");
        assert_eq!(second, "a (conflict, pc, now, 2).txt");
    }

    #[test]
    fn conflict_copies_are_always_portable() {
        let long = format!("docs/{}.txt", "é".repeat(125));
        for path in [
            "a.txt",
            "x/.b",
            &long,
            "no extension",
            "odd.a very long ending, not a type",
        ] {
            for device in ["laptop", "my/pc: \"home\"?", "", &"ж".repeat(200)] {
                let name = conflict_copy(path, device, "2026-12-26 14:05:09", |_| false);
                assert!(is_portable(&name), "{name}");
            }
        }
    }

    #[test]
    fn conflict_copies_are_recognised() {
        for path in ["a/notes.txt", "x (conflict, y).txt", "no extension"] {
            assert!(!is_conflict_copy(path));
            let copy = conflict_copy(path, "pc", "2026-12-26 14-05-09", |_| false);
            assert!(is_conflict_copy(&copy), "{copy}");
        }
        assert!(!is_conflict_copy("old (conflict, pc, 2026)/notes.txt"));
    }
}
