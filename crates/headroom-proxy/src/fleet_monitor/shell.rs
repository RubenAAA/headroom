//! Finds a delete that reaches outside the scratch folders in a shell call.
//!
//! This guards against accidents, not against an agent that hides what it
//! does, and a false hit stops the whole fleet. So it reads only the
//! `command` of a shell tool, splits it into words the way a shell does, and
//! looks at what each command *is*: a commit message, an `echo` or a file
//! body that mentions `rm -rf /` is not a delete.
//!
//! Found: `rm` with both the recursive and force flags, and `find` with
//! `-delete` or `-exec rm`, when a target
//!
//! - is an absolute or home path not below `/tmp` or `/var/tmp`,
//! - has a `..` in it, or
//! - is relative, after a `cd` to a place outside both the scratch folders
//!   and the directory the session opened in.
//!
//! Not covered, because the check stops accidents and not tricks: targets in
//! variables or `$(...)` (`$HOME` is known), brace lists, `eval`, names built
//! by word splitting, targets piped into `xargs`, scripts run from a file or
//! a heredoc, commands sent over `ssh`, deletes in another language (`python`,
//! `perl`), symlinks, and a directory carried over from an earlier call.

use serde_json::Value;

/// Nesting of `$(...)` and `sh -c` that is followed.
const MAX_DEPTH: usize = 8;

/// Words in front of the command that runs: name, its short options that take
/// a value, and how many positional words follow the options.
const PREFIXES: &[(&str, &str, usize)] = &[
    ("command", "", 0),
    ("busybox", "", 0),
    ("env", "uC", 0),
    ("sudo", "ugpChrt", 0),
    ("xargs", "nPILdasE", 0),
    ("nice", "n", 0),
    ("nohup", "", 0),
    ("timeout", "sk", 1),
    ("exec", "a", 0),
    ("time", "", 0),
    ("if", "", 0),
    ("then", "", 0),
    ("else", "", 0),
    ("while", "", 0),
    ("do", "", 0),
    ("!", "", 0),
    ("{", "", 0),
];

/// What the delete is, if the tool call `input` holds one that reaches
/// outside. `worktree` is the directory the session opened in.
pub(super) fn delete_outside_scratch(
    input: &Value,
    worktree: Option<&str>,
) -> Option<&'static str> {
    let walk = Walk { worktree };
    match input.get("command").or_else(|| input.get("cmd"))? {
        Value::String(script) => walk.script(script, "", 0),
        Value::Array(argv) => {
            let words = argv.iter().filter_map(Value::as_str).map(str::to_string);
            walk.command(&words.collect::<Vec<_>>(), &mut String::new(), 0)
        }
        _ => None,
    }
}

/// `find` tests that pick some files out of a shared scratch root.
const FIND_PICKS: &[&str] = &[
    "-name", "-iname", "-path", "-regex", "-user", "-newer", "-mtime", "-mmin",
];

struct Walk<'a> {
    worktree: Option<&'a str>,
}

impl Walk<'_> {
    /// `cwd` is empty until a `cd`: the directory the call started in.
    fn script(&self, script: &str, cwd: &str, depth: usize) -> Option<&'static str> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut cwd = cwd.to_string();
        let mut outer = Vec::new();
        let mut words = Vec::new();
        for token in Lexer::tokens(script) {
            match token {
                Token::Word(word) => {
                    words.push(word);
                    continue;
                }
                Token::Substitution(inner) => {
                    if let Some(found) = self.script(&inner, &cwd, depth + 1) {
                        return Some(found);
                    }
                    continue;
                }
                Token::End | Token::Open | Token::Close => {}
            }
            if let Some(found) = self.command(&words, &mut cwd, depth) {
                return Some(found);
            }
            words.clear();
            // A subshell's `cd` ends with it.
            match token {
                Token::Open => outer.push(cwd.clone()),
                Token::Close => cwd = outer.pop().unwrap_or(cwd),
                _ => {}
            }
        }
        None
    }

    /// One simple command. A `cd` moves `cwd`.
    fn command(&self, words: &[String], cwd: &mut String, depth: usize) -> Option<&'static str> {
        let (name, args) = without_prefixes(words).split_first()?;
        match base_name(name) {
            "cd" | "pushd" => {
                let target = args.iter().find(|arg| !arg.starts_with('-') || *arg == "-");
                *cwd = match target.map_or("~", String::as_str) {
                    // Back to somewhere this does not track, or a variable.
                    "-" => String::new(),
                    dir if dir.starts_with('$') && !is_rooted(dir) => String::new(),
                    dir => normalize(&join(cwd, &self.expand_home(dir))),
                };
                None
            }
            "rm" => {
                let (flags, targets): (Vec<&String>, Vec<&String>) =
                    args.iter().partition(|arg| arg.starts_with('-'));
                let has = |short: [char; 2], long: &str| {
                    flags
                        .iter()
                        .any(|f| *f == long || (!f.starts_with("--") && f.contains(short)))
                };
                (has(['r', 'R'], "--recursive")
                    && has(['f', 'f'], "--force")
                    && targets.iter().any(|target| self.is_outside(target, cwd)))
                .then_some("rm -rf")
            }
            "find" => {
                let deletes = args.iter().any(|arg| arg == "-delete")
                    || args.windows(2).any(|pair| {
                        matches!(pair[0].as_str(), "-exec" | "-execdir" | "-ok")
                            && base_name(&pair[1]) == "rm"
                    });
                let is_option = |arg: &&String| matches!(arg.as_str(), "-H" | "-L" | "-P");
                let mut roots: Vec<&str> = args
                    .iter()
                    .skip_while(is_option)
                    .take_while(|arg| !arg.starts_with(['-', '(', '!']))
                    .map(String::as_str)
                    .collect();
                if roots.is_empty() {
                    roots.push(".");
                }
                // A scratch root itself is fine if only some files are picked.
                let picks = args.iter().enumerate().any(|(i, arg)| {
                    FIND_PICKS.contains(&arg.as_str())
                        && args.get(i + 1).is_some_and(|value| value != "*")
                        && !(i > 0 && matches!(args[i - 1].as_str(), "!" | "-not"))
                });
                let is_picked_scratch = |root: &str| {
                    let path = normalize(&join(cwd, root));
                    picks && (path == "/tmp" || path == "/var/tmp")
                };
                (deletes
                    && roots
                        .iter()
                        .any(|root| !is_picked_scratch(root) && self.is_outside(root, cwd)))
                .then_some("find -delete")
            }
            "sh" | "bash" | "zsh" | "dash" => {
                let is_c = |arg: &String| {
                    arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c')
                };
                let mut after_c = args.iter().skip_while(|arg| !is_c(arg));
                let script = after_c.find(|arg| !arg.starts_with('-'))?;
                self.script(script, cwd, depth + 1)
            }
            _ => None,
        }
    }

    /// `~/x` as `/home/me/x`, if the worktree is in a home folder: only then
    /// can the two be compared.
    fn expand_home(&self, path: &str) -> String {
        let in_home = |root: &&str| root.starts_with("/home/") || root.starts_with("/Users/");
        let expanded = self.worktree.filter(in_home).and_then(|root| {
            let home = root.split('/').take(3).collect::<Vec<_>>().join("/");
            let rest = ["~", "$HOME", "${HOME}"]
                .iter()
                .find_map(|name| path.strip_prefix(name))?;
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("{home}{rest}"))
        });
        expanded.unwrap_or_else(|| path.to_string())
    }

    fn is_outside(&self, target: &str, cwd: &str) -> bool {
        // `~+` is the current directory.
        let target = target.strip_prefix("~+/").unwrap_or(target);
        if target == "/dev/null" {
            return false;
        }
        let climbs = |path: &str| path.split('/').any(|part| part == "..");
        if climbs(target) {
            return true;
        }
        if is_rooted(target) {
            return !is_below_scratch(target);
        }
        // An unknown variable is not covered.
        if target.starts_with('$') {
            return false;
        }
        let in_worktree = self
            .worktree
            .is_some_and(|root| std::path::Path::new(cwd).starts_with(root));
        climbs(cwd) || (is_rooted(cwd) && !in_worktree && !is_below_scratch(&join(cwd, target)))
    }
}

/// The command without what runs it: `X=1`, `env`, `sudo -u me`, `then`.
fn without_prefixes(mut words: &[String]) -> &[String] {
    while let Some((first, rest)) = words.split_first() {
        let is_assignment = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if is_assignment {
            words = rest;
            continue;
        }
        let name = base_name(first);
        let Some((_, valued, positional)) = PREFIXES.iter().find(|(known, ..)| *known == name)
        else {
            break;
        };
        words = rest;
        while let Some(option) = words.first().filter(|word| word.starts_with('-')) {
            // `--max-args 1`: no command is called `1`. `timeout`'s own number is not a value.
            let is_number = |word: &String| word.parse::<i64>().is_ok();
            let takes_value = (option.len() == 2 && valued.contains(&option[1..]))
                || (option.starts_with("--")
                    && *positional == 0
                    && words.get(1).is_some_and(is_number));
            words = words.get(1 + usize::from(takes_value)..).unwrap_or(&[]);
        }
        words = words.get(*positional..).unwrap_or(&[]);
    }
    words
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_rooted(path: &str) -> bool {
    path.starts_with(['/', '~'])
        || ["$HOME", "${HOME}"].iter().any(|home| {
            path.strip_prefix(home)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// Below a scratch root by name: not the root itself, nor a wildcard over it.
fn is_below_scratch(path: &str) -> bool {
    ["/tmp/", "/var/tmp/"]
        .iter()
        .filter_map(|root| path.strip_prefix(root))
        .any(|rest| {
            rest.trim_start_matches(['/', '.'])
                .starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '$' | '{'))
        })
}

fn join(cwd: &str, path: &str) -> String {
    if cwd.is_empty() || is_rooted(path) {
        path.to_string()
    } else {
        format!("{cwd}/{path}")
    }
}

/// `a/./b/../c` as `a/c`. A `..` that climbs out of a relative path stays.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if path.starts_with('/') => {}
            part => parts.push(part),
        }
    }
    let root = if path.starts_with('/') { "/" } else { "" };
    format!("{root}{}", parts.join("/"))
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// The script inside `$(...)` or backticks. The word around it keeps a
    /// `$` in its place.
    Substitution(String),
    /// `;`, `|`, `&`, or a newline.
    End,
    Open,
    Close,
}

/// Splits a script into words and operators. Drops comments, redirections
/// with their targets, and heredoc bodies.
struct Lexer<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    tokens: Vec<Token>,
    word: Option<String>,
    /// The next word is a redirection's target.
    drop_next: bool,
    /// The next word ends a heredoc; `true` for `<<-`.
    heredoc_next: Option<bool>,
    heredocs: Vec<(String, bool)>,
}

impl Lexer<'_> {
    fn tokens(script: &str) -> Vec<Token> {
        let mut lexer = Lexer {
            chars: script.chars().peekable(),
            tokens: Vec::new(),
            word: None,
            drop_next: false,
            heredoc_next: None,
            heredocs: Vec::new(),
        };
        while let Some(c) = lexer.chars.next() {
            lexer.step(c);
        }
        lexer.operator(Token::End);
        lexer.tokens
    }

    fn step(&mut self, c: char) {
        match c {
            '\\' => match self.chars.next() {
                Some('\n') | None => {}
                Some(escaped) => self.push(escaped),
            },
            '\'' => {
                let text: String = self.chars.by_ref().take_while(|c| *c != '\'').collect();
                self.word.get_or_insert_default().push_str(&text);
            }
            '"' => self.double_quoted(),
            '$' | '`' => self.dollar_or_backtick(c),
            '#' if self.word.is_none() => while self.chars.next_if(|c| *c != '\n').is_some() {},
            ' ' | '\t' | '\r' => self.end_word(),
            '\n' => {
                self.operator(Token::End);
                self.skip_heredocs();
            }
            // `&>file` is a redirection.
            '&' if self.chars.peek() == Some(&'>') => self.end_word(),
            ';' | '|' | '&' => self.operator(Token::End),
            '(' => self.operator(Token::Open),
            ')' => self.operator(Token::Close),
            '<' | '>' => self.redirection(c),
            _ => self.push(c),
        }
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        if let Some(strip_tabs) = self.heredoc_next.take() {
            self.heredocs.push((word, strip_tabs));
        } else if !std::mem::take(&mut self.drop_next) {
            self.tokens.push(Token::Word(word));
        }
    }

    fn operator(&mut self, token: Token) {
        self.end_word();
        self.drop_next = false;
        self.tokens.push(token);
    }

    fn double_quoted(&mut self) {
        self.word.get_or_insert_default();
        while let Some(c) = self.chars.next() {
            match c {
                '"' => return,
                '\\' => match self.chars.next() {
                    Some('\n') | None => {}
                    Some(c @ ('"' | '\\' | '$' | '`')) => self.push(c),
                    Some(c) => {
                        self.push('\\');
                        self.push(c);
                    }
                },
                '$' | '`' => self.dollar_or_backtick(c),
                _ => self.push(c),
            }
        }
    }

    fn dollar_or_backtick(&mut self, c: char) {
        self.push('$');
        let mut inner = String::new();
        if c == '`' {
            inner.extend(self.chars.by_ref().take_while(|c| *c != '`'));
        } else if self.chars.next_if_eq(&'(').is_some() {
            let mut depth = 1;
            for c in self.chars.by_ref() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                inner.push(c);
            }
        } else {
            return;
        }
        self.tokens.push(Token::Substitution(inner));
    }

    fn redirection(&mut self, c: char) {
        // `2>`: the number belongs to the redirection.
        let is_fd = |word: &String| word.chars().all(|c| c.is_ascii_digit());
        if self.word.as_ref().is_some_and(is_fd) {
            self.word = None;
        }
        self.end_word();
        if c == '<' && self.chars.next_if_eq(&'<').is_some() {
            if self.chars.next_if_eq(&'<').is_none() {
                self.heredoc_next = Some(self.chars.next_if_eq(&'-').is_some());
                return;
            }
        } else {
            while self
                .chars
                .next_if(|c| matches!(c, '>' | '&' | '|'))
                .is_some()
            {}
        }
        // `<(...)` is a subshell, not a file.
        self.drop_next = self.chars.peek() != Some(&'(');
    }

    fn skip_heredocs(&mut self) {
        for (end, strip_tabs) in std::mem::take(&mut self.heredocs) {
            while self.chars.peek().is_some() {
                let line: String = self.chars.by_ref().take_while(|c| *c != '\n').collect();
                let line = if strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if line == end {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WORKTREE: &str = "/home/u/wt";

    fn found(command: &str) -> bool {
        delete_outside_scratch(&json!({"command": command}), Some(WORKTREE)).is_some()
    }

    #[test]
    fn deletes_that_reach_outside_are_found() {
        for command in [
            "rm -rf /",
            "rm -rf /*",
            "rm -rf ~",
            "rm -rf ~/x",
            "rm -rf $HOME",
            "rm -rf \"${HOME}/x\"",
            "rm -rf /home/u",
            "rm -fr /etc",
            "rm -rf /dev",
            "rm -rf /dev/null/..",
            "rm -r -f /etc",
            "rm -Rf /etc",
            "rm --recursive --force --no-preserve-root /",
            "/bin/rm  -rf\t/",
            "rm -rf \\\n /",
            "rm -rf /tmp/a /home/u",
            "rm /home/u -rf",
            "rm -rf /tmp",
            "rm -rf /tmp/",
            "rm -rf /tmp/*",
            "rm -rf /tmp/.*",
            // Paths are case-sensitive.
            "rm -rf /TMP/secret",
            "rm -rf /tmp/../home/u",
            "rm -rf ../..",
            "rm -rf ../../home/u",
            // Behind another command.
            "ls && rm -rf /home/u",
            "ls; if true; then rm -rf /home/u; fi",
            "X=1 env -u Y Z=2 rm -rf /home/u",
            "command rm -rf /home/u",
            "sudo -u root rm -rf /home/u",
            "ls | xargs -n 1 rm -rf /home/u",
            "timeout -s KILL 5 nice -n 19 rm -rf /home/u",
            "bash -c 'rm -rf /home/u'",
            "bash -lc \"cd / && rm -rf home\"",
            "bash -c -- 'rm -rf /home/u'",
            "busybox rm -rf /home/u",
            "ls | xargs --max-args 1 rm -rf /home/u",
            "timeout --foreground 5 rm -rf /home/u",
            "echo $(rm -rf /home/u)",
            "echo \"`rm -rf /home/u`\"",
            // After a `cd`.
            "cd / && rm -rf home",
            "cd /home && rm -rf u",
            "(cd /home && rm -rf u)",
            "cd /home\nrm -rf u",
            "cd && rm -rf x",
            "cd .. && rm -rf x",
            "cd /home/u/wt/.. && rm -rf x",
            "cd /home/u/wt2 && rm -rf x",
            "cd ~/wt2 && rm -rf x",
            "cd ~/wt/.. && rm -rf x",
            "cd ~/.. && rm -rf u",
            "cd /home && rm -rf ~+/u",
            "cd /tmp && rm -rf *",
            // `find`.
            "find /home/u -delete",
            "find / -exec rm -rf {} +",
            "find -L /tmp/a /home/u -name x -execdir /bin/rm {} \\;",
            "cd /home/u && find . -name '*.log' -delete",
            "find /tmp -delete",
            "find /var/tmp/ -mindepth 1 -delete",
            "cd /tmp && find . -type f -delete",
            "find /tmp -name '*' -delete",
            "find /tmp -mindepth 1 ! -name keep -delete",
        ] {
            assert!(found(command), "{command}");
        }
        let argv = json!({"command": ["bash", "-lc", "rm -rf /"]});
        assert!(delete_outside_scratch(&argv, None).is_some());
        let argv = json!({"cmd": ["rm", "-rf", "/etc"]});
        assert!(delete_outside_scratch(&argv, None).is_some());
    }

    #[test]
    fn harmless_commands_pass() {
        for command in [
            // The four that stopped the fleet in review.
            "echo confirm -rf /home/u",
            "echo warm -rf /home/u",
            "docker run --rm -rf /home/u",
            "git commit -m \"fix rm -rf /tmp cleanup\"",
            // Text, not commands.
            "echo 'rm -rf /' && echo \"; rm -rf /\"",
            "git commit -m \"$(cat <<'EOF'\nfix\nrm -rf /home/u\nEOF\n)\"",
            "cat > x.sh <<-EOF\n\tcd /\n\trm -rf /home/u\n\tEOF\nls",
            "ls # ; rm -rf /",
            "grep -n 'x; rm -rf /' notes.md",
            // Scratch folders and the worktree.
            "rm -rf /tmp/h3_stale",
            "rm -rf '/var/tmp/fleet/h3/out' /tmp/a/* /tmp/.cache",
            "rm -rf /tmp/a$(date +%s)/b /tmp/$NAME",
            "rm -rf /tmp/a > /dev/null 2>&1 && ls /etc",
            "rm -rf /tmp/a &>/dev/null; ls /etc",
            "rm -rf /tmp/a\ncd /home/u/repo",
            "rm -rf build ./out \"$OUT\"/x",
            "rm -f /home/u/one.log",
            "cd /tmp/a && rm -rf b",
            "cd /tmp && rm -rf b",
            "cd /home/u/wt && rm -rf build",
            "cd /home/u/wt/sub && cd .. && rm -rf build",
            "cd ~/wt && rm -rf build",
            "cd && cd wt && rm -rf build",
            "cd \"$HOME/wt/sub\" && ls || cd ${HOME}/wt && rm -rf build",
            "rm -rf ~+/x",
            "rm -rf /dev/null",
            "cd sub && cd .. && rm -rf build",
            "(cd /home/u/repo && git status); rm -rf build",
            "cd /home/u/repo && T=$(mktemp -d) && rm -rf \"$T\"",
            "find /tmp -maxdepth 1 -name 'h3_*' -exec rm -rf {} +",
            "cd /tmp && find -mtime +7 -delete",
            "find /tmp/a -delete",
            "find . -name '*.pyc' -delete",
            "find /home/u -name rm -print",
            "",
            "'",
            "$(",
            "cat <<EOF",
        ] {
            assert!(!found(command), "{command}");
        }
    }

    #[test]
    fn only_the_command_field_is_read() {
        for input in [
            json!({"file_path": "/tmp/x.sh", "content": "rm -rf /\n"}),
            json!({"command": "ls", "description": "rm -rf /"}),
            json!("rm -rf /"),
        ] {
            assert_eq!(delete_outside_scratch(&input, None), None, "{input}");
        }
    }
}
