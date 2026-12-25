// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/meldapp.py のコマンドライン処理を Rust へ移植したもの

use gettextrs::gettext;

use crate::commit::wrap_lines;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub files: Vec<String>,
    pub labels: Vec<String>,
    pub new_tab: bool,
    pub auto_compare: bool,
    pub output: Option<String>,
    pub auto_merge: bool,
    pub comparison_file: Option<String>,
    pub diffs: Vec<Vec<String>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Open(Options),
    Help,
    Version,
}

const LONG_OPTIONS: [&str; 10] = [
    "--auto-compare",
    "--auto-merge",
    "--comparison-file",
    "--diff",
    "--help",
    "--label",
    "--newtab",
    "--output",
    "--unified",
    "--version",
];

fn is_option(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-')
}

/// 一意に定まる範囲で省略された名前を補う
fn expand_long(name: &str) -> Result<&'static str, String> {
    if let Some(exact) = LONG_OPTIONS.into_iter().find(|option| *option == name) {
        return Ok(exact);
    }
    let matches: Vec<&str> = LONG_OPTIONS
        .into_iter()
        .filter(|option| option.starts_with(name))
        .collect();
    match matches.as_slice() {
        [option] => Ok(option),
        [] => Err(gettext("no such option: %s").replace("%s", name)),
        _ => Err(gettext("ambiguous option: %s (%s?)")
            .replacen("%s", name, 1)
            .replacen("%s", &matches.join(", "), 1)),
    }
}

pub fn parse(args: &[String]) -> Result<Request, String> {
    let mut options = Options::default();
    let mut rest: std::collections::VecDeque<String> = args.iter().cloned().collect();
    while let Some(arg) = rest.pop_front() {
        if arg == "--" {
            options.files.extend(rest);
            break;
        }
        if !is_option(&arg) {
            options.files.push(arg);
            continue;
        }
        // 値は --name=value と -xvalue の形でも指定できる
        let (name, mut inline) = if arg.starts_with("--") {
            let (name, value) = arg
                .split_once('=')
                .map_or((&*arg, None), |(n, v)| (n, Some(v)));
            (expand_long(name)?.to_string(), value.map(str::to_string))
        } else {
            let mut chars = arg.chars().skip(1);
            let name = format!("-{}", chars.next().unwrap_or_default());
            let remainder: String = chars.collect();
            (name, Some(remainder).filter(|text| !text.is_empty()))
        };
        let mut value = || {
            inline
                .take()
                .or_else(|| rest.pop_front())
                .ok_or_else(|| format!("{name} option requires 1 argument"))
        };
        match name.as_str() {
            "-L" | "--label" => options.labels.push(value()?),
            "-o" | "--output" => options.output = Some(value()?),
            "--comparison-file" => options.comparison_file = Some(value()?),
            "--diff" => {
                let count = rest.iter().take_while(|arg| !is_option(arg)).count();
                if !(1..=3).contains(&count) {
                    return Err(gettext("wrong number of arguments supplied to --diff"));
                }
                options.diffs.push(rest.drain(..count).collect());
            }
            "-h" | "--help" if inline.is_none() => return Ok(Request::Help),
            "--version" if inline.is_none() => return Ok(Request::Version),
            "--help" | "--version" => {}
            "-n" | "--newtab" => options.new_tab = true,
            "-a" | "--auto-compare" => options.auto_compare = true,
            "--auto-merge" => options.auto_merge = true,
            // 互換性のために受け付け、無視する
            "-u" | "--unified" => {}
            _ => return Err(gettext("no such option: %s").replace("%s", &name)),
        }
        if inline.is_some() && arg.starts_with("--") {
            return Err(gettext("%s option does not take a value").replace("%s", &name));
        }
        // 引数のない1文字のオプションは、-na のように連結できる
        if let Some(remainder) = inline {
            rest.push_front(format!("-{remainder}"));
        }
    }

    if options.files.len() > 3 {
        return Err(gettext("too many arguments (wanted 0-3, got %d)")
            .replace("%d", &options.files.len().to_string()));
    }
    if options.auto_merge && options.files.len() < 3 {
        return Err(gettext("can’t auto-merge less than 3 files"));
    }
    Ok(Request::Open(options))
}

pub fn usage() -> String {
    let (file, folder) = (gettext("file"), gettext("folder"));
    let rows = [
        (String::new(), gettext("Start with an empty window")),
        (
            format!("<{file}|{folder}>"),
            gettext("Start a version control comparison"),
        ),
        (
            format!("<{file}> <{file}> [<{file}>]"),
            gettext("Start a 2- or 3-way file comparison"),
        ),
        (
            format!("<{folder}> <{folder}> [<{folder}>]"),
            gettext("Start a 2- or 3-way folder comparison"),
        ),
    ];
    let width = rows
        .iter()
        .map(|(args, _)| args.chars().count())
        .max()
        .unwrap_or(0);
    let mut text = String::from("Usage: \n");
    for (args, description) in rows {
        text += &format!("  meld {args:width$} {description}\n");
    }
    text.push('\n');
    text + gettext(
        "\n\nFor file comparisons, the special argument @blank may be used instead of\na <file> \
         argument to create a blank pane.",
    )
    // 直前の行の末尾で改行している
    .trim_start_matches("\n\n")
        + "\n"
}

/// columns は端末の幅
pub fn help(columns: usize) -> String {
    let options = [
        (
            "--version",
            gettext("show program's version number and exit"),
        ),
        ("-h, --help", gettext("show this help message and exit")),
        (
            "-L LABEL, --label=LABEL",
            gettext("Set label to use instead of file name"),
        ),
        (
            "-n, --newtab",
            gettext("Open a new tab in an already running instance"),
        ),
        (
            "-a, --auto-compare",
            gettext("Automatically compare all differing files on startup"),
        ),
        ("-u, --unified", gettext("Ignored for compatibility")),
        (
            "-o OUTFILE, --output=OUTFILE",
            gettext("Set the target file for saving a merge result"),
        ),
        ("--auto-merge", gettext("Automatically merge files")),
        (
            "--comparison-file=COMPARISON_FILE",
            gettext("Load a saved comparison from a Meld comparison file"),
        ),
        (
            "--diff",
            gettext("Create a diff tab for the supplied files or folders"),
        ),
    ];
    let mut text = format!(
        "{}\n{}\n\n{}\n",
        usage(),
        wrap_lines(
            &gettext("Meld is a file and directory comparison tool."),
            columns
        )
        .join("\n"),
        gettext("Options:"),
    );
    const INDENT: usize = 24;
    let width = columns.saturating_sub(INDENT).max(11);
    for (name, description) in options {
        // 長い名前の場合は、説明を次の行から始める
        let mut name = format!("  {name}");
        if name.len() + 2 > INDENT {
            text += &format!("{name}\n");
            name.clear();
        }
        for line in wrap_lines(&description, width) {
            text += &format!("{name:INDENT$}{line}\n");
            name.clear();
        }
    }
    text + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &str) -> Result<Options, String> {
        let args: Vec<String> = args.split_whitespace().map(str::to_string).collect();
        match parse(&args)? {
            Request::Open(options) => Ok(options),
            request => panic!("{request:?}"),
        }
    }

    // 値の指定方法、短縮形の連結、名前の省略を受け付ける
    #[test]
    fn option_forms() {
        let options = parse_args("-na -L one -Ltwo --label=three --out=x a b").unwrap();
        assert_eq!(options.labels, ["one", "two", "three"]);
        assert_eq!(options.output.as_deref(), Some("x"));
        assert!(options.new_tab && options.auto_compare);
        assert_eq!(options.files, ["a", "b"]);
        assert_eq!(parse_args("-- -a").unwrap().files, ["-a"]);
        assert_eq!(parse_args("-").unwrap().files, ["-"]);
    }

    #[test]
    fn multiple_diffs() {
        let options = parse_args("a b --diff c d e --diff f -n").unwrap();
        assert_eq!(options.files, ["a", "b"]);
        assert_eq!(options.diffs, [vec!["c", "d", "e"], vec!["f"]]);
        assert!(options.new_tab);
    }

    #[test]
    fn errors() {
        for args in [
            "a b c d",
            "--auto-merge a b",
            "--diff",
            "--diff a b c d",
            "--auto",
            "-x",
            "-L",
            "--newtab=x",
            "--diff=x a",
            "--help=x",
        ] {
            assert!(parse_args(args).is_err(), "{args}");
        }
    }
}
