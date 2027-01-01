//! `docling-rs completions bash|zsh|fish|powershell` (#1692): a completion
//! script for the shell, on stdout.
//!
//! The argument parser is hand-written, so there is no flag table to generate
//! from — but there is the `--help` text, which a user reads and which has to
//! be complete anyway. The scripts are generated from it: a flag documented
//! there completes, with its values where the help spells them (`a|b|c`). The
//! tests hold the other direction, that the parser takes no flag the help
//! leaves out.

use std::fmt::Write as _;
use std::process::ExitCode;

const USAGE: &str = "usage: docling-rs completions bash|zsh|fish|powershell";

const HELP: &str = "\
Print a shell completion script for docling-rs: its flags, their values, the
subcommands, and files for everything else.

  bash        echo 'source <(docling-rs completions bash)' >> ~/.bashrc
              (macOS's bash 3.2: eval \"$(docling-rs completions bash)\")
  zsh         echo 'source <(docling-rs completions zsh)' >> ~/.zshrc
              (after compinit)
  fish        docling-rs completions fish > ~/.config/fish/completions/docling-rs.fish
  powershell  docling-rs completions powershell | Out-String | Invoke-Expression
              (in $PROFILE)";

const SHELLS: [&str; 4] = ["bash", "zsh", "fish", "powershell"];

/// What a flag takes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    /// Nothing: a switch.
    None,
    /// One of these (or something free the help names beside them).
    OneOf(Vec<String>),
    /// A file or a directory.
    Path,
    Dir,
    /// A number, a name, a pattern: nothing to offer.
    Free,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Flag {
    /// With its dashes: `--to`, `-h`, `--text-layer-only=auto`.
    name: String,
    value: Value,
    about: String,
}

/// A subcommand, or — with an empty name — the converter itself.
struct Command {
    name: &'static str,
    about: &'static str,
    flags: Vec<Flag>,
    /// What its positional argument is, where it is not a file.
    words: Vec<String>,
}

pub fn run(args: Vec<String>) -> ExitCode {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.iter().any(|a| matches!(*a, "--help" | "-h")) {
        println!("{USAGE}\n\n{HELP}");
        return ExitCode::SUCCESS;
    }
    let commands = commands();
    let script = match args[..] {
        ["bash"] => bash(&commands),
        ["zsh"] => zsh(&commands),
        ["fish"] => fish(&commands),
        ["powershell"] => powershell(&commands),
        [] => return usage("completions needs a shell"),
        [other] => return usage(&format!("no completions for '{other}'")),
        _ => return usage("completions takes one shell"),
    };
    crate::print_report(&script);
    ExitCode::SUCCESS
}

fn usage(err: &str) -> ExitCode {
    eprintln!("error: {err}");
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// The converter and the subcommands this binary has.
fn commands() -> Vec<Command> {
    let mut commands = vec![Command {
        name: "",
        about: "",
        flags: help_flags(crate::HELP),
        words: Vec::new(),
    }];
    #[cfg(feature = "serve")]
    commands.push(Command {
        name: "serve",
        about: "run the HTTP conversion API",
        flags: usage_flags(crate::SERVE_USAGE),
        words: Vec::new(),
    });
    #[cfg(feature = "mcp")]
    commands.push(Command {
        name: "mcp",
        about: "run the Model Context Protocol server",
        flags: help_flags(&docling_cli::mcp::help(&docling_cli::mcp::Launcher::CLI)),
        words: Vec::new(),
    });
    commands.push(Command {
        name: "doctor",
        about: "show what this installation has and what is missing",
        flags: help_flags(crate::doctor::HELP),
        words: Vec::new(),
    });
    commands.push(Command {
        name: "completions",
        about: "print a shell completion script",
        flags: Vec::new(),
        words: SHELLS.iter().map(|s| s.to_string()).collect(),
    });
    commands
}

/// The flags of a help text: an entry is a line indented by two spaces that
/// starts with a dash, `--flag VALUE  description`, several flags separated by
/// ` | ` or `, `; deeper lines continue the description.
fn help_flags(help: &str) -> Vec<Flag> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut open = false;
    for line in help.lines() {
        if line.starts_with("  -") {
            let line = line.trim();
            let (head, about) = line.split_once("  ").unwrap_or((line, ""));
            match entries.last_mut() {
                // `--a X | --b Y |` goes on in the next line.
                Some((last, _)) if last.ends_with(" |") => {
                    *last = format!("{last} {head}");
                }
                _ => entries.push((head.to_string(), about.trim().to_string())),
            }
            open = true;
        } else if open && line.starts_with("      ") {
            let about = &mut entries.last_mut().expect("an open entry").1;
            if !about.is_empty() {
                about.push(' ');
            }
            about.push_str(line.trim());
        } else {
            open = false;
        }
    }
    entries
        .iter()
        .flat_map(|(head, about)| flags_of(head, &first_phrase(about)))
        .collect()
}

/// The flags of a one-line synopsis: `[--a X] [--b | --c]`.
#[cfg(feature = "serve")]
fn usage_flags(usage: &str) -> Vec<Flag> {
    usage
        .split('[')
        .skip(1)
        .filter_map(|group| group.split_once(']'))
        .flat_map(|(group, _)| flags_of(group, ""))
        .collect()
}

fn flags_of(head: &str, about: &str) -> Vec<Flag> {
    head.replace(", -", " | -")
        .split(" | ")
        .map(|flag| {
            let (name, value) = flag.trim().split_once(' ').unwrap_or((flag.trim(), ""));
            Flag {
                name: name.to_string(),
                value: value_of(value.trim()),
                about: about.to_string(),
            }
        })
        .collect()
}

/// What the placeholder after a flag offers: its lowercase alternatives
/// (`auto|legacy|F` has two), else what its name says.
fn value_of(placeholder: &str) -> Value {
    let words: Vec<String> = placeholder
        .split('|')
        .filter(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .map(str::to_string)
        .collect();
    match placeholder {
        "" => Value::None,
        _ if !words.is_empty() => Value::OneOf(words),
        "FORMAT" => Value::OneOf(crate::input_format_list()),
        "PRESET" => Value::OneOf(docling::ASR_PRESETS.iter().map(|p| p.to_string()).collect()),
        "DIR" => Value::Dir,
        _ if placeholder.split('|').any(|w| w == "PATH" || w == "DIR") => Value::Path,
        _ => Value::Free,
    }
}

/// The start of a description, as short as a completion menu shows it.
fn first_phrase(about: &str) -> String {
    let end = ["; ", ". ", " ("]
        .iter()
        .filter_map(|stop| about.find(stop))
        .filter(|&at| at > 0)
        .min()
        .unwrap_or(about.len());
    let phrase = about.get(..end).unwrap_or(about).trim_end_matches('.');
    if phrase.chars().count() <= 72 {
        return phrase.to_string();
    }
    let mut short = String::new();
    for word in phrase.split(' ') {
        if short.chars().count() + word.chars().count() > 70 {
            break;
        }
        short.push_str(word);
        short.push(' ');
    }
    format!("{}…", short.trim_end_matches([' ', ',']))
}

/// `'…'` for a POSIX shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn subcommands(commands: &[Command]) -> impl Iterator<Item = &Command> {
    commands.iter().filter(|c| !c.name.is_empty())
}

/// Works in bash 3.2 (macOS) too: no associative arrays, no `mapfile`, and
/// `compopt` only where there is one.
fn bash(commands: &[Command]) -> String {
    let mut out = String::from(
        "\
# bash completion for docling-rs, from `docling-rs completions bash`.

_docling_rs_reply() {
    # $1: the candidates, one per line.
    local IFS=$'\\n'
    COMPREPLY=($(compgen -W \"$1\" -- \"$cur\"))
}

_docling_rs() {
    local cur=\"${COMP_WORDS[COMP_CWORD]}\" prev=\"${COMP_WORDS[COMP_CWORD-1]}\"
    local command=\"\" flags=\"\"
    COMPREPLY=()
    if [ \"$COMP_CWORD\" -gt 1 ]; then command=\"${COMP_WORDS[1]}\"; fi
    case \"$command\" in
",
    );
    // The converter is the `*)` arm, so it comes last.
    for c in subcommands(commands).chain(commands.iter().filter(|c| c.name.is_empty())) {
        let pattern = if c.name.is_empty() { "*" } else { c.name };
        let _ = writeln!(out, "    {pattern})");
        if !c.words.is_empty() {
            let _ = writeln!(
                out,
                "        _docling_rs_reply {}\n        return\n        ;;",
                quote(&c.words.join("\n"))
            );
            continue;
        }
        let _ = writeln!(out, "        case \"$prev\" in");
        for f in &c.flags {
            let action = match &f.value {
                Value::None => continue,
                Value::OneOf(words) => {
                    format!("_docling_rs_reply {}", quote(&words.join("\n")))
                }
                // Nothing in COMPREPLY: readline completes a file name.
                Value::Path => ":".to_string(),
                Value::Dir => "compopt -o filenames 2>/dev/null; local IFS=$'\\n'; \
                               COMPREPLY=($(compgen -d -- \"$cur\"))"
                    .to_string(),
                Value::Free => "compopt +o default 2>/dev/null".to_string(),
            };
            let _ = writeln!(out, "        {}) {action}; return ;;", f.name);
        }
        let _ = writeln!(out, "        esac");
        let names: Vec<&str> = c.flags.iter().map(|f| f.name.as_str()).collect();
        let _ = writeln!(
            out,
            "        flags={}\n        ;;",
            quote(&names.join("\n"))
        );
    }
    let names: Vec<&str> = subcommands(commands).map(|c| c.name).collect();
    let _ = write!(
        out,
        "\
    esac
    case \"$cur\" in
    -*) _docling_rs_reply \"$flags\" ;;
    *)
        # A file name is readline's to complete; the first word may also be a
        # subcommand.
        if [ \"$COMP_CWORD\" -eq 1 ]; then
            compopt -o filenames 2>/dev/null
            local IFS=$'\\n'
            COMPREPLY=($(compgen -W {} -- \"$cur\") $(compgen -f -- \"$cur\"))
        fi
        ;;
    esac
}}

complete -o default -F _docling_rs docling-rs
",
        quote(&names.join("\n"))
    );
    out
}

/// `[` `]` `:` and `\` mean something inside an `_arguments` spec.
fn zsh_text(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if matches!(c, '[' | ']' | ':' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn zsh(commands: &[Command]) -> String {
    let mut out = String::from(
        "\
#compdef docling-rs
# zsh completion for docling-rs, from `docling-rs completions zsh`.

_docling_rs_first() {
    local -a subcommands
    subcommands=(
",
    );
    for c in subcommands(commands) {
        let _ = writeln!(
            out,
            "        {}",
            quote(&format!("{}:{}", c.name, zsh_text(c.about)))
        );
    }
    out.push_str(
        "    )
    _describe -t commands 'command' subcommands
    _files
}

_docling_rs() {
    local command=''
    if (( CURRENT > 2 )); then command=$words[2]; fi
    case \"$command\" in
",
    );
    for c in subcommands(commands).chain(commands.iter().filter(|c| c.name.is_empty())) {
        if c.name.is_empty() {
            let _ = writeln!(out, "    *)\n        _arguments \\");
        } else {
            let _ = writeln!(
                out,
                "    {})\n        shift words\n        (( CURRENT-- ))\n        _arguments \\",
                c.name
            );
        }
        for f in &c.flags {
            let about = zsh_text(&f.about);
            let spec = match &f.value {
                // `--flag=value`, one word.
                Value::None if f.name.contains('=') => {
                    let (name, value) = f.name.split_once('=').expect("checked");
                    format!("{name}=-[{about}]:value:({value})")
                }
                Value::None => format!("{}[{about}]", f.name),
                Value::OneOf(words) => format!("{}[{about}]:value:({})", f.name, words.join(" ")),
                Value::Path => format!("{}[{about}]:path:_files", f.name),
                Value::Dir => format!("{}[{about}]:directory:_files -/", f.name),
                Value::Free => format!("{}[{about}]:value: ", f.name),
            };
            let _ = writeln!(out, "            {} \\", quote(&format!("*{spec}")));
        }
        if !c.words.is_empty() {
            let _ = writeln!(out, "            '1:shell:({})'", c.words.join(" "));
        } else if c.name.is_empty() {
            out.push_str("            '1: :_docling_rs_first' \\\n            '*:file:_files'\n");
        } else {
            out.push_str("            && return\n");
        }
        out.push_str("        ;;\n");
    }
    out.push_str(
        "    esac
}

# Autoloaded from $fpath, the file's body is the function; sourced, it
# registers it.
if [ \"$funcstack[1]\" = _docling_rs ]; then
    _docling_rs \"$@\"
else
    compdef _docling_rs docling-rs
fi
",
    );
    out
}

/// fish escapes only `\` and `'` inside single quotes.
fn fish_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', r"\\").replace('\'', r"\'"))
}

fn fish(commands: &[Command]) -> String {
    let names: Vec<&str> = subcommands(commands).map(|c| c.name).collect();
    let mut out = String::from(
        "# fish completion for docling-rs, from `docling-rs completions fish`.\n\n\
         complete -c docling-rs -e\n",
    );
    for c in subcommands(commands) {
        let _ = writeln!(
            out,
            "complete -c docling-rs -n __fish_is_first_arg -a {} -d {}",
            c.name,
            fish_quote(c.about)
        );
    }
    for c in commands {
        out.push('\n');
        let when = if c.name.is_empty() {
            format!("not __fish_seen_subcommand_from {}", names.join(" "))
        } else {
            format!("__fish_seen_subcommand_from {}", c.name)
        };
        // A candidate that is no option, so fish would offer it before a dash.
        let after_dash = fish_quote(&format!(
            "{when}; and string match -q -- '-*' (commandline -ct)"
        ));
        let when = fish_quote(&when);
        if !c.words.is_empty() {
            let _ = writeln!(
                out,
                "complete -c docling-rs -n {when} -f -a {}",
                fish_quote(&c.words.join(" "))
            );
        }
        for f in &c.flags {
            let when = if f.name.contains('=') {
                &after_dash
            } else {
                &when
            };
            let mut line = format!("complete -c docling-rs -n {when}");
            match (f.name.strip_prefix("--"), f.name.strip_prefix('-')) {
                // `--flag=value`, one word.
                (Some(_), _) if f.name.contains('=') => {
                    let _ = write!(line, " -a {}", fish_quote(&f.name));
                }
                (Some(long), _) => {
                    let _ = write!(line, " -l {long}");
                }
                (None, Some(short)) => {
                    let _ = write!(line, " -s {short}");
                }
                (None, None) => continue,
            }
            line.push_str(&match &f.value {
                Value::None => String::new(),
                Value::OneOf(words) => format!(" -x -a {}", fish_quote(&words.join(" "))),
                Value::Path => " -r -F".to_string(),
                Value::Dir => " -x -a '(__fish_complete_directories)'".to_string(),
                Value::Free => " -x".to_string(),
            });
            if !f.about.is_empty() {
                let _ = write!(line, " -d {}", fish_quote(&f.about));
            }
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A flag's values are its third field: the words, or `*` for a free value
/// or a path — the completer then returns nothing, and PowerShell completes a
/// file name.
fn powershell(commands: &[Command]) -> String {
    let mut out = String::from(
        "\
# PowerShell completion for docling-rs, from `docling-rs completions powershell`.

Register-ArgumentCompleter -Native -CommandName 'docling-rs', 'docling-rs.exe' -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    $commands = @(
",
    );
    for c in subcommands(commands) {
        let _ = writeln!(
            out,
            "        ,@({}, {})",
            ps_quote(c.name),
            ps_quote(c.about)
        );
    }
    out.push_str("    )\n    $flags = @{\n");
    for c in commands {
        let _ = writeln!(out, "        {} = @(", ps_quote(c.name));
        for f in &c.flags {
            let values = match &f.value {
                Value::None => String::new(),
                Value::OneOf(words) => words.join(" "),
                Value::Path | Value::Dir | Value::Free => "*".to_string(),
            };
            let _ = writeln!(
                out,
                "            ,@({}, {}, {})",
                ps_quote(&f.name),
                ps_quote(&f.about),
                ps_quote(&values)
            );
        }
        out.push_str("        )\n");
    }
    let shells: Vec<String> = SHELLS.iter().map(|s| ps_quote(s)).collect();
    let _ = write!(
        out,
        "\
    }}

    function Result($text, $about) {{
        if (-not $about) {{ $about = $text }}
        [System.Management.Automation.CompletionResult]::new($text, $text, 'ParameterValue', $about)
    }}

    # The words before the one being completed.
    $before = @($commandAst.CommandElements |
        Where-Object {{ $_.Extent.EndOffset -lt $cursorPosition }} |
        ForEach-Object {{ $_.ToString() }})
    $command = ''
    if ($before.Count -gt 1 -and $flags.ContainsKey($before[1])) {{ $command = $before[1] }}

    if ($command -eq 'completions') {{
        {} | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{ Result $_ '' }}
        return
    }}
    $previous = $flags[$command] | Where-Object {{ $_[0] -ceq $before[-1] }} | Select-Object -First 1
    if ($previous -and $previous[2]) {{
        $previous[2] -split ' ' |
            Where-Object {{ $_ -ne '*' -and $_ -like \"$wordToComplete*\" }} |
            ForEach-Object {{ Result $_ '' }}
        return
    }}
    if ($wordToComplete -like '-*') {{
        $flags[$command] |
            Where-Object {{ $_[0] -like \"$wordToComplete*\" }} |
            ForEach-Object {{ Result $_[0] $_[1] }}
        return
    }}
    if ($before.Count -eq 1) {{
        $commands |
            Where-Object {{ $_[0] -like \"$wordToComplete*\" }} |
            ForEach-Object {{ Result $_[0] $_[1] }}
        [System.Management.Automation.CompletionCompleters]::CompleteFilename($wordToComplete)
    }}
}}
",
        shells.join(", ")
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag<'a>(flags: &'a [Flag], name: &str) -> &'a Flag {
        flags
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn one_of(words: &[&str]) -> Value {
        Value::OneOf(words.iter().map(|w| w.to_string()).collect())
    }

    #[test]
    fn the_help_text_reads_into_flags() {
        let flags = help_flags(crate::HELP);
        assert_eq!(flag(&flags, "--strict").value, Value::None);
        assert_eq!(flag(&flags, "-h").value, Value::None);
        assert_eq!(flag(&flags, "--help").about, "print this help");
        assert_eq!(
            flag(&flags, "--ocr-engine").value,
            one_of(&["ppocr", "tesseract"])
        );
        // The free alternative is left out.
        assert_eq!(flag(&flags, "--video-frames").value, one_of(&["all"]));
        assert_eq!(
            flag(&flags, "--pdf-word-gap").value,
            one_of(&["adaptive", "legacy"])
        );
        assert_eq!(flag(&flags, "--jobs").value, Value::Free);
        assert_eq!(flag(&flags, "--output").value, Value::Dir);
        assert_eq!(flag(&flags, "--input").value, Value::Path);
        assert_eq!(flag(&flags, "--ebcdic-layout").value, Value::Path);
        // Several flags in one entry, over two lines.
        assert_eq!(
            flag(&flags, "--picture-description-model").value,
            Value::Free
        );
        assert_eq!(
            flag(&flags, "--picture-description-api-key").value,
            Value::Free
        );
        let Value::OneOf(formats) = &flag(&flags, "--from").value else {
            panic!("--from lists the input formats");
        };
        assert!(formats.iter().any(|f| f == "docx"));
        let Value::OneOf(to) = &flag(&flags, "--to").value else {
            panic!("--to lists the output formats");
        };
        let known: Vec<String> = docling::OUTPUT_FORMATS
            .iter()
            .map(|f| f.to_string())
            .collect();
        assert_eq!(to, &known);
    }

    /// Every flag the parser takes is in `--help`, and so completes — but for
    /// the other spellings of a flag and the benchmark harness's.
    #[test]
    fn the_help_text_has_every_flag_the_parser_takes() {
        const OTHER_SPELLINGS: [&str; 6] = [
            "--bench-warm",
            "--image-export-mode",
            "--no-tables",
            "--page-range",
            "--pdf-password",
            "--skip-ocr",
        ];
        let source = include_str!("main.rs");
        let (_, parser) = source
            .split_once("while let Some(arg) = args.next()")
            .unwrap();
        let (parser, _) = parser
            .split_once("unknown flag")
            .expect("the catch-all arm");
        let documented = help_flags(crate::HELP);
        let mut seen = 0;
        // `\n            "--flag"` opens an arm of the `match`.
        for arm in parser.split("\n            \"").skip(1) {
            let (names, body) = arm.split_once("=>").expect("an arm");
            let takes_value = body.contains("args.next()") || body.contains("args\n");
            for name in names.split('|') {
                let name = name.trim().trim_matches('"');
                if !name.starts_with("--") || OTHER_SPELLINGS.contains(&name) {
                    continue;
                }
                seen += 1;
                let Some(flag) = documented.iter().find(|f| f.name == name) else {
                    panic!("{name} is missing from --help");
                };
                assert_eq!(
                    flag.value != Value::None,
                    takes_value,
                    "{name}: its value in --help and in the parser"
                );
            }
        }
        assert!(seen > 100, "the parser's arms were read ({seen})");
    }

    #[test]
    fn a_description_is_cut_to_its_first_phrase() {
        assert_eq!(first_phrase("batch workers (default 1)"), "batch workers");
        assert_eq!(first_phrase("print this help"), "print this help");
        let long = first_phrase(&"word ".repeat(40));
        assert!(long.ends_with('…') && long.chars().count() <= 72, "{long}");
    }
}
