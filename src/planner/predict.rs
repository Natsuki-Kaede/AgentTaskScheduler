//! Predicts memory use and duration from measured history and tool profiles.

use crate::profile::{Class, Profiles};
use crate::recognize::{Analysis, Node, Segment};

use crate::domain::resource::{HistorySample, Prediction};

pub fn parse_hint(text: &str) -> Result<u64, String> {
    match text.trim().split_once('=') {
        Some(("mem", value)) => crate::profile::parse_size(value),
        _ => Err(format!("expected mem=<size>, got {text:?}")),
    }
}

pub struct Defaults {
    pub light: u64,
    pub medium: u64,
    pub conservative: u64,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            light: 64 << 20,
            medium: 512 << 20,
            conservative: 1 << 30,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub samples: usize,
    pub mem: Option<u64>,
    pub seconds: Option<f64>,
}

impl Stats {
    pub fn from_history(samples: &[HistorySample]) -> Self {
        let mem: Vec<u64> = samples
            .iter()
            .filter_map(|s| s.peak.max(s.executor_max_rss))
            .collect();
        let seconds: Vec<f64> = samples.iter().filter_map(|s| s.seconds).collect();
        Self::from_samples(&mem, &seconds)
    }

    pub fn from_samples(mem: &[u64], seconds: &[f64]) -> Stats {
        fn pick(mut v: Vec<f64>) -> Option<f64> {
            if v.is_empty() {
                return None;
            }
            v.sort_by(f64::total_cmp);
            Some(if v.len() < 5 {
                v[v.len() - 1] * 1.3
            } else {
                v[(v.len() * 95).div_ceil(100) - 1]
            })
        }
        Stats {
            samples: mem.len().max(seconds.len()),
            mem: pick(mem.iter().map(|&m| m as f64).collect()).map(|m| m as u64),
            seconds: pick(seconds.to_vec()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<'a> {
    Line,
    ProjectKey(&'a str),
    GlobalKey(&'a str),
}

pub fn key(s: &Segment) -> Option<String> {
    let tool = s.tool.as_ref()?;
    Some(match &s.subcommand {
        Some(sub) => format!("{tool} {sub}"),
        None => tool.clone(),
    })
}

pub fn line_key(analysis: &Analysis) -> Option<String> {
    match (&analysis.structure, analysis.segments.as_slice()) {
        (Some(_), [only]) => key(only),
        _ => None,
    }
}

#[derive(Clone, Copy, Default)]
struct Need {
    mem: u64,
    seconds: Option<f64>,
}

struct Flow {
    need: Need,
    background: u64,
    foreground_seconds: Option<f64>,
}

fn segment(
    s: &Segment,
    profiles: &Profiles,
    d: &Defaults,
    history: &impl Fn(Lookup) -> Stats,
) -> Need {
    let profile = profiles
        .find(&s.argv)
        .filter(|p| Some(&p.name) == s.profile.as_ref());
    let measured = key(s)
        .map(|k| {
            let project = history(Lookup::ProjectKey(&k));
            if project.samples > 0 {
                project
            } else {
                history(Lookup::GlobalKey(&k))
            }
        })
        .unwrap_or_default();
    let mem = measured
        .mem
        .or(profile.and_then(|p| p.mem))
        .unwrap_or(match s.class {
            Some(Class::Light) => d.light,
            Some(Class::Medium) => d.medium,
            Some(Class::Heavy) | None => d.conservative,
        });
    Need {
        mem,
        seconds: measured.seconds,
    }
}

fn combine(node: &Node, needs: &[Need]) -> Flow {
    match node {
        Node::Cmd { segment } => Flow {
            need: needs[*segment],
            background: 0,
            foreground_seconds: needs[*segment].seconds,
        },
        Node::Par { items } => {
            let mut flow = Flow {
                need: Need {
                    mem: 0,
                    seconds: Some(0.0),
                },
                background: 0,
                foreground_seconds: Some(0.0),
            };
            for item in items {
                let child = combine(item, needs);
                flow.need.mem += child.need.mem;
                flow.need.seconds = flow
                    .need
                    .seconds
                    .zip(child.need.seconds)
                    .map(|(a, b)| a.max(b));
                flow.background += child.background;
                flow.foreground_seconds = flow
                    .foreground_seconds
                    .zip(child.foreground_seconds)
                    .map(|(a, b)| a.max(b));
            }
            flow
        }
        Node::Seq { items } => {
            let mut background = 0;
            let mut peak = 0;
            let mut elapsed = Some(0.0f64);
            let mut end = Some(0.0f64);
            for i in items {
                let child = combine(i, needs);
                peak = peak.max(background + child.need.mem);
                end = end
                    .zip(elapsed.zip(child.need.seconds))
                    .map(|(e, (at, d))| e.max(at + d));
                elapsed = elapsed.zip(child.foreground_seconds).map(|(a, d)| a + d);
                background += child.background;
            }
            Flow {
                need: Need {
                    mem: peak,
                    seconds: end,
                },
                background,
                foreground_seconds: elapsed,
            }
        }
        Node::Background { item } => {
            let child = combine(item, needs);
            Flow {
                need: child.need,
                background: child.need.mem,
                foreground_seconds: Some(0.0),
            }
        }
    }
}

pub fn predict(
    analysis: &Analysis,
    profiles: &Profiles,
    defaults: &Defaults,
    hint: Option<u64>,
    history: &impl Fn(Lookup) -> Stats,
) -> Prediction {
    let needs: Vec<Need> = analysis
        .segments
        .iter()
        .map(|s| segment(s, profiles, defaults, history))
        .collect();
    let mut need = match &analysis.structure {
        Some(node) => combine(node, &needs).need,
        None => Need {
            mem: defaults.conservative,
            seconds: None,
        },
    };
    let line = history(Lookup::Line);
    need.mem = line.mem.unwrap_or(need.mem);
    need.seconds = line.seconds.or(need.seconds);
    Prediction {
        mem: need.mem.max(hint.unwrap_or(0)),
        seconds: need.seconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recognize::Recognizer;

    const G: u64 = 1 << 30;

    fn no_history(_: Lookup) -> Stats {
        Stats::default()
    }

    fn with_history(src: &str, hint: &str, history: impl Fn(Lookup) -> Stats) -> Prediction {
        let profiles = Profiles::builtin();
        let dir = tempfile::tempdir().unwrap();
        let analysis = Recognizer::new(&profiles, &[]).shell(src, dir.path());
        let hint = (!hint.is_empty()).then(|| parse_hint(hint).unwrap());
        predict(&analysis, &profiles, &Defaults::default(), hint, &history)
    }

    fn predict_line(src: &str, hint: &str) -> Prediction {
        with_history(src, hint, no_history)
    }

    fn stats(mem: Option<u64>, secs: f64) -> Stats {
        Stats {
            samples: 3,
            mem,
            seconds: Some(secs),
        }
    }

    #[test]
    fn combines_by_structure() {
        assert_eq!(
            predict_line("cargo build && cargo test", "").mem,
            4 * G,
            "one after another: the larger"
        );
        assert_eq!(
            predict_line("make | cargo build", "").mem,
            5 * G,
            "a pipeline: the sum"
        );
        assert_eq!(
            predict_line("make & cargo test; wait", "").mem,
            6 * G,
            "background keeps running"
        );
        assert_eq!(
            predict_line("./build.sh", "").mem,
            G,
            "unknown: conservative"
        );
        assert_eq!(
            predict_line("for x in a; do make; done", "").mem,
            G,
            "unclear"
        );
        assert_eq!(predict_line("ls", "").mem, 64 << 20);
    }

    #[test]
    fn profile_memory_includes_gpu() {
        assert_eq!(predict_line("mlx_lm.generate --model m", "").mem, 7 * G);
    }

    #[test]
    fn nested_lists_keep_background_work_in_the_outer_peak() {
        for source in [
            "(make & echo ready); cargo test",
            "{ make & echo ready; }; cargo test",
            "sh -c 'make & echo ready'; cargo test",
        ] {
            assert_eq!(predict_line(source, "").mem, 6 * G, "{source}");
        }
        let p = with_history("(cargo test & make); make", "", |l| match l {
            Lookup::GlobalKey("make") => stats(None, 10.0),
            Lookup::GlobalKey("cargo test") => stats(None, 30.0),
            _ => Stats::default(),
        });
        assert_eq!((p.mem, p.seconds), (6 * G, Some(30.0)));
    }

    #[test]
    fn hints_only_raise() {
        assert_eq!(predict_line("make", "mem=6G").mem, 6 * G);
        assert_eq!(predict_line("make", "mem=1G").mem, 2 * G);
        assert!(parse_hint("cpu=1").is_err());
    }

    #[test]
    fn history_rules() {
        let s = Stats::from_samples(&[100, 200], &[10.0]);
        assert_eq!(
            (s.samples, s.mem, s.seconds),
            (2, Some(260), Some(13.0)),
            "few samples: max x 1.3"
        );
        let mem: Vec<u64> = (1..=20).collect();
        let secs: Vec<f64> = (1..=20).map(f64::from).collect();
        let s = Stats::from_samples(&mem, &secs);
        assert_eq!((s.mem, s.seconds), (Some(19), Some(19.0)), "p95 of 1..=20");
        assert_eq!(Stats::from_samples(&[], &[]), Stats::default());
    }

    #[test]
    fn looks_up_from_specific_to_general() {
        let p = with_history("cargo build && cargo test", "", |l| match l {
            Lookup::Line => stats(Some(G), 50.0),
            _ => stats(Some(9 * G), 99.0),
        });
        assert_eq!((p.mem, p.seconds), (G, Some(50.0)));
        let p = with_history("cargo build && cargo test", "", |l| match l {
            Lookup::ProjectKey("cargo build") => stats(Some(5 * G), 30.0),
            Lookup::GlobalKey("cargo build") => stats(Some(9 * G), 99.0),
            Lookup::GlobalKey("cargo test") => stats(Some(2 * G), 20.0),
            _ => Stats::default(),
        });
        assert_eq!(
            (p.mem, p.seconds),
            (5 * G, Some(50.0)),
            "one after another: larger peak, summed time"
        );
        let p = with_history("cargo build && cargo test", "", |l| match l {
            Lookup::GlobalKey("cargo build") => stats(Some(G), 30.0),
            _ => Stats::default(),
        });
        assert_eq!((p.mem, p.seconds), (4 * G, None));
        let p = with_history("make", "mem=8G", |_| stats(Some(G), 1.0));
        assert_eq!(p.mem, 8 * G);
    }

    #[test]
    fn durations_follow_structure() {
        let secs = |l: Lookup| match l {
            Lookup::GlobalKey("make") => stats(None, 10.0),
            Lookup::GlobalKey("cargo test") => stats(None, 30.0),
            Lookup::GlobalKey(_) => stats(None, 1.0),
            _ => Stats::default(),
        };
        assert_eq!(
            with_history("make | cargo test", "", secs).seconds,
            Some(30.0),
            "parallel: the longest"
        );
        assert_eq!(
            with_history("make; cargo test", "", secs).seconds,
            Some(40.0),
            "sequential: the sum"
        );
        assert_eq!(
            with_history("cargo test & make; wait", "", secs).seconds,
            Some(30.0)
        );
    }

    #[test]
    fn script_subcommands_use_separate_predictions() {
        for (source, mem, seconds) in [
            ("python3 tool.py slow", G, Some(60.0)),
            ("python3 tool.py fast", 64 << 20, Some(1.0)),
            ("python3 tool.py new", 512 << 20, None),
        ] {
            let prediction = with_history(source, "", |lookup| match lookup {
                Lookup::ProjectKey("python3 tool.py slow") => stats(Some(G), 60.0),
                Lookup::ProjectKey("python3 tool.py fast") => stats(Some(64 << 20), 1.0),
                _ => Stats::default(),
            });
            assert_eq!(
                (prediction.mem, prediction.seconds),
                (mem, seconds),
                "{source}"
            );
        }
    }

    #[test]
    fn keys() {
        let profiles = Profiles::builtin();
        let dir = tempfile::tempdir().unwrap();
        let r = Recognizer::new(&profiles, &[]);
        assert_eq!(
            line_key(&r.shell("cargo test -p x", dir.path())).as_deref(),
            Some("cargo test")
        );
        assert_eq!(line_key(&r.shell("make && make test", dir.path())), None);
    }
}
