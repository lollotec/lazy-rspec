//! End-to-end tests of `lazy-rspec run`: which spec files are skipped, and
//! which are run again, as the project changes.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_lazy-rspec");

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
    /// Spec files whose cached result was replayed.
    cached: usize,
    /// Spec files that were actually run.
    ran: usize,
}

impl Outcome {
    /// The spec helper prints this when it is loaded.
    fn booted(&self) -> bool {
        self.stdout.contains("BOOT")
    }
}

fn have_rspec() -> bool {
    let ok = Command::new("ruby")
        .args(["-e", "require 'rspec/core'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("skipping: no ruby with rspec-core");
    }
    ok
}

fn write(dir: &Path, path: &str, contents: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

const HELPER: &str = "$LOAD_PATH.unshift File.expand_path('../lib', __dir__)\n\
                      $LOAD_PATH.unshift File.expand_path('../override', __dir__)\n\
                      puts 'BOOT'\n";
const CALC: &str = "class Calc; def add(a, b) = a + b; end\n";
const CALC_SPEC: &str = "require 'spec_helper'\nrequire 'calc'\n\
                         RSpec.describe(Calc) { it('adds') { expect(Calc.new.add(1, 2)).to eq(3) } }\n";
const GREETER: &str = "class Greeter; def hi = File.read('config/greeting.txt').strip; end\n";
const GREETER_SPEC: &str = "require 'spec_helper'\nrequire 'greeter'\n\
                            RSpec.describe(Greeter) do\n  it('greets') { expect(Greeter.new.hi).to eq('hello') }\n  \
                            it('is pending') { pending 'later'; raise 'no' }\nend\n";

/// A small project with two spec files that share a helper.
fn project(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("run-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    write(&dir, "spec/spec_helper.rb", HELPER);
    write(&dir, "lib/calc.rb", CALC);
    write(&dir, "spec/calc_spec.rb", CALC_SPEC);
    write(&dir, "lib/greeter.rb", GREETER);
    write(&dir, "config/greeting.txt", "hello\n");
    write(&dir, "spec/greeter_spec.rb", GREETER_SPEC);
    write(&dir, "override/.keep", "");
    dir
}

fn run(dir: &Path, rspec_args: &[&str]) -> Outcome {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let runner = format!(
        "ruby -I{} {}",
        repo.join("lib").display(),
        repo.join("exe/lazy-rspec-runner").display()
    );
    let out = Command::new(BIN)
        .args(["run", "--runner", &runner, "--", "--no-color", "--order", "defined"])
        .args(rspec_args)
        .current_dir(dir)
        .env("PWD", dir)
        .env_remove("SPEC_OPTS")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let summary = stderr
        .lines()
        .find(|l| l.starts_with("lazy-rspec: ") && l.contains("spec file"))
        .unwrap_or_else(|| panic!("no summary line.\nstdout:\n{stdout}\nstderr:\n{stderr}"));
    let number_before = |word: &str| -> usize {
        let head = &summary[..summary.find(word).unwrap()];
        head.split_whitespace().last().unwrap().parse().unwrap()
    };
    Outcome {
        code: out.status.code().unwrap(),
        cached: number_before(" unchanged"),
        ran: number_before(" run"),
        stdout,
        stderr,
    }
}

/// Strip the timings, which differ between any two runs.
fn without_timings(output: &str) -> String {
    output.lines().filter(|l| !l.starts_with("Finished in") && *l != "BOOT").collect::<Vec<_>>().join("\n")
}

#[test]
fn an_unchanged_project_replays_everything_without_booting() {
    if !have_rspec() {
        return;
    }
    let dir = project("warm");
    let cold = run(&dir, &[]);
    assert_eq!((cold.code, cold.cached, cold.ran), (0, 0, 2), "{}", cold.stderr);
    assert!(cold.booted());
    assert!(cold.stdout.contains("3 examples, 0 failures, 1 pending"));

    let warm = run(&dir, &[]);
    assert_eq!((warm.code, warm.cached, warm.ran), (0, 2, 0), "{}", warm.stderr);
    assert!(!warm.booted(), "nothing to run, so the helper is never loaded");
    assert_eq!(without_timings(&warm.stdout), without_timings(&cold.stdout));

    // Cached results go through the real reporter, so any formatter works.
    let doc = run(&dir, &["--format", "documentation"]);
    assert_eq!((doc.cached, doc.ran), (2, 0));
    assert!(doc.stdout.contains("Greeter\n  greets\n  is pending (PENDING: later)"), "{}", doc.stdout);
}

#[test]
fn editing_an_input_reruns_only_the_specs_that_consulted_it() {
    if !have_rspec() {
        return;
    }
    let dir = project("edit");
    run(&dir, &[]);

    // A Ruby file required by one spec.
    write(&dir, "lib/calc.rb", "class Calc; def add(a, b) = b + a; end\n");
    let r = run(&dir, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 1, 1), "{}", r.stderr);

    // A data file read at run time by the other.
    write(&dir, "config/greeting.txt", "hello \n");
    let r = run(&dir, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 1, 1), "{}", r.stderr);

    // The spec file itself.
    write(&dir, "spec/calc_spec.rb", &CALC_SPEC.replace("'adds'", "'still adds'"));
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (1, 1), "{}", r.stderr);

    // A file nothing reads.
    write(&dir, "README.md", "unrelated\n");
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
}

#[test]
fn editing_the_helper_reruns_everything() {
    if !have_rspec() {
        return;
    }
    let dir = project("prelude");
    run(&dir, &[]);
    write(&dir, "spec/spec_helper.rb", &format!("{HELPER}# changed\n"));
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (0, 2), "{}", r.stderr);
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
}

#[test]
fn a_file_that_newly_shadows_a_require_invalidates_the_spec() {
    if !have_rspec() {
        return;
    }
    let dir = project("shadow");
    run(&dir, &[]);
    // `override/` is ahead of `lib/` on the load path. The spec looked for
    // override/calc.rb, did not find it, and loaded lib/calc.rb instead.
    write(&dir, "override/calc.rb", "class Calc; def add(a, b) = 0; end\n");
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (1, 1), "{}", r.stderr);
    assert_eq!(r.code, 1, "the shadowing file breaks the spec");
    assert!(r.stdout.contains("1 failure"));
}

#[test]
fn a_directory_that_newly_appears_on_the_load_path_reruns_what_probed_for_it() {
    if !have_rspec() {
        return;
    }
    let dir = project("newdir");
    std::fs::remove_dir_all(dir.join("override")).unwrap();
    run(&dir, &[]);
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
    // Every require searched the missing directory, so every spec saw it.
    write(&dir, "override/.keep", "");
    let r = run(&dir, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 0, 2), "{}", r.stderr);
}

#[test]
fn failures_are_never_cached() {
    if !have_rspec() {
        return;
    }
    let dir = project("failing");
    write(&dir, "config/greeting.txt", "goodbye\n");
    for _ in 0..2 {
        let r = run(&dir, &[]);
        assert_eq!((r.code, r.cached), (1, usize::from(r.ran == 1)), "{}", r.stderr);
        assert!(r.stdout.contains("rspec ./spec/greeter_spec.rb:4 # Greeter greets"));
    }
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (1, 1), "the passing file is cached, the failing one runs again");

    write(&dir, "config/greeting.txt", "hello\n");
    let fixed = run(&dir, &[]);
    assert_eq!((fixed.code, fixed.cached, fixed.ran), (0, 1, 1), "{}", fixed.stderr);
    let r = run(&dir, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 2, 0), "{}", r.stderr);
}

#[test]
fn returning_to_an_earlier_state_hits_the_cache_again() {
    if !have_rspec() {
        return;
    }
    let dir = project("revert");
    run(&dir, &[]);
    write(&dir, "lib/calc.rb", "class Calc; def add(a, b) = b + a; end\n");
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (1, 1));
    // Like switching back to a branch that was already tested.
    write(&dir, "lib/calc.rb", CALC);
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
}

#[test]
fn adding_a_spec_file_runs_only_the_new_file() {
    if !have_rspec() {
        return;
    }
    let dir = project("added");
    run(&dir, &[]);
    write(&dir, "spec/new_spec.rb", "require 'spec_helper'\nRSpec.describe('new') { it('works') { } }\n");
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 1), "{}", r.stderr);
    assert!(r.stdout.contains("4 examples, 0 failures, 1 pending"));

    // Selecting a subset still uses results cached by the full run.
    let r = run(&dir, &["spec/calc_spec.rb"]);
    assert_eq!((r.cached, r.ran), (1, 0), "{}", r.stderr);
}

#[test]
fn filtered_runs_are_neither_cached_nor_served_from_cache() {
    if !have_rspec() {
        return;
    }
    let dir = project("filtered");
    let r = run(&dir, &["spec/greeter_spec.rb:4"]);
    assert_eq!((r.cached, r.ran), (0, 1));
    assert!(r.stderr.contains("caching is off for this run"), "{}", r.stderr);
    assert!(r.stdout.contains("1 example, 0 failures"));

    // The partial result above must not stand in for the whole file.
    let full = run(&dir, &[]);
    assert_eq!((full.cached, full.ran), (0, 2), "{}", full.stderr);

    let r = run(&dir, &["spec/greeter_spec.rb:4"]);
    assert_eq!((r.cached, r.ran), (0, 1), "a filtered run always runs");
    assert!(r.stdout.contains("1 example, 0 failures"));
}

#[test]
fn a_changed_lockfile_reruns_everything() {
    if !have_rspec() {
        return;
    }
    let dir = project("lockfile");
    write(&dir, "Gemfile.lock", "GEM\n  specs:\n    rspec (3.13.0)\n");
    run(&dir, &[]);
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
    write(&dir, "Gemfile.lock", "GEM\n  specs:\n    rspec (3.13.2)\n");
    let r = run(&dir, &[]);
    assert_eq!((r.cached, r.ran), (0, 2), "{}", r.stderr);
}

#[test]
fn a_spec_that_modifies_its_own_input_is_not_cached() {
    if !have_rspec() {
        return;
    }
    let dir = project("unstable");
    write(&dir, "counter.txt", "0\n");
    write(
        &dir,
        "spec/counter_spec.rb",
        "require 'spec_helper'\nRSpec.describe('counter') do\n  it('counts') do\n    \
         n = File.read('counter.txt').to_i\n    File.write('counter.txt', \"#{n + 1}\\n\")\n  end\nend\n",
    );
    let first = run(&dir, &[]);
    assert_eq!((first.code, first.ran), (0, 3));
    assert!(first.stderr.contains("1 not cached because an input changed"), "{}", first.stderr);
    let second = run(&dir, &[]);
    assert_eq!((second.cached, second.ran), (2, 1), "{}", second.stderr);
    assert_eq!(std::fs::read_to_string(dir.join("counter.txt")).unwrap(), "2\n");
}
