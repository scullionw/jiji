//! Revset completion. Build one sorted, immutable index per picker open.
//! Queries are prefix searches on strings, without a repository read.
use std::ops::Range;

use jj_lib::revset::{format_remote_symbol, format_symbol, RevsetAliasesMap};
use jj_lib::view::View;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    pub detail: String,
    pub replace: Range<usize>,
    pub text: String,
    pub caret: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Candidate {
    key: String,
    label: String,
    text: String,
    detail: String,
    arguments: bool,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct RevsetIndex {
    entries: Vec<Candidate>,
    pub configured: Option<String>,
}

// jj-lib's function map is private. Keep the two groups in sync with
// RevsetExtensions::new() when updating jj-lib. For optional arguments
// prefer a complete zero-argument query that can be run directly.
const OPTIONAL: &str = "none all working_copies visible_heads root bookmarks remote_bookmarks \
    tracked_remote_bookmarks untracked_remote_bookmarks tags remote_tags tracked_remote_tags \
    untracked_remote_tags merges forks signed mine empty conflicts divergent";
const REQUIRED: &str = "parents children ancestors descendants first_parent first_ancestors \
    connected reachable heads roots change_id commit_id latest fork_point merge_point bisect \
    exactly description subject author author_name author_email author_date committer committer_name \
    committer_email committer_date files diff_lines diff_lines_added diff_lines_removed diff_contains \
    present at_operation coalesce";

impl RevsetIndex {
    pub fn builtins() -> Self {
        let mut index = Self::default();
        for (names, arguments) in [(OPTIONAL, false), (REQUIRED, true)] {
            for name in names.split_whitespace() {
                index.function(name, "function", arguments);
            }
        }
        index.sort();
        index
    }

    pub(crate) fn new(view: &View, aliases: RevsetAliasesMap, configured: Option<String>) -> Self {
        let mut index = Self::builtins();
        index.configured = configured;
        for name in aliases.symbol_names() {
            index.reference(name, name.to_owned(), "alias");
        }
        for name in aliases.function_names() {
            let parameters =
                (0..=32).find_map(|n| aliases.get_function(name, n).map(|(_, args, _, _)| args));
            let detail = match parameters {
                Some([first, rest @ ..]) => format!(
                    "alias · {}",
                    std::iter::once(first)
                        .chain(rest)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                _ => "alias".into(),
            };
            index.function(name, &detail, !matches!(parameters, Some([])));
        }
        for (name, target) in view.local_bookmarks() {
            if target.is_present() {
                index.reference(name.as_str(), format_symbol(name.as_str()), "bookmark");
            }
        }
        for (symbol, target) in view.all_remote_bookmarks() {
            if target.target.is_present() {
                let (name, remote) = (symbol.name.as_str(), symbol.remote.as_str());
                index.reference(
                    &format!("{name}@{remote}"),
                    format_remote_symbol(name, remote),
                    "remote",
                );
            }
        }
        for (name, target) in view.local_tags() {
            if target.is_present() {
                // Disambiguate a tag and a bookmark with the same spelling.
                index.reference(
                    name.as_str(),
                    format!("tags(exact:{})", format_symbol(name.as_str())),
                    "tag",
                );
            }
        }
        for (symbol, target) in view.all_remote_tags() {
            if target.target.is_present() {
                let (name, remote) = (symbol.name.as_str(), symbol.remote.as_str());
                index.reference(
                    &format!("{name}@{remote}"),
                    format!(
                        "remote_tags(exact:{}, exact:{})",
                        format_symbol(name),
                        format_symbol(remote)
                    ),
                    "remote tag",
                );
            }
        }
        for name in view.wc_commit_ids().keys() {
            let name = name.as_str();
            index.reference(
                &format!("{name}@"),
                format!("{}@", format_symbol(name)),
                "workspace",
            );
        }
        index.sort();
        index
    }

    fn function(&mut self, name: &str, detail: &str, arguments: bool) {
        self.entries.push(Candidate {
            key: name.to_lowercase(),
            label: format!("{name}({})", if arguments { "…" } else { "" }),
            text: format!("{name}()"),
            detail: detail.to_owned(),
            arguments,
        });
    }

    fn reference(&mut self, name: &str, text: String, kind: &str) {
        self.entries.push(Candidate {
            key: name.to_lowercase(),
            label: name.to_owned(),
            text,
            detail: kind.to_owned(),
            arguments: false,
        });
    }

    fn sort(&mut self) {
        self.entries.sort_unstable_by(|a, b| {
            (&a.key, &a.detail, &a.label).cmp(&(&b.key, &b.detail, &b.label))
        });
        self.entries
            .dedup_by(|a, b| a.key == b.key && a.text == b.text);
    }

    pub fn complete(&self, text: &str, caret: usize, limit: usize) -> Vec<Completion> {
        let Some(range) = token(text, caret) else {
            return vec![];
        };
        let prefix = text[range.start..caret].to_lowercase();
        let start = self.entries.partition_point(|e| e.key < prefix);
        let existing_args = text[range.end..].starts_with('(');
        self.entries[start..]
            .iter()
            .take_while(|e| e.key.starts_with(&prefix))
            .filter_map(|e| {
                let insert = if existing_args {
                    e.text.strip_suffix("()")?
                } else {
                    &e.text
                };
                if insert == &text[range.clone()] {
                    return None;
                }
                Some(Completion {
                    label: e.label.clone(),
                    detail: e.detail.clone(),
                    replace: range.clone(),
                    text: insert.to_owned(),
                    caret: range.start + insert.len() - usize::from(e.arguments && !existing_args),
                })
            })
            .take(limit)
            .collect()
    }
}

// Stay out of quoted string arguments. In a range like "main..foo",
// replace just the symbol under the caret, preserving the operator.
fn token(text: &str, caret: usize) -> Option<Range<usize>> {
    let before = text.get(..caret)?;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    let delimiter = |c: char| c.is_whitespace() || "()|&~:,=+^!\"'".contains(c);
    for (offset, ch) in before.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                escaped = true;
            } else if ch == q {
                quote = None;
                start = offset + ch.len_utf8();
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if delimiter(ch) {
            start = offset + ch.len_utf8();
        }
    }
    if quote.is_some() {
        return None;
    }
    if let Some(pos) = before[start..].rfind("..") {
        start += pos + 2;
    }
    if start == caret {
        return None;
    }
    let rest = &text[caret..];
    let mut end = caret
        + rest
            .find(delimiter)
            .unwrap_or(rest.len())
            .min(rest.find("..").unwrap_or(rest.len()));
    while end > caret && text.as_bytes()[end - 1] == b'-' {
        end -= 1;
    }
    Some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_respects_quoted_text_suffixes_and_caret_inside_function() {
        let index = RevsetIndex::builtins();
        let complete = |s: &str, n: usize| index.complete(s, n, 5);
        let s = "α..anc & mine()";
        let item = &complete(s, "α..anc".len())[0];
        let mut out = s.to_owned();
        out.replace_range(item.replace.clone(), &item.text);
        assert_eq!(out, "α..ancestors() & mine()");
        assert_eq!(&out[item.caret..], ") & mine()");
        assert_eq!(complete("parxx(@)", 3)[0].text, "parents");
        assert!(complete("description(\"anc", 16).is_empty());
        assert!(complete("'mine", 5).is_empty());
        assert!(complete("é", 1).is_empty());
        assert_eq!(complete("(@ | MI", 7)[0].text, "mine()");
    }
}
