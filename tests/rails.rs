//! End-to-end test against a small Rails app. Needs the `rails`,
//! `rspec-rails` and `sqlite3` gems installed for the default `ruby`.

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

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
    cached: usize,
    ran: usize,
}

fn have_rails() -> bool {
    let ok = Command::new("ruby")
        .args(["-e", "require 'rails/all'; require 'rspec/rails'; require 'sqlite3'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        skip("rails, rspec-rails and sqlite3 are not all installed");
    }
    ok
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn app() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("rails-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_tree(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rails_app"), &dir);
    std::fs::canonicalize(&dir).unwrap()
}

fn run(dir: &Path) -> Outcome {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let runner =
        format!("ruby -I{} {}", repo.join("lib").display(), repo.join("exe/lazy-rspec-runner").display());
    let out = Command::new(BIN)
        .args(["run", "--runner", &runner, "--", "--no-color", "--order", "defined"])
        .current_dir(dir)
        .env("PWD", dir)
        // The generated test environment turns eager loading on under CI.
        .env("CI", "1")
        .env_remove("SPEC_OPTS")
        .env_remove("BUNDLE_GEMFILE")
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

fn append(dir: &Path, path: &str, text: &str) {
    let p = dir.join(path);
    let mut contents = std::fs::read_to_string(&p).unwrap();
    contents.push_str(text);
    std::fs::write(p, contents).unwrap();
}

/// Run and check how many of the four spec files were replayed and run.
#[track_caller]
fn expect(dir: &Path, what: &str, cached: usize, ran: usize) -> Outcome {
    let r = run(dir);
    assert_eq!(r.code, 0, "{what}: suite failed\n{}\n{}", r.stdout, r.stderr);
    assert_eq!((r.cached, r.ran), (cached, ran), "{what}\n{}", r.stderr);
    r
}

#[test]
fn a_rails_app_reruns_only_what_each_change_affects() {
    if !have_rails() {
        return;
    }
    let dir = app();

    let cold = expect(&dir, "first run", 0, 4);
    assert!(cold.stdout.contains("5 examples, 0 failures"));
    assert!(
        cold.stdout.contains("BOOT eager_load=false bootsnap_disabled=1"),
        "eager loading and bootsnap must be off even with CI set:\n{}",
        cold.stdout
    );
    assert!(!cold.stdout.contains("UNUSED LOADED"), "a class no spec uses is never loaded");

    let warm = expect(&dir, "nothing changed", 4, 0);
    assert!(!warm.stdout.contains("BOOT"), "nothing to run, so Rails is never booted");
    assert!(warm.stdout.contains("5 examples, 0 failures"));

    // Models are autoloaded in the child that first refers to them.
    append(&dir, "app/models/post.rb", "# edited\n");
    expect(&dir, "a model used by the post and request specs", 2, 2);
    append(&dir, "app/models/comment.rb", "# edited\n");
    expect(&dir, "a model reached through an association", 1, 3);

    // Non-Ruby inputs read at request time.
    append(&dir, "app/views/posts/index.html.erb", "<!-- edited -->\n");
    expect(&dir, "a view template", 3, 1);
    append(&dir, "config/locales/en.yml", "  other: \"x\"\n");
    expect(&dir, "a locale file", 3, 1);
    append(&dir, "app/controllers/posts_controller.rb", "# edited\n");
    expect(&dir, "a controller", 3, 1);

    // Zeitwerk lists app/ while booting. A new or unused file there must not
    // disturb specs that never load it.
    std::fs::write(dir.join("app/models/extra.rb"), "class Extra; end\n").unwrap();
    expect(&dir, "a new file under app/", 4, 0);
    append(&dir, "app/models/unused.rb", "# edited\n");
    expect(&dir, "a file no spec loads", 4, 0);

    // A new spec file runs alone.
    std::fs::write(
        dir.join("spec/models/extra_spec.rb"),
        "require 'rails_helper'\nRSpec.describe(Extra) { it('exists') { expect(Extra.new).to be_a(Extra) } }\n",
    )
    .unwrap();
    let r = run(&dir);
    assert_eq!((r.code, r.cached, r.ran), (0, 4, 1), "a new spec file\n{}\n{}", r.stdout, r.stderr);
    std::fs::remove_file(dir.join("spec/models/extra_spec.rb")).unwrap();

    // Anything read while the app boots is shared by every spec file.
    append(&dir, "db/schema.rb", "# edited\n");
    expect(&dir, "the schema, loaded at boot", 0, 4);
    append(&dir, "app/helpers/posts_helper.rb", "# edited\n");
    expect(&dir, "a helper, which Rails loads at boot", 0, 4);
    std::fs::write(dir.join("config/initializers.rb"), "").unwrap();
    expect(&dir, "an unrelated new file in config/", 4, 0);
}
