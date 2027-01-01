//! Reads the part of Git's configuration syntax that Git itself writes.
//! Anything else is `None`, which sends the caller to the `git` command.

/// Keys are `section.name` or `section.subsection.name`, with everything but
/// the subsection in lowercase. A key without `=` has no value.
pub(crate) type Entries = Vec<(String, Option<String>)>;

pub(crate) fn parse(bytes: &[u8]) -> Option<Entries> {
    let text = std::str::from_utf8(bytes).ok()?.replace("\r\n", "\n");
    let mut rest = text.as_str();
    let mut section = String::new();
    let mut entries = Vec::new();
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n']);
        let Some(first) = rest.chars().next() else {
            return Some(entries);
        };
        match first {
            '#' | ';' => rest = rest.find('\n').map_or("", |end| &rest[end..]),
            '[' => (section, rest) = section_header(&rest[1..])?,
            _ => {
                let end = rest
                    .find(|character: char| !character.is_ascii_alphanumeric() && character != '-')
                    .unwrap_or(rest.len());
                if section.is_empty() || !first.is_ascii_alphabetic() {
                    return None;
                }
                let key = format!("{section}.{}", rest[..end].to_ascii_lowercase());
                rest = rest[end..].trim_start_matches([' ', '\t']);
                let value = if let Some(after) = rest.strip_prefix('=') {
                    let (value, after) = parse_value(after)?;
                    rest = after;
                    Some(value)
                } else if rest.is_empty() || rest.starts_with('\n') {
                    None
                } else {
                    return None;
                };
                entries.push((key, value));
            }
        }
    }
}

/// Reads one entry of `git config --list -z`.
pub(crate) fn list_entry(entry: &str) -> (String, Option<String>) {
    match entry.split_once('\n') {
        Some((key, value)) => (key.to_owned(), Some(value.to_owned())),
        None => (entry.to_owned(), None),
    }
}

fn section_header(text: &str) -> Option<(String, &str)> {
    let end =
        text.find(|character: char| !character.is_ascii_alphanumeric() && character != '-')?;
    let mut section = text[..end].to_ascii_lowercase();
    if section.is_empty() {
        return None;
    }
    let rest = text[end..].trim_start_matches([' ', '\t']);
    if let Some(rest) = rest.strip_prefix(']') {
        return Some((section, rest));
    }
    let quoted = rest.strip_prefix('"')?;
    section.push('.');
    let mut characters = quoted.char_indices();
    while let Some((index, character)) = characters.next() {
        match character {
            '"' => return Some((section, quoted[index + 1..].strip_prefix(']')?)),
            '\n' => return None,
            '\\' => section.push(characters.next().filter(|(_, next)| *next != '\n')?.1),
            _ => section.push(character),
        }
    }
    None
}

fn parse_value(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut quoted = false;
    // Trailing whitespace counts only when something follows it.
    let mut kept = 0;
    let mut characters = text.char_indices();
    while let Some((index, character)) = characters.next() {
        match character {
            '\n' if quoted => return None,
            '\n' => {
                value.truncate(kept);
                return Some((value, &text[index..]));
            }
            ' ' | '\t' if !quoted => {
                if !value.is_empty() {
                    value.push(character);
                }
                continue;
            }
            '#' | ';' if !quoted => {
                value.truncate(kept);
                let end = text[index..].find('\n');
                return Some((value, end.map_or("", |end| &text[index + end..])));
            }
            '"' => quoted = !quoted,
            '\\' => match characters.next()?.1 {
                '\n' => continue,
                't' => value.push('\t'),
                'n' => value.push('\n'),
                escaped @ ('\\' | '"') => value.push(escaped),
                _ => return None,
            },
            _ => value.push(character),
        }
        kept = value.len();
    }
    value.truncate(kept);
    (!quoted).then_some((value, ""))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::git::git_command;

    #[test]
    fn reads_values_like_git() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config");
        let text = concat!(
            "# comment\n[core]\n\trepositoryformatversion = 0\n\tbare\n",
            "[Remote \"Ori\\\"gin\"] URL = https://example.com/a  b.git   ; note\r\n",
            "  fetch = \"+refs/heads/*: x \" tail # note\n",
            "[a-b \"c.d\"]\nKey-1=one\\\n two\\t\\\\three\\\"\nempty =\n",
            "[last]\nx = \" # kept \"",
        );
        fs::write(&path, text).unwrap();
        let output = git_command()
            .args(["config", "--list", "-z", "--file"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected = String::from_utf8(output.stdout).unwrap();
        let expected = expected.split_terminator('\0').map(list_entry);
        assert_eq!(
            parse(text.as_bytes()).unwrap(),
            expected.collect::<Entries>()
        );
    }

    #[test]
    fn leaves_anything_unusual_to_git() {
        for text in [
            "[remote.origin]\nurl = legacy\n",
            "[a]\nkey = \"open\n",
            "[a]\nkey = \\q\n",
            "[a]\nkey junk\n",
            "[a \"b\n",
            "key = 1\n",
            "[a",
            "\u{feff}[a]\n",
        ] {
            assert_eq!(parse(text.as_bytes()), None, "{text:?}");
        }
        assert_eq!(parse(b"[a]\nkey = \xff\n"), None);
    }
}
