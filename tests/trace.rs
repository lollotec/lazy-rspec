//! End-to-end tests: run real programs under the tracer and check the report.

use std::collections::BTreeMap;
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

#[derive(Debug, Default, Clone, PartialEq)]
struct Scope {
    set_hash: String,
    /// path -> (kind, digest, flags)
    inputs: BTreeMap<String, (String, String, String)>,
    outputs: Vec<String>,
}

type Report = BTreeMap<String, Scope>;

fn parse(text: &str) -> Report {
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("lazy-rspec-trace\t1"));
    let mut report = Report::new();
    let mut current = String::new();
    for line in lines {
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "S" => {
                current = f[1].to_string();
                let scope = Scope { set_hash: f[2].to_string(), ..Default::default() };
                assert!(report.insert(current.clone(), scope).is_none(), "duplicate scope {current}");
            }
            "P" => {
                let entry = (f[1].to_string(), f[2].to_string(), f[3].to_string());
                report.get_mut(&current).unwrap().inputs.insert(f[4].to_string(), entry);
            }
            "O" => report.get_mut(&current).unwrap().outputs.push(f[1].to_string()),
            other => panic!("unexpected line type {other}"),
        }
    }
    for scope in report.values() {
        assert_eq!(scope.set_hash.len(), 64);
    }
    report
}

/// A fresh project directory populated with `files` (path, contents).
fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    for (path, contents) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }
    dir
}

fn trace(dir: &Path, cmd: &[&str]) -> (i32, Report) {
    let status =
        Command::new(BIN).arg("trace").arg("--").args(cmd).current_dir(dir).env("PWD", dir).status().unwrap();
    let text = std::fs::read_to_string(dir.join(".lazy-rspec/last-trace")).unwrap();
    (status.code().unwrap(), parse(&text))
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn kind<'a>(scope: &'a Scope, path: &str) -> &'a str {
    scope.inputs.get(path).map(|e| e.0.as_str()).unwrap_or("<not recorded>")
}

#[test]
fn records_reads_probes_listings_and_outputs() {
    let dir = project("shell", &[("a.txt", "hello\n"), ("sub/x", "x\n")]);
    let (code, report) =
        trace(&dir, &["sh", "-c", "cat a.txt; test -e missing; ls sub; echo o > out.txt; exit 3"]);
    assert_eq!(code, 3, "the command's exit status is passed through");
    let root = &report[""];
    assert_eq!(kind(root, "a.txt"), "file");
    assert_eq!(root.inputs["a.txt"].1, blake3_hex(b"hello\n"));
    assert_eq!(kind(root, "missing"), "absent");
    assert_eq!(kind(root, "sub"), "dir");
    assert_eq!(root.outputs, vec!["out.txt"]);
    assert!(!root.inputs.contains_key("out.txt"), "written files are not inputs");
    assert!(root.inputs.keys().all(|p| !p.starts_with('/')), "paths are project-relative");
}

fn blake3_hex(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

#[test]
fn set_hash_changes_exactly_when_an_input_changes() {
    let dir = project("change", &[("a.txt", "one\n"), ("b.txt", "b\n"), ("sub/x", "")]);
    let cmd = ["sh", "-c", "cat a.txt; test -e missing; ls sub"];
    let (_, first) = trace(&dir, &cmd);
    let (_, again) = trace(&dir, &cmd);
    assert_eq!(first, again, "an unchanged tree gives an identical report");

    std::fs::write(dir.join("b.txt"), "changed\n").unwrap();
    let (_, unrelated) = trace(&dir, &cmd);
    assert_eq!(first[""].set_hash, unrelated[""].set_hash, "b.txt was never consulted");

    // Same size, written immediately: the stat cache must not hide this.
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    let (_, edited) = trace(&dir, &cmd);
    assert_ne!(first[""].set_hash, edited[""].set_hash);

    std::fs::write(dir.join("missing"), "").unwrap();
    let (_, appeared) = trace(&dir, &cmd);
    assert_ne!(edited[""].set_hash, appeared[""].set_hash, "a failed lookup now succeeds");
    assert_eq!(kind(&appeared[""], "missing"), "file-exists");

    // The file is only tested for existence, so its contents do not matter.
    std::fs::write(dir.join("missing"), "contents").unwrap();
    let (_, rewritten) = trace(&dir, &cmd);
    assert_eq!(appeared[""].set_hash, rewritten[""].set_hash);

    std::fs::write(dir.join("sub/new"), "").unwrap();
    let (_, listed) = trace(&dir, &cmd);
    assert_ne!(appeared[""].set_hash, listed[""].set_hash, "a listed directory gained an entry");
}

#[test]
fn the_root_scope_stops_recording_at_prelude_end() {
    let dir = project("prelude", &[("boot.txt", "b"), ("later.txt", "l"), ("child.txt", "c")]);
    let script = "cat boot.txt; test -e /.lazy-rspec/mark/prelude-end; cat later.txt; \
                  (test -e /.lazy-rspec/mark/begin/one; cat child.txt); \
                  test -e /.lazy-rspec/mark/end/one";
    let (_, report) = trace(&dir, &["sh", "-c", script]);
    assert_eq!(kind(&report[""], "boot.txt"), "file");
    assert!(!report[""].inputs.contains_key("later.txt"));
    assert_eq!(kind(&report["one"], "child.txt"), "file", "scopes still work afterwards");
}

#[test]
fn ignored_paths_are_not_recorded() {
    let dir = project("ignore", &[("tmp/cache", "c"), ("log/test.log", "l"), ("keep.txt", "k")]);
    let (_, report) = trace(&dir, &["sh", "-c", "cat tmp/cache log/test.log keep.txt; ls ."]);
    let root = &report[""];
    assert_eq!(kind(root, "keep.txt"), "file");
    assert!(root.inputs.keys().all(|p| !p.starts_with("tmp") && !p.starts_with("log")));

    // The root listing must not change when an ignored directory appears.
    let before = root.inputs["."].clone();
    std::fs::create_dir(dir.join("coverage")).unwrap();
    let (_, report) = trace(&dir, &["sh", "-c", "cat tmp/cache log/test.log keep.txt; ls ."]);
    assert_eq!(report[""].inputs["."], before);
}

#[test]
fn symlinks_hash_their_target_and_their_destination() {
    let dir = project("symlink", &[("real.txt", "one\n"), ("other.txt", "one\n")]);
    std::os::unix::fs::symlink("real.txt", dir.join("link.txt")).unwrap();
    let (_, first) = trace(&dir, &["cat", "link.txt"]);
    assert_eq!(kind(&first[""], "link.txt"), "file");

    std::fs::write(dir.join("real.txt"), "two\n").unwrap();
    let (_, edited) = trace(&dir, &["cat", "link.txt"]);
    assert_ne!(first[""].set_hash, edited[""].set_hash, "the destination's contents changed");

    std::fs::remove_file(dir.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("other.txt", dir.join("link.txt")).unwrap();
    std::fs::write(dir.join("real.txt"), "one\n").unwrap();
    let (_, retargeted) = trace(&dir, &["cat", "link.txt"]);
    assert_ne!(first[""].set_hash, retargeted[""].set_hash, "the link points somewhere else");
}

#[test]
fn understands_syscall_variants_threads_and_scopes() {
    if !have("cc") {
        skip("no C compiler");
        return;
    }
    let files = [
        ("sub/inner.txt", "i"),
        ("viaopenat2.txt", "v"),
        ("up.txt", "u"),
        ("sub/rel.txt", "r"),
        ("sub/thread.txt", "t"),
        ("sub/child.txt", "c"),
        ("sub/after.txt", "a"),
    ];
    let dir = project("syscalls", &files);
    let exe = dir.join(".lazy-rspec-test-bin");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/syscalls.c");
    let cc = Command::new("cc").args(["-O0", "-pthread", "-o"]).arg(&exe).arg(&fixture).status().unwrap();
    assert!(cc.success());

    let (code, report) = trace(&dir, &[exe.to_str().unwrap()]);
    assert_eq!(code, 0, "fixture step failed");

    let root = &report[""];
    assert_eq!(kind(root, "sub"), "dir");
    assert_eq!(kind(root, "sub/inner.txt"), "file", "dirfd-relative openat");
    assert_eq!(kind(root, "viaopenat2.txt"), "file", "openat2");
    assert_eq!(kind(root, "statx-missing"), "absent", "failed statx");
    assert_eq!(kind(root, "up.txt"), "file", "`..` after chdir");
    assert_eq!(kind(root, "sub/rel.txt"), "file", "relative to the new cwd");
    assert_eq!(kind(root, "sub/acc.txt"), "absent", "failed access");
    assert_eq!(kind(root, "sub/thread.txt"), "file", "opened on another thread");
    assert_eq!(kind(root, "sub/after.txt"), "file", "parent stays in the root scope");
    assert!(!root.inputs.contains_key("sub/child.txt"), "belongs to the child's scope");
    let mut outputs = root.outputs.clone();
    outputs.sort();
    assert_eq!(outputs, vec!["out2.txt", "sub/out.txt"]);

    let child = &report["child-one"];
    let paths: Vec<&str> = child.inputs.keys().map(|s| s.as_str()).collect();
    assert_eq!(paths, vec!["sub/child.txt"]);
}

#[test]
fn attributes_ruby_loads_to_the_forked_child_that_made_them() {
    if !have("ruby") {
        skip("no ruby");
        return;
    }
    let main = r#"
require_relative "lib/helper"
require "yaml"
YAML.load_file("config/settings.yml")
%w[a b].each do |name|
  label = "spec/#{name}_spec.rb"
  pid = fork do
    File.exist?("/.lazy-rspec/mark/begin/#{label}")
    load label
    system("cat data/#{name}.txt > /dev/null") or exit 1
  end
  Process.wait(pid)
  exit 1 unless $?.success?
  File.exist?("/.lazy-rspec/mark/end/#{label}")
end
"#;
    let files = [
        ("main.rb", main),
        ("lib/helper.rb", "HELPER = 1\n"),
        ("lib/a.rb", "A = 1\n"),
        ("lib/b.rb", "B = 1\n"),
        ("config/settings.yml", "key: value\n"),
        ("spec/a_spec.rb", "require_relative '../lib/a'\n"),
        ("spec/b_spec.rb", "require_relative '../lib/b'\nFile.exist?('lib/optional.rb')\n"),
        ("data/a.txt", "a\n"),
        ("data/b.txt", "b\n"),
    ];
    let dir = project("ruby", &files);
    let (code, first) = trace(&dir, &["ruby", "main.rb"]);
    assert_eq!(code, 0);

    let root = &first[""];
    for p in ["main.rb", "lib/helper.rb", "config/settings.yml"] {
        assert_eq!(kind(root, p), "file", "{p} is loaded before any fork");
    }
    for p in ["lib/a.rb", "lib/b.rb", "spec/a_spec.rb", "data/a.txt"] {
        assert!(!root.inputs.contains_key(p), "{p} must not leak into the root scope");
    }

    let a = &first["spec/a_spec.rb"];
    for p in ["spec/a_spec.rb", "lib/a.rb", "data/a.txt"] {
        assert_eq!(kind(a, p), "file", "{p} in scope a");
    }
    assert!(!a.inputs.contains_key("lib/b.rb"));
    assert!(!a.inputs.contains_key("data/b.txt"));

    let b = &first["spec/b_spec.rb"];
    for p in ["spec/b_spec.rb", "lib/b.rb", "data/b.txt"] {
        assert_eq!(kind(b, p), "file", "{p} in scope b");
    }
    assert_eq!(kind(b, "lib/optional.rb"), "absent");
    assert!(!b.inputs.contains_key("lib/a.rb"));

    // Editing one library invalidates only the scope that loaded it.
    std::fs::write(dir.join("lib/a.rb"), "A = 2\n").unwrap();
    let (_, second) = trace(&dir, &["ruby", "main.rb"]);
    assert_ne!(first["spec/a_spec.rb"].set_hash, second["spec/a_spec.rb"].set_hash);
    assert_eq!(first["spec/b_spec.rb"].set_hash, second["spec/b_spec.rb"].set_hash);
    assert_eq!(first[""].set_hash, second[""].set_hash);

    // A file that scope b probed for and did not find now exists.
    std::fs::write(dir.join("lib/optional.rb"), "").unwrap();
    let (_, third) = trace(&dir, &["ruby", "main.rb"]);
    assert_ne!(second["spec/b_spec.rb"].set_hash, third["spec/b_spec.rb"].set_hash);
    assert_eq!(second["spec/a_spec.rb"].set_hash, third["spec/a_spec.rb"].set_hash);
}

#[test]
fn reports_a_command_that_cannot_be_run() {
    let dir = project("missing-cmd", &[]);
    let (code, _) = trace(&dir, &["/definitely/not/a/command"]);
    assert_eq!(code, 127);
}

#[test]
fn attributes_rspec_files_run_by_the_fork_server() {
    let have_rspec = Command::new("ruby")
        .args(["-e", "require 'rspec/core'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !have_rspec {
        skip("no ruby with rspec-core");
        return;
    }
    let files = [
        ("lib/calc.rb", "class Calc; def add(a, b) = a + b; end\n"),
        ("lib/greeter.rb", "class Greeter; def hi = File.read('config/greeting.txt').strip; end\n"),
        ("config/greeting.txt", "hello\n"),
        ("spec/spec_helper.rb", "$LOAD_PATH.unshift File.expand_path('../lib', __dir__)\nrequire 'shared_setup'\n"),
        ("lib/shared_setup.rb", "SETUP = true\n"),
        (
            "spec/calc_spec.rb",
            "require 'spec_helper'\nrequire 'calc'\nRSpec.describe(Calc) { it('adds') { expect(Calc.new.add(1, 2)).to eq(3) } }\n",
        ),
        (
            "spec/greeter_spec.rb",
            "require 'spec_helper'\nrequire 'greeter'\nRSpec.describe(Greeter) { it('greets') { expect(Greeter.new.hi).to eq('hello') } }\n",
        ),
    ];
    let dir = project("rspec", &files);
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib = format!("-I{}", repo.join("lib").display());
    let runner = repo.join("exe/lazy-rspec-runner");
    let cmd = ["ruby", &lib, runner.to_str().unwrap(), "--order", "defined"];

    let (code, first) = trace(&dir, &cmd);
    assert_eq!(code, 0, "the suite passes");

    let prelude = &first[""];
    assert_eq!(kind(prelude, "spec/spec_helper.rb"), "file");
    assert_eq!(kind(prelude, "lib/shared_setup.rb"), "file");
    // Globbing for spec files happens while the root scope is paused: which
    // files were selected is not an input to any of them.
    assert_eq!(kind(prelude, "spec"), "dir-exists");
    for p in ["lib/calc.rb", "lib/greeter.rb", "config/greeting.txt", "spec/calc_spec.rb"] {
        assert!(!prelude.inputs.contains_key(p), "{p} must not be in the prelude");
    }

    let calc = &first["spec/calc_spec.rb"];
    assert_eq!(kind(calc, "spec/calc_spec.rb"), "file");
    assert_eq!(kind(calc, "lib/calc.rb"), "file");
    assert!(!calc.inputs.contains_key("lib/greeter.rb"));
    assert!(!calc.inputs.contains_key("config/greeting.txt"));

    let greeter = &first["spec/greeter_spec.rb"];
    assert_eq!(kind(greeter, "lib/greeter.rb"), "file");
    assert_eq!(kind(greeter, "config/greeting.txt"), "file", "a non-Ruby input read at run time");
    assert!(!greeter.inputs.contains_key("lib/calc.rb"));

    // A data file read by one spec invalidates only that spec. The suite now
    // fails, and the trace is still complete.
    std::fs::write(dir.join("config/greeting.txt"), "goodbye\n").unwrap();
    let (code, second) = trace(&dir, &cmd);
    assert_eq!(code, 1);
    assert_ne!(first["spec/greeter_spec.rb"].set_hash, second["spec/greeter_spec.rb"].set_hash);
    assert_eq!(first["spec/calc_spec.rb"].set_hash, second["spec/calc_spec.rb"].set_hash);
    assert_eq!(first[""].set_hash, second[""].set_hash);

    // Editing a spec file invalidates that file, not the prelude that globbed it.
    let edited = "require 'spec_helper'\nrequire 'calc'\nRSpec.describe(Calc) { it('still adds') { expect(Calc.new.add(2, 2)).to eq(4) } }\n";
    std::fs::write(dir.join("spec/calc_spec.rb"), edited).unwrap();
    let (_, edited_run) = trace(&dir, &cmd);
    assert_ne!(second["spec/calc_spec.rb"].set_hash, edited_run["spec/calc_spec.rb"].set_hash);
    assert_eq!(second[""].set_hash, edited_run[""].set_hash);
    let second = edited_run;

    // A file loaded by the helper is shared: it changes the prelude only.
    std::fs::write(dir.join("lib/shared_setup.rb"), "SETUP = :changed\n").unwrap();
    let (_, third) = trace(&dir, &cmd);
    assert_ne!(second[""].set_hash, third[""].set_hash);
    assert_eq!(second["spec/calc_spec.rb"].set_hash, third["spec/calc_spec.rb"].set_hash);
}

/// Compile a C fixture into the project directory and return its path.
fn compile_fixture(dir: &Path, name: &str) -> PathBuf {
    let exe = dir.join(".lazy-rspec-test-bin");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let cc = Command::new("cc").args(["-O0", "-pthread", "-o"]).arg(&exe).arg(&source).status().unwrap();
    assert!(cc.success());
    exe
}

#[test]
fn notifications_repeated_after_a_signal_are_handled_once() {
    if !have("cc") {
        skip("no C compiler");
        return;
    }
    // A signal that lands while a traced syscall waits for the supervisor
    // makes the kernel restart the syscall, so the supervisor is notified
    // again. Scopes must still open once and close once, and each must hold
    // exactly its own accesses.
    let files: Vec<(String, String)> = (0..20).map(|i| (format!("data/{i}.txt"), format!("{i}\n"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let dir = project("signals", &refs);
    let exe = compile_fixture(&dir, "signals.c");

    let (code, report) = trace(&dir, &[exe.to_str().unwrap()]);
    assert_eq!(code, 0, "a traced syscall failed, or a child crashed");
    // `parse` has already rejected any scope reported twice.
    assert_eq!(report.len(), 21, "twenty scopes and the root: {:?}", report.keys());
    for i in 0..20 {
        let scope = &report[&format!("scope-{i}")];
        assert_eq!(kind(scope, &format!("data/{i}.txt")), "file");
        assert_eq!(kind(scope, &format!("missing-{i}")), "absent");
        assert_eq!(scope.inputs.len(), 2, "scope {i}: {:?}", scope.inputs.keys());
    }
}
