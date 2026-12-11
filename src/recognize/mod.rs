//! Recognizes command structure and tool profiles for scheduling.

pub mod shell;

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::domain::resource::CargoEnv;
use crate::profile::{Class, Profiles, Writes, positionals};
use shell::{Ast, Redirect, Sep, Simple, Word};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Node {
    Cmd { segment: usize },
    Seq { items: Vec<Node> },
    Par { items: Vec<Node> },
    Background { item: Box<Node> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Segment {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub tool: Option<String>,
    pub subcommand: Option<String>,
    pub profile: Option<String>,
    pub class: Option<Class>,
    pub writes: Writes,
    pub redirect_writes: Vec<String>,
    pub interactive: bool,
    pub service: bool,
    #[serde(skip)]
    pub cargo_env: CargoEnv,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Analysis {
    pub structure: Option<Node>,
    pub unclear: Option<String>,
    pub segments: Vec<Segment>,
    pub light: bool,
    pub interactive: bool,
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];
const MAX_DEPTH: usize = 8;

pub struct Recognizer<'a> {
    profiles: &'a Profiles,
    wrappers: &'a [String],
}

impl<'a> Recognizer<'a> {
    pub fn new(profiles: &'a Profiles, wrappers: &'a [String]) -> Self {
        Recognizer { profiles, wrappers }
    }

    pub fn shell(&self, source: &str, cwd: &Path) -> Analysis {
        let mut run = Run {
            r: self,
            cwd: cwd.to_path_buf(),
            segments: Vec::new(),
            depth: 0,
            cargo_env: CargoEnv::default(),
        };
        let structure = shell::parse(source).and_then(|ast| run.ast(&ast, &[]));
        run.finish(structure)
    }

    pub fn argv(&self, argv: &[String], cwd: &Path) -> Analysis {
        let mut run = Run {
            r: self,
            cwd: cwd.to_path_buf(),
            segments: Vec::new(),
            depth: 0,
            cargo_env: CargoEnv::default(),
        };
        let words: Vec<Word> = argv
            .iter()
            .map(|a| Word {
                text: a.clone(),
                ..Word::default()
            })
            .collect();
        let structure = run.command(words, &[]);
        run.finish(structure)
    }
}

struct Run<'r, 'a> {
    r: &'r Recognizer<'a>,
    cwd: PathBuf,
    segments: Vec<Segment>,
    depth: usize,
    cargo_env: CargoEnv,
}

type Res = Result<Node, shell::Unclear>;

fn seq(mut items: Vec<Node>) -> Node {
    if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Node::Seq { items }
    }
}

impl Run<'_, '_> {
    fn finish(self, structure: Res) -> Analysis {
        let (structure, unclear) = match structure {
            Ok(n) => (Some(n), None),
            Err(e) => (None, Some(e.0)),
        };
        let light = structure.is_some()
            && !self.segments.is_empty()
            && self.segments.iter().all(|s| {
                s.class == Some(Class::Light)
                    && s.writes == Writes::None
                    && s.redirect_writes.is_empty()
                    && !s.service
            });
        Analysis {
            interactive: self.segments.iter().any(|s| s.interactive),
            structure,
            unclear,
            segments: self.segments,
            light,
        }
    }

    fn ast(&mut self, ast: &Ast, inherited: &[Redirect]) -> Res {
        match ast {
            Ast::Simple(s) => self.simple(s, inherited),
            Ast::Pipeline(stages) => Ok(Node::Par {
                items: stages
                    .iter()
                    .map(|s| self.scoped(|run| run.ast(s, inherited)))
                    .collect::<Result<_, _>>()?,
            }),
            Ast::List(items) => {
                let mut nodes = Vec::new();
                for (item, sep) in items {
                    let node = match sep {
                        Sep::Then => self.ast(item, inherited)?,
                        Sep::Background => self.scoped(|run| run.ast(item, inherited))?,
                    };
                    nodes.push(match sep {
                        Sep::Then => node,
                        Sep::Background => Node::Background {
                            item: Box::new(node),
                        },
                    });
                }
                Ok(seq(nodes))
            }
            Ast::Group {
                inner,
                redirects,
                subshell,
            } => {
                let all: Vec<Redirect> = inherited.iter().chain(redirects).cloned().collect();
                if *subshell {
                    self.scoped(|run| run.ast(inner, &all))
                } else {
                    self.ast(inner, &all)
                }
            }
        }
    }

    fn simple(&mut self, s: &Simple, inherited: &[Redirect]) -> Res {
        let mut before = Vec::new();
        for sub in &s.substitutions {
            before.push(self.scoped(|run| run.ast(sub, &[]))?);
        }
        let redirects: Vec<Redirect> = inherited.iter().chain(&s.redirects).cloned().collect();
        let previous_env = self.cargo_env.clone();
        self.set_cargo_env(
            s.assigns
                .iter()
                .map(|(name, value)| (name.as_str(), value.text.as_str(), value.dynamic)),
        );
        let main = self.command(s.words.clone(), &redirects);
        self.cargo_env = previous_env;
        let mut main = main?;
        if !s.processes.is_empty() {
            let mut items = vec![main];
            for p in &s.processes {
                items.push(self.scoped(|run| run.ast(p, &[]))?);
            }
            main = Node::Par { items };
        }
        before.push(main);
        Ok(seq(before))
    }

    fn command(&mut self, mut words: Vec<Word>, redirects: &[Redirect]) -> Res {
        loop {
            let Some(first) = words.first() else {
                return Ok(self.push(Vec::new(), redirects));
            };
            if first.dynamic {
                return Ok(self.unknown(&words, redirects));
            }
            let prog = basename(&first.text);
            let rest = match prog.as_str() {
                "env" => {
                    let rest = skip_env(&words[1..]);
                    if let Some(rest) = &rest {
                        self.set_cargo_env(words[1..words.len() - rest.len()].iter().filter_map(
                            |word| {
                                let (name, value) = word.text.split_once('=')?;
                                Some((name, value, word.dynamic))
                            },
                        ));
                    }
                    rest
                }
                "time" | "nohup" | "exec" => skip_flags(&words[1..], &[]),
                "nice" => skip_flags(&words[1..], &["-n"]),
                "command" if !words[1..].iter().any(|w| w.text == "-v" || w.text == "-V") => {
                    skip_flags(&words[1..], &[])
                }
                "npx" | "pnpx" | "bunx" => skip_flags(&words[1..], &["-p", "--package"]),
                "pnpm" | "yarn"
                    if words
                        .get(1)
                        .is_some_and(|w| w.text == "exec" || w.text == "dlx") =>
                {
                    skip_flags(&words[2..], &[])
                }
                "uv" if words.get(1).is_some_and(|w| w.text == "run") => skip_flags(
                    &words[2..],
                    &[
                        "--with",
                        "--python",
                        "-p",
                        "--project",
                        "--directory",
                        "--package",
                        "--extra",
                        "--group",
                        "--env-file",
                        "--index",
                        "--from",
                        "--with-requirements",
                    ],
                ),
                p if SHELLS.contains(&p) => return self.shell_c(&words, redirects),
                p if self.r.wrappers.iter().any(|w| w == p) => skip_flags(&words[1..], &[]),
                _ => None,
            };
            match rest {
                Some(r) if !r.is_empty() => words = r,
                _ => break,
            }
        }
        let argv: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        if let Some(node) = self.package_script(&argv, redirects)? {
            return Ok(node);
        }
        if argv[0] == "cd" {
            self.follow_cd(&words);
        }
        let limit = self.r.profiles.find(&argv).and_then(|p| p.max_input);
        let node = self.push(argv, redirects);
        if let (Node::Cmd { segment }, Some(limit)) = (&node, limit) {
            self.check_inputs(*segment, limit, &words, redirects);
        }
        Ok(node)
    }

    fn shell_c(&mut self, words: &[Word], redirects: &[Redirect]) -> Res {
        let mut i = 1;
        let mut source = None;
        while let Some(w) = words.get(i) {
            if w.text.starts_with('-') && w.text.len() > 1 {
                if w.text.starts_with("--") || !w.text.contains('c') {
                    i += if w.text == "-o" { 2 } else { 1 };
                    continue;
                }
                source = words.get(i + 1);
            }
            break;
        }
        match source {
            Some(src) if !src.dynamic => self.scoped(|run| {
                run.nested(|run| shell::parse(&src.text).and_then(|ast| run.ast(&ast, redirects)))
            }),
            _ => Ok(self.unknown(words, redirects)),
        }
    }

    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Res) -> Res {
        if self.depth >= MAX_DEPTH {
            return Err(shell::Unclear("commands nested too deeply".into()));
        }
        self.depth += 1;
        let node = f(self);
        self.depth -= 1;
        node
    }

    fn scoped(&mut self, f: impl FnOnce(&mut Self) -> Res) -> Res {
        let cwd = self.cwd.clone();
        let cargo_env = self.cargo_env.clone();
        let result = f(self);
        self.cwd = cwd;
        self.cargo_env = cargo_env;
        result
    }

    fn set_cargo_env<'a>(&mut self, values: impl IntoIterator<Item = (&'a str, &'a str, bool)>) {
        for (name, value, dynamic) in values {
            let target = match name {
                "CARGO_TARGET_DIR" => &mut self.cargo_env.target_dir,
                "CARGO_BUILD_TARGET_DIR" => &mut self.cargo_env.build_target_dir,
                "CARGO_HOME" => &mut self.cargo_env.home,
                _ => continue,
            };
            if !dynamic {
                *target = Some(value.to_owned());
            }
        }
    }

    fn package_script(
        &mut self,
        argv: &[String],
        redirects: &[Redirect],
    ) -> Result<Option<Node>, shell::Unclear> {
        let tool = basename(&argv[0]);
        if !["npm", "pnpm", "yarn", "bun"].contains(&tool.as_str()) {
            return Ok(None);
        }
        let pos = positionals(&argv[1..], &[]);
        let name = match (tool.as_str(), pos.as_slice()) {
            (_, ["run" | "run-script", name, ..]) => *name,
            ("npm" | "pnpm" | "yarn", ["test" | "t" | "tst", ..]) => "test",
            ("npm" | "pnpm", ["start", ..]) => "start",
            _ => return Ok(None),
        };
        let Some((root, scripts)) = find_scripts(&self.cwd) else {
            return Ok(Some(self.push(argv.to_vec(), redirects)));
        };
        let Some(body) = scripts.get(name).and_then(|v| v.as_str()) else {
            return Ok(Some(self.push(argv.to_vec(), redirects)));
        };
        let mut parts = vec![body.to_string()];
        if tool == "npm" {
            for (key, front) in [(format!("pre{name}"), true), (format!("post{name}"), false)] {
                if let Some(extra) = scripts.get(&key).and_then(|v| v.as_str()) {
                    if front {
                        parts.insert(0, extra.to_string());
                    } else {
                        parts.push(extra.to_string());
                    }
                }
            }
        }
        let mut nodes = Vec::new();
        for part in parts {
            nodes.push(self.scoped(|run| {
                run.cwd = root.clone();
                run.nested(|run| shell::parse(&part).and_then(|ast| run.ast(&ast, redirects)))
            })?);
        }
        Ok(Some(seq(nodes)))
    }

    fn follow_cd(&mut self, words: &[Word]) {
        match words.get(1) {
            None => {
                if let Some(home) = dirs::home_dir() {
                    self.cwd = home;
                }
            }
            Some(w) if !w.dynamic && w.text != "-" && words.len() == 2 => {
                self.cwd = self.cwd.join(&w.text)
            }
            _ => {}
        }
    }

    fn unknown(&mut self, words: &[Word], redirects: &[Redirect]) -> Node {
        let argv: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        let node = self.push(argv, redirects);
        if let Node::Cmd { segment } = node {
            let s = &mut self.segments[segment];
            s.profile = None;
            s.class = None;
            s.writes = Writes::None;
            s.interactive = false;
            s.service = false;
        }
        node
    }

    fn push(&mut self, argv: Vec<String>, redirects: &[Redirect]) -> Node {
        let redirect_writes = redirects
            .iter()
            .filter_map(|r| r.written_file())
            .map(str::to_string)
            .collect();
        let profile = if argv.is_empty() {
            None
        } else {
            self.r.profiles.find(&argv)
        };
        let segment = match (argv.is_empty(), profile) {
            (true, _) => Segment {
                argv,
                cwd: self.cwd.clone(),
                tool: None,
                subcommand: None,
                profile: None,
                class: Some(Class::Light),
                writes: Writes::None,
                redirect_writes,
                interactive: false,
                service: false,
                cargo_env: CargoEnv::default(),
            },
            (false, p) => {
                let value_flags = p.map(|p| p.value_flags.as_slice()).unwrap_or_default();
                let tool = basename(&argv[0]);
                let subcommand = history_subcommand(&tool, &argv[1..], value_flags);
                Segment {
                    cwd: self.cwd.clone(),
                    tool: Some(tool),
                    subcommand,
                    profile: p.map(|p| p.name.clone()),
                    class: p.map(|p| p.class),
                    writes: p.map_or(Writes::None, |p| p.writes),
                    redirect_writes,
                    interactive: p.is_some_and(|p| {
                        p.interactive || (p.interactive_without_args && argv.len() == 1)
                    }),
                    service: p.is_some_and(|p| p.service),
                    cargo_env: self.cargo_env.clone(),
                    argv,
                }
            }
        };
        self.segments.push(segment);
        Node::Cmd {
            segment: self.segments.len() - 1,
        }
    }

    fn check_inputs(&mut self, segment: usize, limit: u64, words: &[Word], redirects: &[Redirect]) {
        let args = words[1..]
            .iter()
            .filter(|w| !w.text.starts_with('-') && !w.process);
        let inputs = redirects
            .iter()
            .filter_map(|r| r.read_file().map(|f| (f, r.target.dynamic)));
        let too_big = args
            .map(|w| (w.text.as_str(), w.dynamic))
            .chain(inputs)
            .any(|(file, dynamic)| {
                dynamic
                    || std::fs::metadata(self.cwd.join(file))
                        .is_ok_and(|m| m.is_file() && m.len() > limit)
            });
        if too_big && self.segments[segment].class == Some(Class::Light) {
            self.segments[segment].class = Some(Class::Medium);
        }
    }
}

fn history_subcommand(tool: &str, args: &[String], value_flags: &[String]) -> Option<String> {
    let pos = positionals(args, value_flags);
    let first = *pos.first()?;
    let index = args.iter().position(|arg| arg == first)?;
    let interpreter =
        matches!(tool, "python" | "python3" | "node" | "ruby" | "perl") || SHELLS.contains(&tool);
    let inline = args[..index].iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-c" | "-m" | "-e" | "--eval" | "-p" | "--print"
        )
    });
    let script = first.contains('/')
        || Path::new(first)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(ext, "py" | "js" | "mjs" | "cjs" | "ts" | "rb" | "pl" | "sh")
            });
    if interpreter && !inline && script {
        // Only use the argument immediately after the script: an option's value
        // must not become a subcommand when positionals skips the option itself.
        if let Some(next) = args.get(index + 1).filter(|word| {
            word.starts_with(|c: char| c.is_ascii_alphabetic())
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }) {
            return Some(format!("{first} {next}"));
        }
    }
    Some(first.to_string())
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string()
}

fn skip_env(args: &[Word]) -> Option<Vec<Word>> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        if matches!(w.text.as_str(), "-u" | "-C" | "-S" | "-P") {
            i += 2;
        } else if w.text.starts_with('-') || (w.text.contains('=') && !w.text.starts_with('=')) {
            i += 1;
        } else {
            break;
        }
    }
    Some(args.get(i..)?.to_vec())
}

fn skip_flags(args: &[Word], value_flags: &[&str]) -> Option<Vec<Word>> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        if w.text == "--" {
            i += 1;
            break;
        }
        if !w.text.starts_with('-') {
            break;
        }
        i += if value_flags.contains(&w.text.as_str()) {
            2
        } else {
            1
        };
    }
    Some(args.get(i..)?.to_vec())
}

fn find_scripts(dir: &Path) -> Option<(PathBuf, serde_json::Map<String, serde_json::Value>)> {
    let file = dir
        .ancestors()
        .map(|d| d.join("package.json"))
        .find(|p| p.is_file())?;
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
    Some((
        file.parent()?.to_path_buf(),
        json.get("scripts")?.as_object()?.clone(),
    ))
}

#[cfg(test)]
mod tests;
