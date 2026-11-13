//! End-to-end tests of sharing results through an S3 store.
//!
//! By default they talk to an in-process stand-in for S3. To run them
//! against a real S3-compatible service, such as MinIO in CI, set
//! `LAZY_RSPEC_TEST_S3_ENDPOINT` and `LAZY_RSPEC_TEST_S3_BUCKET` along with
//! `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. Tests that need to reach
//! inside the server are skipped then.

#[path = "../src/testing/fake_s3.rs"]
mod fake_s3;

use fake_s3::FakeS3;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_lazy-rspec");

#[track_caller]
fn skip(reason: &str) {
    if std::env::var_os("LAZY_RSPEC_NO_SKIP").is_some() {
        panic!("cannot skip under LAZY_RSPEC_NO_SKIP: {reason}");
    }
    eprintln!("skipping: {reason}");
}

fn have_rspec() -> bool {
    let ok = Command::new("ruby")
        .args(["-e", "require 'rspec/core'"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        skip("no ruby with rspec-core");
    }
    ok
}

/// Where the tests' remote store lives, and how to reach it.
struct Remote {
    /// Present when the server is the in-process stand-in.
    fake: Option<FakeS3>,
    endpoint: String,
    bucket: String,
    prefix: String,
    access_key: String,
    secret_key: String,
}

static NEXT_PREFIX: AtomicUsize = AtomicUsize::new(0);

impl Remote {
    fn new(name: &str) -> Remote {
        let unique = format!(
            "test-{name}-{}-{}-{}",
            std::process::id(),
            NEXT_PREFIX.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        );
        match std::env::var("LAZY_RSPEC_TEST_S3_ENDPOINT") {
            Ok(endpoint) => Remote {
                fake: None,
                endpoint,
                bucket: std::env::var("LAZY_RSPEC_TEST_S3_BUCKET").expect("LAZY_RSPEC_TEST_S3_BUCKET"),
                prefix: unique,
                access_key: std::env::var("AWS_ACCESS_KEY_ID").expect("AWS_ACCESS_KEY_ID"),
                secret_key: std::env::var("AWS_SECRET_ACCESS_KEY").expect("AWS_SECRET_ACCESS_KEY"),
            },
            Err(_) => {
                let fake = FakeS3::start();
                Remote {
                    endpoint: fake.endpoint(),
                    fake: Some(fake),
                    bucket: "cache".into(),
                    prefix: unique,
                    access_key: "test-access-key".into(),
                    secret_key: "test-secret-key".into(),
                }
            }
        }
    }

    fn url(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix)
    }

    /// A command with the environment an S3 client needs, and nothing
    /// inherited that could send it anywhere else.
    fn command(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(dir)
            .env("PWD", dir)
            .env("AWS_ENDPOINT_URL_S3", &self.endpoint)
            .env("AWS_ACCESS_KEY_ID", &self.access_key)
            .env("AWS_SECRET_ACCESS_KEY", &self.secret_key)
            .env("AWS_REGION", "us-east-1")
            .env_remove("AWS_SESSION_TOKEN")
            .env_remove("AWS_ENDPOINT_URL")
            .env_remove("AWS_CA_BUNDLE")
            .env_remove("LAZY_RSPEC_REMOTE")
            .env_remove("SPEC_OPTS");
        cmd
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
    cached: usize,
    ran: usize,
    fetched: usize,
    uploaded: usize,
    refreshed: usize,
}

fn number_before(line: &str, word: &str) -> usize {
    let head = &line[..line.find(word).unwrap_or_else(|| panic!("no {word:?} in {line:?}"))];
    head.split_whitespace().last().unwrap().trim_end_matches(',').parse().unwrap()
}

fn runner() -> String {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    format!("ruby -I{} {}", repo.join("lib").display(), repo.join("exe/lazy-rspec-runner").display())
}

fn finish(mut cmd: Command, rspec_args: &[&str]) -> Outcome {
    let out = cmd.args(["--", "--no-color", "--order", "defined"]).args(rspec_args).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let line = |needle: &str| stderr.lines().find(|l| l.starts_with("lazy-rspec: ") && l.contains(needle));
    let summary = line("spec file").unwrap_or_else(|| panic!("no summary.\n{stdout}\n{stderr}")).to_string();
    let sync = line(" fetched, ").map(str::to_string);
    let from_sync = |word: &str| sync.as_deref().map_or(0, |l| number_before(l, word));
    Outcome {
        code: out.status.code().unwrap(),
        cached: number_before(&summary, " unchanged"),
        ran: number_before(&summary, " run"),
        fetched: from_sync(" fetched"),
        uploaded: from_sync(" uploaded"),
        refreshed: from_sync(" refreshed"),
        stdout,
        stderr,
    }
}

/// Run the suite in `dir`, sharing results through `remote`.
fn run(remote: &Remote, dir: &Path, rspec_args: &[&str]) -> Outcome {
    let mut cmd = remote.command(dir);
    cmd.args(["run", "--runner", &runner(), "--remote", &remote.url()]);
    finish(cmd, rspec_args)
}

/// Run the suite in `dir` with the local cache only.
fn run_local(remote: &Remote, dir: &Path) -> Outcome {
    let mut cmd = remote.command(dir);
    cmd.args(["run", "--runner", &runner()]);
    finish(cmd, &[])
}

fn cache(remote: &Remote, dir: &Path, args: &[&str]) -> String {
    let out = remote.command(dir).arg("cache").args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, path: &str, contents: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

const CALC: &str = "class Calc; def add(a, b) = a + b; end\n";

/// A checkout of a small project with two spec files, as one machine sees
/// it: its own directory and its own, empty, local cache.
fn checkout(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("remote-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    write(
        &dir,
        "spec/spec_helper.rb",
        "$LOAD_PATH.unshift File.expand_path('../lib', __dir__)\nputs 'BOOT'\n",
    );
    write(&dir, "lib/calc.rb", CALC);
    write(
        &dir,
        "spec/calc_spec.rb",
        "require 'spec_helper'\nrequire 'calc'\n\
         RSpec.describe(Calc) { it('adds') { expect(Calc.new.add(1, 2)).to eq(3) } }\n",
    );
    write(&dir, "lib/greeter.rb", "class Greeter; def hi = 'hello'; end\n");
    write(
        &dir,
        "spec/greeter_spec.rb",
        "require 'spec_helper'\nrequire 'greeter'\n\
         RSpec.describe(Greeter) { it('greets') { expect(Greeter.new.hi).to eq('hello') } }\n",
    );
    dir
}

#[test]
fn a_second_machine_replays_what_the_first_one_ran() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("share");
    let (alice, bob) = (checkout("share-alice"), checkout("share-bob"));

    let first = run(&remote, &alice, &[]);
    assert_eq!((first.code, first.cached, first.ran), (0, 0, 2), "{}", first.stderr);
    // Two traces and the prelude set they share.
    assert_eq!((first.fetched, first.uploaded), (0, 3), "{}", first.stderr);

    // Bob has never run the suite and has no local cache.
    let second = run(&remote, &bob, &[]);
    assert_eq!((second.code, second.cached, second.ran), (0, 2, 0), "{}", second.stderr);
    assert_eq!((second.fetched, second.uploaded), (3, 0), "{}", second.stderr);
    assert!(!second.stdout.contains("BOOT"), "nothing to run, so the helper is never loaded");
    assert!(second.stdout.contains("2 examples, 0 failures"));

    // Bob changes a library. Only the affected spec runs, and its new trace
    // is shared in turn.
    write(&bob, "lib/calc.rb", "class Calc; def add(a, b) = b + a; end\n");
    let third = run(&remote, &bob, &[]);
    assert_eq!((third.cached, third.ran, third.uploaded), (1, 1, 1), "{}", third.stderr);

    // Alice pulls the same change and gets Bob's result.
    write(&alice, "lib/calc.rb", "class Calc; def add(a, b) = b + a; end\n");
    let fourth = run(&remote, &alice, &[]);
    assert_eq!((fourth.cached, fourth.ran, fourth.fetched), (2, 0, 1), "{}", fourth.stderr);

    // With everything already local, the remote store has nothing to add.
    let fifth = run(&remote, &alice, &[]);
    assert_eq!((fifth.cached, fifth.fetched, fifth.uploaded), (2, 0, 0), "{}", fifth.stderr);
}

#[test]
fn only_the_selected_spec_files_are_fetched() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("subset");
    let (alice, bob) = (checkout("subset-alice"), checkout("subset-bob"));
    run(&remote, &alice, &[]);

    let r = run(&remote, &bob, &["spec/calc_spec.rb"]);
    assert_eq!((r.cached, r.ran), (1, 0), "{}", r.stderr);
    assert_eq!(r.fetched, 2, "one trace and its prelude set: {}", r.stderr);
    assert_eq!(run_local(&remote, &bob).cached, 1, "the other spec file's trace was never downloaded");
}

#[test]
fn failures_are_not_shared() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("failing");
    let (alice, bob) = (checkout("failing-alice"), checkout("failing-bob"));
    for dir in [&alice, &bob] {
        write(dir, "lib/greeter.rb", "class Greeter; def hi = 'goodbye'; end\n");
    }
    let first = run(&remote, &alice, &[]);
    assert_eq!((first.code, first.ran, first.uploaded), (1, 2, 2), "{}", first.stderr);
    let second = run(&remote, &bob, &[]);
    assert_eq!((second.code, second.cached, second.ran), (1, 1, 1), "{}", second.stderr);
}

#[test]
fn whole_stores_can_be_pushed_and_merged() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("bulk");
    let (alice, bob) = (checkout("bulk-alice"), checkout("bulk-bob"));
    assert_eq!(run_local(&remote, &alice).ran, 2);

    let pushed = cache(&remote, &alice, &["push", &remote.url()]);
    assert!(pushed.contains("3 added, 0 already present, 0 rejected"), "{pushed}");
    let again = cache(&remote, &alice, &["push", &remote.url()]);
    assert!(again.contains("0 added, 3 already present"), "{again}");

    let merged = cache(&remote, &bob, &["merge", &remote.url()]);
    assert!(merged.contains("3 added, 0 already present, 0 rejected"), "{merged}");
    let r = run_local(&remote, &bob);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
}

#[test]
fn an_unreachable_remote_store_does_not_stop_the_run() {
    if !have_rspec() {
        return;
    }
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let remote = Remote {
        fake: None,
        endpoint: format!("http://127.0.0.1:{port}"),
        bucket: "cache".into(),
        prefix: "down".into(),
        access_key: "k".into(),
        secret_key: "s".into(),
    };
    let dir = checkout("down");
    let first = run(&remote, &dir, &[]);
    assert_eq!((first.code, first.cached, first.ran), (0, 0, 2), "{}", first.stderr);
    assert!(first.stderr.contains("the remote cache was not fully used"), "{}", first.stderr);
    assert!(first.stdout.contains("2 examples, 0 failures"));

    // The local cache still works.
    let second = run(&remote, &dir, &[]);
    assert_eq!((second.code, second.cached, second.ran), (0, 2, 0), "{}", second.stderr);
}

#[test]
fn missing_credentials_cost_a_warning_not_the_run() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("nocreds");
    let dir = checkout("nocreds");
    let mut cmd = remote.command(&dir);
    cmd.env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("AWS_SECRET_ACCESS_KEY")
        // Leave nothing else in the SDK's chain that could supply some.
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_SHARED_CREDENTIALS_FILE", dir.join("no-credentials-file"))
        .env("AWS_CONFIG_FILE", dir.join("no-config-file"))
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_WEB_IDENTITY_TOKEN_FILE")
        .env_remove("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
        .env_remove("AWS_CONTAINER_CREDENTIALS_FULL_URI")
        .args(["run", "--runner", &runner(), "--remote", &remote.url()]);
    let r = finish(cmd, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 0, 2), "{}", r.stderr);
    assert!(r.stderr.contains("the remote cache was not fully used"), "{}", r.stderr);
    assert!(r.stderr.to_lowercase().contains("credentials"), "the warning says why: {}", r.stderr);
}

#[test]
fn using_an_old_remote_trace_refreshes_its_age() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("refresh");
    // Backdating objects is something only the stand-in server allows.
    let Some(fake) = &remote.fake else { return };
    let (alice, bob, carol) = (checkout("refresh-alice"), checkout("refresh-bob"), checkout("refresh-carol"));
    run(&remote, &alice, &[]);
    let keys = fake.keys(&remote.bucket);
    assert_eq!(keys.len(), 3, "{keys:?}");
    for key in &keys {
        fake.set_age(&remote.bucket, key, Duration::from_secs(5 * 86_400));
    }

    // Bob's hits tell the remote store these records are still in use, so an
    // expiry rule based on age will keep them.
    let r = run(&remote, &bob, &[]);
    assert_eq!((r.cached, r.refreshed), (2, 3), "{}", r.stderr);
    for key in &keys {
        assert!(fake.age(&remote.bucket, key).unwrap() < Duration::from_secs(3600), "{key} was refreshed");
    }

    // Records used within the last day are left alone, apart from the
    // prelude set, whose age a run never learns.
    let r = run(&remote, &carol, &[]);
    assert_eq!((r.cached, r.refreshed), (2, 1), "{}", r.stderr);
}

#[test]
fn a_trace_whose_prelude_set_expired_is_recorded_again() {
    if !have_rspec() {
        return;
    }
    let remote = Remote::new("expired");
    // Needs to delete an object behind the client's back.
    let Some(fake) = &remote.fake else { return };
    let (alice, bob, carol) = (checkout("expired-alice"), checkout("expired-bob"), checkout("expired-carol"));
    run(&remote, &alice, &[]);
    let set = fake.keys(&remote.bucket).into_iter().find(|k| k.contains("/sets/")).unwrap();
    fake.remove(&remote.bucket, &set);

    // Without the set the traces prove nothing, so the specs run, and the
    // run puts the set back.
    let r = run(&remote, &bob, &[]);
    assert_eq!((r.code, r.cached, r.ran), (0, 0, 2), "{}", r.stderr);
    assert!(fake.keys(&remote.bucket).contains(&set), "the set was uploaded again");
    let r = run(&remote, &carol, &[]);
    assert_eq!((r.cached, r.ran), (2, 0), "{}", r.stderr);
}
