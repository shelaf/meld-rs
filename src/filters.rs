// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2011-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/filters.py を Rust へ移植したもの

use fancy_regex::{Regex, escape};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterType {
    Regex,
    Shell,
}

#[derive(Clone, Debug)]
pub struct FilterEntry {
    pub label: String,
    pub active: bool,
    /// 不正なパターンの場合は None
    pub filter: Option<Regex>,
    pub filter_string: String,
}

impl FilterEntry {
    pub fn new(label: &str, active: bool, pattern: &str, filter_type: FilterType) -> Self {
        let filter = compile(pattern, filter_type);
        Self {
            label: label.to_string(),
            active: active && filter.is_some(),
            filter,
            filter_string: pattern.to_string(),
        }
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.filter
            .as_ref()
            .is_some_and(|regex| regex.is_match(text).unwrap_or(false))
    }
}

pub fn compile(pattern: &str, filter_type: FilterType) -> Option<Regex> {
    let regex = match filter_type {
        FilterType::Regex => format!("(?m){pattern}"),
        FilterType::Shell => {
            let patterns: Vec<String> = pattern.split_whitespace().map(shell_to_regex).collect();
            // 空のパターンはすべてに一致するため除外する
            if patterns.is_empty() {
                return None;
            }
            format!("^(?:{})$", patterns.join("|"))
        }
    };
    Regex::new(&regex).ok()
}

fn escape_class(text: &str) -> String {
    // regex crate では文字クラス内の [ & ~ も演算子になりうる
    text.replace('[', r"\[")
        .replace('&', r"\&")
        .replace('~', r"\~")
}

/// fnmatch の書式に加えて {a,b,c} を解釈する
fn shell_to_regex(pattern: &str) -> String {
    let mut regex = String::new();
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\\' => {
                if let Some(next) = rest.chars().next() {
                    regex += &escape(next.encode_utf8(&mut [0; 4]));
                    rest = &rest[next.len_utf8()..];
                }
            }
            '*' => regex += ".*",
            '?' => regex += ".",
            '[' => match rest.split_once(']') {
                Some((class, after)) if !class.is_empty() => {
                    regex += &match (class.strip_prefix('!'), class.strip_prefix('^')) {
                        (Some(class), _) => format!("[^{}]", escape_class(class)),
                        (_, Some(class)) => format!(r"[\^{}]", escape_class(class)),
                        _ => format!("[{}]", escape_class(class)),
                    };
                    rest = after;
                }
                _ => regex += r"\[",
            },
            '{' => match rest.split_once('}') {
                Some((choices, after)) => {
                    let choices: Vec<String> = choices.split(',').map(shell_to_regex).collect();
                    regex += &format!("({})", choices.join("|"));
                    rest = after;
                }
                None => regex += r"\{",
            },
            _ => regex += &escape(c.encode_utf8(&mut [0; 4])),
        }
    }
    regex
}

#[cfg(test)]
mod tests {
    use super::*;

    // シェル形式のパターンでファイル名を判定する
    #[test]
    fn file_filters() {
        for (pattern, filename, expected) in [
            ("*.csv", "foo.csv", true),
            ("*.cvs", "foo.csv", false),
            ("*.csv *.xml", "foo.csv", true),
            ("*.csv *.xml", "foo.xml", true),
            ("*.csv *.xml", "dumbtest", false),
            ("thing*csv", "thingcsv", true),
            ("thing*csv", "thingwhatevercsv", true),
            ("thing*csv", "csvthing", false),
            ("*.{c,h}", "main.h", true),
            ("*.{c,h}", "main.hs", false),
            ("[!a]*", "abc", false),
            ("[!a]*", "bbc", true),
            (r"\*", "*", true),
            (r"\*", "a", false),
        ] {
            let filter = FilterEntry::new("name", true, pattern, FilterType::Shell);
            assert_eq!(filter.is_match(filename), expected, "{pattern} {filename}");
        }
    }

    // 不正な正規表現と空のパターンは無効になる
    #[test]
    fn bad_patterns() {
        for (pattern, filter_type) in [
            ("*.foo*", FilterType::Regex),
            (r"\xfoo", FilterType::Regex),
            (" ", FilterType::Shell),
        ] {
            let filter = FilterEntry::new("name", true, pattern, filter_type);
            assert!(filter.filter.is_none());
            assert!(!filter.active);
        }
    }
}
