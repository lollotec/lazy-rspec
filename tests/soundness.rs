//! Randomised soundness and precision test.
//!
//! A generated project has a known dependency graph: spec files require
//! libraries (which require each other), read data files, test optional files
//! for existence, and glob a directory. Every spec puts the value it computed
//! from those inputs into its example description, so its output is a
//! fingerprint of what it saw.
//!
//! After each random mutation two things are checked:
//!
//! - Soundness: the cached run prints exactly what a from-scratch run prints.
//!   A spec wrongly served from cache would show a stale value.
//! - Precision: the spec files re-run are exactly those whose inputs,
//!   according to the graph, are in a state never seen before. A mutation
//!   that puts a spec's inputs back into an earlier state must be served by
//!   the trace recorded then.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_lazy-rspec");

/// Report a missing tool. Under `LAZY_RSPEC_NO_SKIP`, as in CI, a missing
/// tool is a failure, so a broken setup cannot pass by skipping everything.
#[track_caller]
fn skip(reason: &str) {
    if std::env::var_os("LAZY_RSPEC_NO_SKIP").is_some() {
        panic!("cannot skip under LAZY_RSPEC_NO_SKIP: {reason}");
    }
    eprintln!("skipping: {reason}");
}
const LIBS: usize = 8;
const DATA: usize = 4;
const OPTS: usize = 3;
const PLUGINS: usize = 3;
const SPECS: usize = 6;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

struct Spec {
    libs: Vec<usize>,
    data: Vec<usize>,
    opts: Vec<usize>,
    globs: bool,
    comments: usize,
}

struct Project {
    dir: PathBuf,
    /// lib i requires these libs, all with a higher index.
    lib_deps: Vec<Vec<usize>>,
    lib_value: Vec<u64>,
    lib_comments: Vec<usize>,
    data_value: Vec<u64>,
    opt_exists: Vec<bool>,
    plugin_exists: Vec<bool>,
    /// A file earlier on the load path that hides lib i, with its value.
    shadow: Vec<Option<u64>>,
    specs: Vec<Spec>,
}

#[derive(Debug)]
enum Mutation {
    EditLib(usize),
    CommentLib(usize),
    RewriteLibUnchanged(usize),
    EditData(usize),
    ToggleOpt(usize),
    EditOptContents(usize),
    TogglePlugin(usize),
    EditPluginContents(usize),
    ToggleShadow(usize),
    EditShadow(usize),
    CommentSpec(usize),
    EditUnrelated,
}

impl Project {
    fn generate(name: &str, rng: &mut Rng) -> Project {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sound-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();

        let lib_deps = (0..LIBS).map(|i| (i + 1..LIBS).filter(|_| rng.chance(3)).collect()).collect();
        let pick = |rng: &mut Rng, n: usize, max: usize| -> Vec<usize> {
            let mut set = BTreeSet::new();
            for _ in 0..rng.below(max + 1) {
                set.insert(rng.below(n));
            }
            set.into_iter().collect()
        };
        let specs = (0..SPECS)
            .map(|_| {
                let mut libs = pick(rng, LIBS, 3);
                if libs.is_empty() {
                    libs.push(rng.below(LIBS));
                }
                Spec {
                    libs,
                    data: pick(rng, DATA, 2),
                    opts: pick(rng, OPTS, 2),
                    globs: rng.chance(2),
                    comments: 0,
                }
            })
            .collect();
        let project = Project {
            dir,
            lib_deps,
            lib_value: (0..LIBS).map(|_| rng.next() % 90 + 10).collect(),
            lib_comments: vec![0; LIBS],
            data_value: (0..DATA).map(|_| rng.next() % 90 + 10).collect(),
            opt_exists: (0..OPTS).map(|_| rng.chance(2)).collect(),
            plugin_exists: (0..PLUGINS).map(|_| rng.chance(2)).collect(),
            shadow: vec![None; LIBS],
            specs,
        };
        project.write("spec/spec_helper.rb", HELPER);
        for dir in ["over", "opt", "plugins"] {
            project.write(&format!("{dir}/.keep"), "");
        }
        project.write("unrelated.txt", "0\n");
        for i in 0..LIBS {
            project.write_lib(i);
        }
        for k in 0..DATA {
            project.write(&format!("data/d{k}.txt"), &format!("{}\n", project.data_value[k]));
        }
        for k in 0..OPTS {
            project.sync(&format!("opt/o{k}.rb"), project.opt_exists[k], "# optional\n");
        }
        for p in 0..PLUGINS {
            project.sync(&format!("plugins/p{p}.txt"), project.plugin_exists[p], "plugin\n");
        }
        for n in 0..SPECS {
            project.write_spec(n);
        }
        project
    }

    fn write(&self, path: &str, contents: &str) {
        let p = self.dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }

    /// Make `path` exist with `contents`, or not exist.
    fn sync(&self, path: &str, exists: bool, contents: &str) {
        if exists {
            self.write(path, contents);
        } else {
            let _ = std::fs::remove_file(self.dir.join(path));
        }
    }

    fn write_lib(&self, i: usize) {
        let mut src = String::new();
        let mut value = self.lib_value[i].to_string();
        for d in &self.lib_deps[i] {
            src.push_str(&format!("require_relative \"m{d}\"\n"));
            value.push_str(&format!(" + M{d}::VALUE"));
        }
        src.push_str(&format!("module M{i}\n  VALUE = {value}\nend\n"));
        src.push_str(&"# comment\n".repeat(self.lib_comments[i]));
        self.write(&format!("lib/m{i}.rb"), &src);
    }

    fn write_shadow(&self, i: usize) {
        let contents = self.shadow[i].map(|v| format!("module M{i}\n  VALUE = {v}\nend\n"));
        self.sync(&format!("over/m{i}.rb"), contents.is_some(), contents.as_deref().unwrap_or(""));
    }

    fn write_spec(&self, n: usize) {
        let spec = &self.specs[n];
        let mut src = String::from("require \"spec_helper\"\n");
        let mut terms = vec!["0".to_string()];
        for l in &spec.libs {
            src.push_str(&format!("require \"m{l}\"\n"));
            terms.push(format!("M{l}::VALUE"));
        }
        for d in &spec.data {
            terms.push(format!("File.read(\"data/d{d}.txt\").to_i"));
        }
        for o in &spec.opts {
            terms.push(format!("(File.exist?(\"opt/o{o}.rb\") ? {} : 0)", 1000 * (o + 1)));
        }
        if spec.globs {
            terms.push("Dir[\"plugins/*.txt\"].size * 100_000".into());
        }
        src.push_str(&format!("value = {}\n", terms.join(" + ")));
        src.push_str(&format!(
            "RSpec.describe(\"s{n}\") {{ it(\"is #{{value}}\") {{ expect(value).to be_a(Integer) }} }}\n"
        ));
        src.push_str(&"# comment\n".repeat(spec.comments));
        self.write(&format!("spec/s{n}_spec.rb"), &src);
    }

    /// Libraries nothing else requires. Only these are shadowed, so a shadow
    /// never leaves two definitions of one module in a process.
    fn shadowable(&self) -> Vec<usize> {
        (0..LIBS).filter(|i| !self.lib_deps.iter().any(|deps| deps.contains(i))).collect()
    }

    /// Every lib file spec `n` loads, given the shadows currently in place.
    fn loaded_libs(&self, n: usize) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut todo: Vec<usize> =
            self.specs[n].libs.iter().copied().filter(|l| self.shadow[*l].is_none()).collect();
        while let Some(l) = todo.pop() {
            if seen.insert(l) {
                todo.extend(&self.lib_deps[l]);
            }
        }
        seen
    }

    /// The state of everything spec `n` consults. Two equal fingerprints mean
    /// a trace recorded under one is valid under the other.
    fn fingerprint(&self, n: usize) -> String {
        let spec = &self.specs[n];
        let mut out = format!("comments={};", spec.comments);
        for l in &spec.libs {
            out.push_str(&format!("over{l}={:?};", self.shadow[*l]));
        }
        for l in self.loaded_libs(n) {
            out.push_str(&format!("lib{l}={}+{};", self.lib_value[l], self.lib_comments[l]));
        }
        for d in &spec.data {
            out.push_str(&format!("data{d}={};", self.data_value[*d]));
        }
        for o in &spec.opts {
            out.push_str(&format!("opt{o}={};", self.opt_exists[*o]));
        }
        if spec.globs {
            out.push_str(&format!("plugins={:?};", self.plugin_exists));
        }
        out
    }

    fn pick_mutation(&self, rng: &mut Rng) -> Mutation {
        loop {
            let m = match rng.below(12) {
                0 => Mutation::EditLib(rng.below(LIBS)),
                1 => Mutation::CommentLib(rng.below(LIBS)),
                2 => Mutation::RewriteLibUnchanged(rng.below(LIBS)),
                3 => Mutation::EditData(rng.below(DATA)),
                4 => Mutation::ToggleOpt(rng.below(OPTS)),
                5 => Mutation::EditOptContents(rng.below(OPTS)),
                6 => Mutation::TogglePlugin(rng.below(PLUGINS)),
                7 => Mutation::EditPluginContents(rng.below(PLUGINS)),
                8 => {
                    let candidates = self.shadowable();
                    Mutation::ToggleShadow(candidates[rng.below(candidates.len())])
                }
                9 => Mutation::EditShadow(rng.below(LIBS)),
                10 => Mutation::CommentSpec(rng.below(SPECS)),
                _ => Mutation::EditUnrelated,
            };
            let possible = match m {
                Mutation::EditOptContents(k) => self.opt_exists[k],
                Mutation::EditPluginContents(p) => self.plugin_exists[p],
                Mutation::EditShadow(i) => self.shadow[i].is_some(),
                _ => true,
            };
            if possible {
                return m;
            }
        }
    }

    /// Apply a mutation and return the spec files that must re-run: those
    /// whose last run consulted something the mutation changed.
    fn apply(&mut self, m: &Mutation, rng: &mut Rng) -> BTreeSet<usize> {
        let all = 0..SPECS;
        let fresh = |old: u64, rng: &mut Rng| -> u64 {
            // Same number of digits, so the file's size does not change.
            loop {
                let v = rng.next() % 90 + 10;
                if v != old {
                    return v;
                }
            }
        };
        match *m {
            Mutation::EditLib(i) | Mutation::CommentLib(i) | Mutation::RewriteLibUnchanged(i) => {
                let affected: BTreeSet<usize> = match m {
                    Mutation::RewriteLibUnchanged(_) => BTreeSet::new(),
                    _ => all.filter(|n| self.loaded_libs(*n).contains(&i)).collect(),
                };
                match m {
                    Mutation::EditLib(_) => self.lib_value[i] = fresh(self.lib_value[i], rng),
                    Mutation::CommentLib(_) => self.lib_comments[i] += 1,
                    _ => {}
                }
                self.write_lib(i);
                affected
            }
            Mutation::EditData(k) => {
                self.data_value[k] = fresh(self.data_value[k], rng);
                self.write(&format!("data/d{k}.txt"), &format!("{}\n", self.data_value[k]));
                all.filter(|n| self.specs[*n].data.contains(&k)).collect()
            }
            Mutation::ToggleOpt(k) => {
                self.opt_exists[k] = !self.opt_exists[k];
                self.sync(&format!("opt/o{k}.rb"), self.opt_exists[k], "# optional\n");
                all.filter(|n| self.specs[*n].opts.contains(&k)).collect()
            }
            Mutation::EditOptContents(k) => {
                // Specs only ask whether the file exists.
                self.write(&format!("opt/o{k}.rb"), &format!("# optional {}\n", rng.next()));
                BTreeSet::new()
            }
            Mutation::TogglePlugin(p) => {
                self.plugin_exists[p] = !self.plugin_exists[p];
                self.sync(&format!("plugins/p{p}.txt"), self.plugin_exists[p], "plugin\n");
                all.filter(|n| self.specs[*n].globs).collect()
            }
            Mutation::EditPluginContents(p) => {
                // Specs only count the directory's entries.
                self.write(&format!("plugins/p{p}.txt"), &format!("plugin {}\n", rng.next()));
                BTreeSet::new()
            }
            Mutation::ToggleShadow(i) | Mutation::EditShadow(i) => {
                self.shadow[i] = match (m, self.shadow[i]) {
                    (Mutation::ToggleShadow(_), Some(_)) => None,
                    (_, old) => Some(fresh(old.unwrap_or(0) % 100, rng) + 9000),
                };
                self.write_shadow(i);
                // Every spec that requires the lib by name looked in over/.
                all.filter(|n| self.specs[*n].libs.contains(&i)).collect()
            }
            Mutation::CommentSpec(n) => {
                self.specs[n].comments += 1;
                self.write_spec(n);
                BTreeSet::from([n])
            }
            Mutation::EditUnrelated => {
                self.write("unrelated.txt", &format!("{}\n", rng.next()));
                BTreeSet::new()
            }
        }
    }
}

const HELPER: &str = "$LOAD_PATH.unshift File.expand_path('../lib', __dir__)\n\
                      $LOAD_PATH.unshift File.expand_path('../over', __dir__)\n";

fn runner() -> Vec<String> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    vec![
        "ruby".into(),
        format!("-I{}", repo.join("lib").display()),
        repo.join("exe/lazy-rspec-runner").display().to_string(),
    ]
}

const RSPEC_ARGS: [&str; 5] = ["--no-color", "--order", "defined", "--format", "documentation"];

fn examples(stdout: &str) -> String {
    stdout.lines().filter(|l| !l.starts_with("Finished in")).collect::<Vec<_>>().join("\n")
}

/// Run through the cache. Returns the examples printed and how many spec
/// files were actually run.
fn cached_run(dir: &Path) -> (String, usize) {
    let out = Command::new(BIN)
        .args(["run", "--runner", &runner().join(" "), "--"])
        .args(RSPEC_ARGS)
        .current_dir(dir)
        .env("PWD", dir)
        .env_remove("SPEC_OPTS")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "cached run failed\n{stdout}\n{stderr}");
    assert!(!stderr.contains("warning"), "the supervisor reported a problem:\n{stderr}");
    let summary = stderr.lines().find(|l| l.contains("spec file")).expect("summary line");
    assert!(!summary.contains("not cached"), "{summary}");
    let head = &summary[..summary.find(" run").unwrap()];
    (examples(&stdout), head.split_whitespace().last().unwrap().parse().unwrap())
}

/// Run every spec file from scratch, with no supervisor and no cache.
fn fresh_run(dir: &Path) -> String {
    let cmd = runner();
    let out = Command::new(&cmd[0])
        .args(&cmd[1..])
        .args(RSPEC_ARGS)
        .current_dir(dir)
        .env_remove("SPEC_OPTS")
        .env_remove("LAZY_RSPEC_RUN_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "fresh run failed\n{}", String::from_utf8_lossy(&out.stdout));
    examples(&String::from_utf8_lossy(&out.stdout))
}

fn check(seed: u64, steps: usize) {
    let have_rspec = Command::new("ruby")
        .args(["-e", "require 'rspec/core'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !have_rspec {
        skip("no ruby with rspec-core");
        return;
    }
    let mut rng = Rng(seed);
    let mut project = Project::generate(&seed.to_string(), &mut rng);

    let (first, ran) = cached_run(&project.dir);
    assert_eq!(ran, SPECS);
    assert_eq!(first, fresh_run(&project.dir));
    let mut seen: Vec<HashSet<String>> =
        (0..SPECS).map(|n| HashSet::from([project.fingerprint(n)])).collect();

    let (mut total_rerun, mut total_reverted) = (0, 0);
    for step in 0..steps {
        let mutation = project.pick_mutation(&mut rng);
        let affected = project.apply(&mutation, &mut rng);
        // Of the affected specs, those now in a state already recorded are
        // served from cache; the rest must run.
        let expected: BTreeSet<usize> =
            (0..SPECS).filter(|n| seen[*n].insert(project.fingerprint(*n))).collect();
        let context = format!("seed {seed}, step {step}, {mutation:?}, expected re-runs {expected:?}");
        assert!(expected.is_subset(&affected), "the test's own graph is inconsistent: {context}");

        let (cached, ran) = cached_run(&project.dir);
        assert_eq!(cached, fresh_run(&project.dir), "stale result served from cache: {context}");
        assert_eq!(ran, expected.len(), "wrong number of spec files re-run: {context}");
        total_rerun += ran;
        total_reverted += affected.len() - expected.len();
    }
    // Guard against a generator so sparse that nothing is ever exercised.
    assert!(total_rerun > steps / 2, "only {total_rerun} re-runs over {steps} mutations");
    eprintln!("seed {seed:#x}: {total_rerun} re-runs, {total_reverted} served by an earlier trace");
}

#[test]
fn random_mutations_seed_1() {
    check(0x9E37_79B9_7F4A_7C15, 30);
}

#[test]
fn random_mutations_seed_2() {
    check(0x0123_4567_89AB_CDEF, 30);
}

#[test]
fn random_mutations_seed_3() {
    check(0xDEAD_BEEF_CAFE_F00D, 30);
}

/// A longer soak over fresh seeds. Run with:
/// `cargo test --test soundness -- --ignored`
#[test]
#[ignore = "takes a few minutes"]
fn random_mutations_soak() {
    let mut seeds = Rng(0x5EED_5EED_5EED_5EED);
    for _ in 0..12 {
        check(seeds.next(), 40);
    }
}
